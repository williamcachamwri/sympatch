use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

use sympatch::diff::{SymbolChangeKind, diff_source};
use sympatch::error::SympatchError;
use sympatch::hook::{HookPolicy, HookToolCall, evaluate_tool_call_with_policy};
use sympatch::impact::{analyze_impact, pack_context};
use sympatch::indent::UTF8_BOM;
use sympatch::lang::Language;
use sympatch::merge::{FilePatchRequest, outline_file, patch_file};
use sympatch::patch::{PatchOp, PatchOptions, apply_ops_in_memory};
use sympatch::refs::{SearchCompleteness, find_references_paginated};

#[test]
fn differential_diagnostics_blocks_error_replacement_with_equal_error_count() {
    // Baseline has 1 syntax error in `broken_a` (`MISSING ;` or invalid token).
    // Candidate fixes `broken_a` while introducing a NEW syntax error in `good_b` (total count stays 1!).
    // Old naive count-only check (`after.len() > before.len()`) would silently allow this!
    let baseline = "pub fn broken_a() -> i32 {\n    let x = (1 + ;\n    x\n}\n\npub fn good_b() -> i32 {\n    42\n}\n";
    let err = apply_ops_in_memory(
        baseline,
        Language::Rust,
        "diag.rs",
        &[
            PatchOp::ReplaceBody {
                symbol: "broken_a".into(),
                content: "let x = 1;\nx".into(),
                expected_symbol_hash: None,
            },
            PatchOp::ReplaceBody {
                symbol: "good_b".into(),
                content: "let y = [1, 2, ;\ny".into(),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(err, SympatchError::SyntaxErrorIntroduced { .. }),
        "expected SyntaxErrorIntroduced when replacing Error A with Error B, got {err:?}"
    );

    // Conversely, adding valid code ABOVE `broken_a` shifts its line number without introducing new errors -> ALLOWED!
    let shifted_ok = apply_ops_in_memory(
        baseline,
        Language::Rust,
        "diag.rs",
        &[PatchOp::InsertBefore {
            symbol: "broken_a".into(),
            content: "pub fn helper_top() -> i32 {\n    0\n}".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(shifted_ok.changed);
    assert!(shifted_ok.patched_source.contains("pub fn helper_top()"));

    // Verify PreToolUse hook ALSO catches Error A replaced by Error B on disk!
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("hook_diag.rs");
    fs::write(&f, baseline).unwrap();
    let tc = HookToolCall {
        name: "edit_file".into(),
        args: json!({
            "Path": f.to_str().unwrap(),
            "Edits": [
                { "Target": "    let x = (1 + ;", "Replacement": "    let x = 1;" },
                { "Target": "    42", "Replacement": "    let y = [1, 2, ;" }
            ]
        }),
    };
    let (out, metrics, snap) =
        evaluate_tool_call_with_policy(&tc, HookPolicy::Balanced, 512 * 1024);
    assert_eq!(out.decision, "deny");
    assert!(metrics.syntax_blocked);
    assert!(snap.is_none());
}

#[test]
fn refs_total_hits_never_conflated_with_returned_hits_and_pagination_is_exact() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    for i in 0..5 {
        fs::write(
            src.join(format!("m{i}.rs")),
            format!("pub fn call_{i}() -> i32 {{\n    target_sym({i})\n}}\n"),
        )
        .unwrap();
    }

    let full = find_references_paginated(dir.path(), "target_sym", Some(100), 0, true).unwrap();
    assert_eq!(full.total_hits, 5);
    assert_eq!(full.returned_hits, 5);
    assert_eq!(full.completeness, SearchCompleteness::Complete);
    assert_eq!(full.resolution_mode, "structural_ast");
    assert!(!full.truncated);

    // Request page 1 (limit=2, offset=0) -> total_hits MUST still be 5, NOT 2!
    let p1 = find_references_paginated(dir.path(), "target_sym", Some(2), 0, true).unwrap();
    assert_eq!(p1.total_hits, 5);
    assert_eq!(p1.returned_hits, 2);
    assert!(p1.truncated);
    assert_eq!(p1.completeness, SearchCompleteness::Truncated);

    let p2 = find_references_paginated(dir.path(), "target_sym", Some(2), 2, true).unwrap();
    assert_eq!(p2.total_hits, 5);
    assert_eq!(p2.returned_hits, 2);
    assert!(p2.truncated);

    let p3 = find_references_paginated(dir.path(), "target_sym", Some(2), 4, true).unwrap();
    assert_eq!(p3.total_hits, 5);
    assert_eq!(p3.returned_hits, 1);
    assert!(!p3.truncated);

    // Union of pages equals full result with zero duplicates or omissions!
    let mut combined = Vec::new();
    combined.extend(p1.hits);
    combined.extend(p2.hits);
    combined.extend(p3.hits);
    assert_eq!(combined.len(), full.hits.len());
    for (a, b) in combined.iter().zip(full.hits.iter()) {
        assert_eq!((&a.path, a.line, a.column), (&b.path, b.line, b.column));
    }
}

#[test]
fn replace_signature_and_remove_import_preserve_docs_body_and_bom() {
    // 1. Rust ReplaceSignature preserves doc comment, attribute, and entire body!
    let rs = format!(
        "{UTF8_BOM}use std::io;\nuse std::fmt;\n\n/// Computes sum.\n#[inline]\npub fn add(a: i32, b: i32) -> i32 {{\n    let s = a + b;\n    s\n}}\n"
    );
    let out = apply_ops_in_memory(
        &rs,
        Language::Rust,
        "sig.rs",
        &[
            PatchOp::ReplaceSignature {
                symbol: "add".into(),
                content: "pub fn add(a: i64, b: i64) -> i64".into(),
                expected_symbol_hash: None,
            },
            PatchOp::RemoveImport {
                import: "use std::io;".into(),
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(out.syntax_valid);
    assert!(out.patched_source.starts_with(UTF8_BOM));
    assert!(!out.patched_source.contains("use std::io;"));
    assert!(out.patched_source.contains("use std::fmt;"));
    assert!(out.patched_source.contains("/// Computes sum."));
    assert!(out.patched_source.contains("#[inline]"));
    assert!(
        out.patched_source
            .contains("pub fn add(a: i64, b: i64) -> i64 {\n    let s = a + b;\n    s\n}")
    );

    // 2. Python ReplaceSignature preserves decorator and indented suite
    let py =
        "@staticmethod\ndef greet(name: str) -> str:\n    msg = f'hi {name}'\n    return msg\n";
    let py_out = apply_ops_in_memory(
        py,
        Language::Python,
        "g.py",
        &[PatchOp::ReplaceSignature {
            symbol: "greet".into(),
            content: "def greet(name: str, excited: bool = False) -> str".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(py_out.syntax_valid);
    assert!(py_out.patched_source.contains("@staticmethod"));
    assert!(py_out.patched_source.contains("def greet(name: str, excited: bool = False) -> str:\n    msg = f'hi {name}'\n    return msg"));

    // 3. Go RemoveImport inside grouped `import (...)`
    let go = "package main\n\nimport (\n\t\"os\"\n\t\"fmt\"\n)\n\nfunc main() {}\n";
    let go_out = apply_ops_in_memory(
        go,
        Language::Go,
        "main.go",
        &[PatchOp::RemoveImport {
            import: "\"os\"".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(go_out.syntax_valid);
    assert!(!go_out.patched_source.contains("\"os\""));
    assert!(go_out.patched_source.contains("\t\"fmt\"\n)"));
}

#[test]
fn hook_policies_permissive_balanced_and_strict_enforce_exact_guarantees() {
    let dir = TempDir::new().unwrap();
    let big = dir.path().join("big.rs");
    let mut big_src = String::new();
    for i in 0..300 {
        big_src.push_str(&format!("pub fn f_{i}() -> i32 {{ {i} }}\n"));
    }
    fs::write(&big, &big_src).unwrap();

    // Limit set to 4 KiB -> `big.rs` exceeds budget (~8.5 KiB).
    let tc_big = HookToolCall {
        name: "edit_file".into(),
        args: json!({
            "Path": big.to_str().unwrap(),
            "Target": "pub fn f_0() -> i32 { 0 }",
            "Replacement": "pub fn f_0() -> i32 { 999 }"
        }),
    };
    let (out_bal, m_bal, _) = evaluate_tool_call_with_policy(&tc_big, HookPolicy::Balanced, 4096);
    assert_eq!(out_bal.decision, "allow");
    assert!(m_bal.skipped_large);

    let (out_strict, m_strict, _) =
        evaluate_tool_call_with_policy(&tc_big, HookPolicy::Strict, 4096);
    assert_eq!(out_strict.decision, "deny");
    assert!(m_strict.skipped_large);
    assert!(out_strict.reason.unwrap().contains("FILE_TOO_LARGE"));

    // Syntax error in small file: Balanced & Strict deny, Permissive allows.
    let small = dir.path().join("small.rs");
    fs::write(&small, "pub fn ok() -> i32 {\n    1\n}\n").unwrap();
    let tc_bad = HookToolCall {
        name: "edit_file".into(),
        args: json!({
            "Path": small.to_str().unwrap(),
            "Target": "    1",
            "Replacement": "    let bad = (;"
        }),
    };
    assert_eq!(
        evaluate_tool_call_with_policy(&tc_bad, HookPolicy::Strict, 512 * 1024)
            .0
            .decision,
        "deny"
    );
    assert_eq!(
        evaluate_tool_call_with_policy(&tc_bad, HookPolicy::Balanced, 512 * 1024)
            .0
            .decision,
        "deny"
    );
    assert_eq!(
        evaluate_tool_call_with_policy(&tc_bad, HookPolicy::Permissive, 512 * 1024)
            .0
            .decision,
        "allow"
    );
}

#[test]
fn idempotency_key_prevents_duplicate_side_effects_on_retry() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let file = dir.path().join("idem.rs");
    fs::write(&file, "pub fn alpha() -> i32 {\n    1\n}\n").unwrap();

    // Run via subprocess CLI with isolated SYMPATCH_HISTORY_DIR so idempotency ledger is clean.
    let run_once = || {
        Command::new(env!("CARGO_BIN_EXE_sympatch"))
            .env("SYMPATCH_DISABLE_STATS", "1")
            .env_remove("SYMPATCH_DISABLE_HISTORY")
            .env("SYMPATCH_HISTORY_DIR", hist.to_str().unwrap())
            .args([
                "patch",
                file.to_str().unwrap(),
                "--op",
                "insert-after",
                "--symbol",
                "alpha",
                "--content",
                "pub fn beta() -> i32 {\n    2\n}",
                "--idempotency-key",
                "req-add-beta-001",
                "--json",
            ])
            .output()
            .unwrap()
    };

    let out1 = run_once();
    assert!(out1.status.success());
    let r1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(r1["changed"], true);
    assert!(r1.get("replayed_idempotent").is_none());

    // Exact retry with same idempotency_key MUST replay cached receipt and NOT insert `beta` twice!
    let out2 = run_once();
    assert!(out2.status.success());
    let r2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(r2["replayed_idempotent"], true);
    assert_eq!(r2["after_file_hash"], r1["after_file_hash"]);

    let final_src = fs::read_to_string(&file).unwrap();
    assert_eq!(final_src.matches("pub fn beta").count(), 1);
}

#[test]
fn mcp_v06_diff_impact_context_redo_and_recover_end_to_end() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();

    let lib = src.join("lib.rs");
    let orig = "use std::io;\n\npub fn compute(x: i32) -> i32 {\n    x + 1\n}\n";
    fs::write(&lib, orig).unwrap();
    fs::write(
        src.join("caller.rs"),
        "pub fn entry() -> i32 {\n    crate::compute(5)\n}\n",
    )
    .unwrap();

    // Direct library assertions for diff & impact
    let diff = diff_source(
        orig,
        "use std::io;\nuse std::fmt;\n\npub fn compute(x: i64) -> i64 {\n    x + 1\n}\n",
        Language::Rust,
        "lib.rs",
    )
    .unwrap();
    assert_eq!(diff.symbols[0].change, SymbolChangeKind::Modified);
    assert!(diff.symbols[0].signature_changed);
    assert!(!diff.symbols[0].body_changed);

    let imp = analyze_impact(dir.path(), "compute", None).unwrap();
    assert_eq!(imp.definitions.len(), 1);
    assert_eq!(imp.callers.len(), 1);

    let ctx = pack_context(dir.path(), &lib, "compute", Some(2048), None).unwrap();
    assert_eq!(ctx.related_callers.len(), 1);

    // MCP session: patch -> undo -> redo -> diff -> impact -> recover -> stats (with cache!)
    let msgs = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sympatch_patch","arguments":{"path":lib.to_str().unwrap(),"ops":[{"op":"replace_body","symbol":"compute","content":"x * 10"}]}}}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sympatch_undo","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sympatch_redo","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"sympatch_impact","arguments":{"mode":"context","path":dir.path().to_str().unwrap(),"file":lib.to_str().unwrap(),"symbol":"compute","max_bytes":4096}}}).to_string(),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"sympatch_recover","arguments":{"dry_run":true}}}).to_string(),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"sympatch_stats","arguments":{}}}).to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist.to_str().unwrap())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(msgs.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let resps: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 6);
    for (i, r) in resps.iter().enumerate() {
        assert_eq!(
            r["result"]["isError"],
            false,
            "step {} failed: {}",
            i + 1,
            r
        );
    }

    // After patch -> undo -> redo, file has `x * 10`!
    assert!(fs::read_to_string(&lib).unwrap().contains("x * 10"));

    // Stats response includes bounded cache telemetry!
    let stats_val: Value =
        serde_json::from_str(resps[5]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(stats_val["cache"]["max_entries"].as_u64().unwrap() > 0);
}

#[test]
fn editing_symbol_a_never_mutates_symbol_b_or_comments() {
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("iso.rs");
    let src = "// fn sym_b comment\npub fn sym_a(x: i32) -> i32 {\n    x + 1\n}\n\npub fn sym_b(y: i32) -> i32 {\n    let s = \"sym_a\";\n    let _ = s;\n    y * 2\n}\n";
    fs::write(&f, src).unwrap();
    let before = outline_file(&f).unwrap();
    let b_hash_before = before
        .symbols
        .iter()
        .find(|s| s.qualified_name == "sym_b")
        .unwrap()
        .symbol_hash
        .clone();

    patch_file(&FilePatchRequest {
        path: f.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "sym_a".into(),
            content: "let z = x + 10;\nz".into(),
            expected_symbol_hash: None,
        }],
        base_file_hash: Some(before.file_hash),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    let after = outline_file(&f).unwrap();
    let b_hash_after = after
        .symbols
        .iter()
        .find(|s| s.qualified_name == "sym_b")
        .unwrap()
        .symbol_hash
        .clone();
    assert_eq!(b_hash_before, b_hash_after);
    let final_src = fs::read_to_string(&f).unwrap();
    assert!(final_src.contains("// fn sym_b comment"));
    assert!(final_src.contains("let s = \"sym_a\";"));
}

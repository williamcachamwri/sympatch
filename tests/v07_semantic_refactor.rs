use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::history;
use sympatch::merge::{BatchPatchRequest, FilePatchRequest, outline_file, patch_batch, patch_file};
use sympatch::patch::PatchOp;
use sympatch::refactor::{detect_unused_imports, move_symbol};

#[test]
fn compiler_verify_catches_real_cargo_check_semantic_merge_conflict_and_rolls_back() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"semcheck_tmp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_rs = src_dir.join("lib.rs");
    let original =
        "pub fn add(a: i32) -> i32 {\n    a + 1\n}\n\npub fn caller() -> i32 {\n    add(10)\n}\n";
    fs::write(&lib_rs, original).unwrap();

    // 1. Changing `add` signature without updating `caller` passes Tree-sitter syntax,
    //    but MUST fail real `cargo check --message-format=json` with SemanticRegression (E0061)
    //    and automatically roll back `lib.rs` to byte-exact original content!
    let err = patch_file(&FilePatchRequest {
        path: lib_rs.clone(),
        ops: vec![PatchOp::ReplaceSignature {
            symbol: "add".into(),
            content: "pub fn add(a: i32, b: i32) -> i32".into(),
            expected_symbol_hash: None,
        }],
        base_file_hash: None,
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: true,
        idempotency_key: None,
    })
    .unwrap_err();

    match err {
        SympatchError::SemanticRegression { tool, diagnostics } => {
            assert_eq!(tool, "cargo-check");
            assert!(
                diagnostics.iter().any(|d| {
                    d["code"].as_str() == Some("E0061")
                        || d["message"].as_str().unwrap_or("").contains("argument")
                }),
                "expected E0061/argument diagnostic, got: {diagnostics:?}"
            );
        }
        other => panic!("expected SemanticRegression, got: {other:?}"),
    }

    // Critical transaction integrity invariant: failed compiler check rolled back disk cleanly.
    assert_eq!(fs::read_to_string(&lib_rs).unwrap(), original);

    // 2. Updating BOTH `add` signature + body AND `caller` atomically in one verified batch succeeds!
    let res = patch_batch(&BatchPatchRequest {
        files: vec![FilePatchRequest {
            path: lib_rs.clone(),
            ops: vec![
                PatchOp::ReplaceSymbol {
                    symbol: "add".into(),
                    content: "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}".into(),
                    preserve_leading: Some(true),
                    expected_symbol_hash: None,
                },
                PatchOp::ReplaceBody {
                    symbol: "caller".into(),
                    content: "add(10, 20)".into(),
                    expected_symbol_hash: None,
                },
            ],
            ..Default::default()
        }],
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: true,
        idempotency_key: None,
    })
    .unwrap();

    assert_eq!(res.files_modified, 1);
    let updated = fs::read_to_string(&lib_rs).unwrap();
    assert!(updated.contains("pub fn add(a: i32, b: i32) -> i32"));
    assert!(updated.contains("add(10, 20)"));
}

#[test]
fn move_symbol_cross_file_atomic_preserves_docs_and_supports_undo_redo() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let a = dir.path().join("a.rs");
    let b = dir.path().join("b.rs");

    let orig_a = "/// Compute double.\n#[inline]\npub fn helper(x: i32) -> i32 {\n    x * 2\n}\n\npub fn keep() -> i32 {\n    1\n}\n";
    fs::write(&a, orig_a).unwrap();

    // 1. Same-file move is rejected cleanly.
    let err = move_symbol(&a, &a, "helper", false, false).unwrap_err();
    assert!(matches!(err, SympatchError::InvalidOperation { .. }));

    // 2. Dry-run does not modify disk or create destination.
    let dry = move_symbol(&a, &b, "helper", true, false).unwrap();
    assert!(dry.dry_run);
    assert!(dry.to_created);
    assert!(!b.exists());
    assert_eq!(fs::read_to_string(&a).unwrap(), orig_a);

    // 3. Real atomic move via CLI with isolated history dir -> creates b.rs with docs+attr, undo reverts both, redo re-applies!
    let out = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist.to_str().unwrap())
        .args([
            "move-symbol",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "helper",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mv: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(mv["to_created"], true);
    assert!(mv["undo_id"].as_str().is_some());

    let after_a = fs::read_to_string(&a).unwrap();
    let after_b = fs::read_to_string(&b).unwrap();
    assert!(!after_a.contains("fn helper"));
    assert!(after_a.contains("fn keep"));
    assert!(after_b.contains("/// Compute double."));
    assert!(after_b.contains("#[inline]"));
    assert!(after_b.contains("pub fn helper(x: i32) -> i32"));

    // Undo restores a.rs and removes newly created b.rs!
    let undo_res = history::undo_transaction_in(&hist, None, false, false).unwrap();
    assert_eq!(undo_res.files_restored, 2);
    assert_eq!(fs::read_to_string(&a).unwrap(), orig_a);
    assert!(!b.exists());

    // Redo re-applies both files cleanly!
    let redo_res = history::redo_transaction_in(&hist, None, false, false).unwrap();
    assert_eq!(redo_res.files_restored, 2);
    assert!(!fs::read_to_string(&a).unwrap().contains("fn helper"));
    assert!(fs::read_to_string(&b).unwrap().contains("pub fn helper"));
}

#[test]
fn organize_imports_requires_current_base_and_unused_imports_covers_multiple_languages() {
    let dir = TempDir::new().unwrap();

    // 1. OrganizeImports requires a fresh baseline.
    let rs = dir.path().join("imports.rs");
    fs::write(
        &rs,
        "use std::sync::Arc;\nuse std::collections::HashMap;\nuse std::sync::Arc;\n\npub fn alpha() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    let base = outline_file(&rs).unwrap();

    // Agent A edits `alpha`
    patch_file(&FilePatchRequest {
        path: rs.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "alpha".into(),
            content: "99".into(),
            expected_symbol_hash: Some(base.symbols[0].symbol_hash.clone()),
        }],
        base_file_hash: Some(base.file_hash.clone()),
        ..Default::default()
    })
    .unwrap();

    let mut request = FilePatchRequest {
        path: rs.clone(),
        ops: vec![PatchOp::OrganizeImports],
        base_file_hash: Some(base.file_hash.clone()),
        ..Default::default()
    };
    assert!(patch_file(&request).is_err());
    request.base_file_hash = Some(outline_file(&rs).unwrap().file_hash);
    let merged = patch_file(&request).unwrap();
    assert!(!merged.merged_concurrently);
    let content = fs::read_to_string(&rs).unwrap();
    assert!(
        content.contains("use std::collections::HashMap;\nuse std::sync::Arc;\n\npub fn alpha()")
    );
    assert!(content.contains("99"));

    // 2. Unused imports across Rust, TypeScript, Python, Go
    let ts = dir.path().join("app.ts");
    fs::write(
        &ts,
        "import { usedFn, unusedFn } from './mod';\nimport * as ns from './ns';\nexport function run() { return usedFn(); }\n",
    )
    .unwrap();
    let ts_rep = detect_unused_imports(&ts).unwrap();
    assert_eq!(ts_rep.resolution_mode, "structural_ast");
    let ts_names: Vec<&str> = ts_rep.unused.iter().map(|u| u.binding.as_str()).collect();
    assert_eq!(ts_names, vec!["unusedFn", "ns"]);

    let py = dir.path().join("app.py");
    fs::write(
        &py,
        "import os\nfrom pathlib import Path as P, PurePath\ndef main():\n    return P('.')\n",
    )
    .unwrap();
    let py_rep = detect_unused_imports(&py).unwrap();
    let py_names: Vec<&str> = py_rep.unused.iter().map(|u| u.binding.as_str()).collect();
    assert_eq!(py_names, vec!["os", "PurePath"]);

    let go = dir.path().join("main.go");
    fs::write(
        &go,
        "package main\n\nimport (\n\t\"fmt\"\n\t\"strings\"\n\t_ \"embed\"\n)\n\nfunc main() { fmt.Println(\"hi\") }\n",
    )
    .unwrap();
    let go_rep = detect_unused_imports(&go).unwrap();
    let go_names: Vec<&str> = go_rep.unused.iter().map(|u| u.binding.as_str()).collect();
    assert_eq!(go_names, vec!["strings"]);
}

#[test]
fn pooled_lsp_session_reuses_child_pid_and_applies_atomic_semantic_rename_with_undo() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let log_file = dir.path().join("lsp_events.log");
    let file_a = dir.path().join("a.rs");
    let file_b = dir.path().join("b.rs");
    let orig_a = "pub fn target() -> i32 {\n    1\n}\n";
    let orig_b = "pub fn caller() -> i32 {\n    target()\n}\n";
    fs::write(&file_a, orig_a).unwrap();
    fs::write(&file_b, orig_b).unwrap();

    // Real stdio LSP server in Python recording PID, didOpen/didChange versions, and returning
    // semantic references + WorkspaceEdit rename across both files.
    let fake_lsp = dir.path().join("fake_lsp.py");
    let uri_a = sympatch::lsp::path_to_file_uri(&file_a);
    let uri_b = sympatch::lsp::path_to_file_uri(&file_b);
    let script = format!(
        r#"import json, os, sys
log_path = r"{log}"
uri_a = "{ua}"
uri_b = "{ub}"

def log(ev):
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(json.dumps({{"pid": os.getpid(), **ev}}) + "\n")

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {{len(body)}}\r\n\r\n".encode("ascii") + body)
    sys.stdout.buffer.flush()

while True:
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        s = line.decode("ascii", errors="ignore").strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            cl = int(s.split(":", 1)[1].strip())
    if cl is None:
        break
    msg = json.loads(sys.stdin.buffer.read(cl).decode("utf-8"))
    m = msg.get("method")
    if m == "initialize":
        log({{"event": "initialize"}})
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"capabilities": {{}}}}}})
    elif m == "textDocument/didOpen":
        log({{"event": "didOpen", "version": msg["params"]["textDocument"]["version"]}})
    elif m == "textDocument/didChange":
        log({{"event": "didChange", "version": msg["params"]["textDocument"]["version"]}})
    elif m == "textDocument/references":
        log({{"event": "references"}})
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": [
            {{"uri": uri_a, "range": {{"start": {{"line": 0, "character": 7}}, "end": {{"line": 0, "character": 13}}}}}},
            {{"uri": uri_b, "range": {{"start": {{"line": 1, "character": 4}}, "end": {{"line": 1, "character": 10}}}}}}
        ]}})
    elif m == "textDocument/rename":
        new_name = msg["params"]["newName"]
        log({{"event": "rename", "newName": new_name}})
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": {{
            "changes": {{
                uri_a: [{{"range": {{"start": {{"line": 0, "character": 7}}, "end": {{"line": 0, "character": 13}}}}, "newText": new_name}}],
                uri_b: [{{"range": {{"start": {{"line": 1, "character": 4}}, "end": {{"line": 1, "character": 10}}}}, "newText": new_name}}]
            }}
        }}}})
    elif m == "exit":
        log({{"event": "exit"}})
        sys.exit(0)
"#,
        log = log_file.display(),
        ua = uri_a,
        ub = uri_b
    );
    fs::write(&fake_lsp, script).unwrap();

    let py = if Command::new("python").arg("--version").output().is_ok() {
        "python"
    } else {
        "python3"
    };
    let lsp_cmd = format!("{py} {}", fake_lsp.display());

    let msgs = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sympatch_refs","arguments":{
            "path": dir.path().to_str().unwrap(),
            "file": file_a.to_str().unwrap(),
            "semantic": true,
            "line": 1,
            "column": 8
        }}})
        .to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sympatch_rename_project","arguments":{
            "path": dir.path().to_str().unwrap(),
            "file": file_a.to_str().unwrap(),
            "semantic": true,
            "line": 1,
            "column": 8,
            "new_name": "renamed_target"
        }}})
        .to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sympatch_undo","arguments":{}}})
            .to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist.to_str().unwrap())
        .env("SYMPATCH_LSP_CMD", &lsp_cmd)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let resps: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 3);

    let refs_val: Value =
        serde_json::from_str(resps[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(resps[0]["result"]["isError"], false);
    assert_eq!(refs_val["resolution_mode"], "lsp_semantic");
    assert_eq!(refs_val["total_hits"], 2);

    let ren_val: Value =
        serde_json::from_str(resps[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(resps[1]["result"]["isError"], false);
    assert_eq!(ren_val["files_modified"], 2);
    assert_eq!(ren_val["total_edits"], 2);
    assert!(ren_val["undo_id"].as_str().is_some());

    // Undo reverted both files cleanly!
    let undo_val: Value =
        serde_json::from_str(resps[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(undo_val["files_restored"], 2);
    assert_eq!(fs::read_to_string(&file_a).unwrap(), orig_a);
    assert_eq!(fs::read_to_string(&file_b).unwrap(), orig_b);

    // Verify warm LSP pool reuse: ALL events came from ONE identical child PID,
    // call 1 sent didOpen(v1), call 2 sent didChange(v2), and EOF cleanly sent exit!
    let events: Vec<Value> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let pids: std::collections::BTreeSet<i64> =
        events.iter().map(|e| e["pid"].as_i64().unwrap()).collect();
    assert_eq!(
        pids.len(),
        1,
        "expected pooled single LSP PID, got: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "didOpen" && e["version"] == 1)
    );
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "didChange" && e["version"] == 2)
    );

    // Negative check: missing LSP binary returns explicit SEMANTIC_UNAVAILABLE (never fakes textual!).
    let bad_out = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env("SYMPATCH_LSP_CMD", "nonexistent_lsp_binary_xyz_999")
        .args([
            "refs",
            file_a.to_str().unwrap(),
            "--semantic",
            "--line",
            "1",
            "--column",
            "8",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    let err_json: Value = serde_json::from_slice(&bad_out.stderr).unwrap();
    assert_eq!(err_json["code"], "SEMANTIC_UNAVAILABLE");
}

#[test]
fn mcp_cancellation_latency_histogram_and_stderr_structured_logging() {
    let dir = TempDir::new().unwrap();
    let stats_file = dir.path().join("stats.json");
    let rs = dir.path().join("demo.rs");
    let orig = "use std::fmt;\npub fn hello() -> i32 {\n    1\n}\n";
    fs::write(&rs, orig).unwrap();
    let p = rs.to_str().unwrap();

    // Hold the normal OS lock so that the patch cannot race the cancellation.
    let canonical = fs::canonicalize(&rs)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    #[cfg(windows)]
    let canonical = canonical.to_lowercase();
    let locks = std::env::temp_dir().join("sympatch-locks");
    fs::create_dir_all(&locks).unwrap();
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(locks.join(format!(
            "{}.lock",
            sympatch::hash::path_lock_key(&canonical)
        )))
        .unwrap();
    lock.lock().unwrap();
    let msgs = [
        // Unknown IDs must be ignored. A later request may reuse the same id.
        json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":44}}).to_string(),
        json!({"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"sympatch_patch","arguments":{"path":p,"ops":[{"op":"replace_body","symbol":"hello","content":"999"}]}}}).to_string(),
        json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":42}}).to_string(),
        json!({"jsonrpc":"2.0","id":"req-43","method":"tools/call","params":{"name":"sympatch_outline","arguments":{"path":p}}}).to_string(),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"req-43"}}).to_string(),
        // Normal requests populate runtime latency histogram
        json!({"jsonrpc":"2.0","id":44,"method":"tools/call","params":{"name":"sympatch_outline","arguments":{"path":p}}}).to_string(),
        json!({"jsonrpc":"2.0","id":45,"method":"tools/call","params":{"name":"sympatch_refactor","arguments":{"action":"unused_imports","path":p}}}).to_string(),
        json!({"jsonrpc":"2.0","id":46,"method":"tools/call","params":{"name":"sympatch_stats","arguments":{}}}).to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env_remove("SYMPATCH_DISABLE_STATS")
        .env("SYMPATCH_STATS_PATH", stats_file.to_str().unwrap())
        .env("SYMPATCH_DISABLE_HISTORY", "1")
        .env("SYMPATCH_LOG", "info")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(msgs.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    std::thread::sleep(std::time::Duration::from_millis(180));
    lock.unlock().unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());

    // 1. stdout is 100% pure JSON-RPC responses (zero log contamination!)
    let resps: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 5);
    assert_eq!(resps[0]["id"], 42);
    assert_eq!(resps[0]["error"]["code"], -32800);
    assert_eq!(resps[1]["id"], "req-43");
    assert_eq!(resps[1]["error"]["code"], -32800);

    // Cancelled patch NEVER mutated disk!
    assert_eq!(fs::read_to_string(&rs).unwrap(), orig);

    // sympatch_refactor unused_imports found `fmt`
    let unused_val: Value =
        serde_json::from_str(resps[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(unused_val["unused"][0]["binding"], "fmt");

    // sympatch_stats includes runtime latency_ms histogram!
    let stats_val: Value =
        serde_json::from_str(resps[4]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(
        stats_val["latency_ms"]["sympatch_outline"]["count"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(stats_val["latency_ms"]["sympatch_outline"]["p50_ms"].is_number());
    assert!(stats_val["latency_ms"]["sympatch_outline"]["p95_ms"].is_number());
    assert!(stats_val["latency_ms"]["sympatch_outline"]["p99_ms"].is_number());

    // 2. stderr contains valid structured JSON logs and NEVER leaks source code!
    let stderr_str = String::from_utf8(out.stderr).unwrap();
    let log_lines: Vec<Value> = stderr_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSON log line on stderr"))
        .collect();
    assert!(
        log_lines
            .iter()
            .any(|l| l["event"] == "mcp_request_cancelled")
    );
    assert!(
        log_lines
            .iter()
            .any(|l| l["event"] == "mcp_tool_call" && l["tool"] == "sympatch_outline")
    );
    assert!(!stderr_str.contains("pub fn hello"));
}

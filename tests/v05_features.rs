use std::collections::BTreeMap;
use std::fs;

use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::hash;
use sympatch::history::{UndoEntry, list_entries_in, record_transaction_in, undo_transaction_in};
use sympatch::hook::{HookToolCall, evaluate_tool_call_full};
use sympatch::indent::UTF8_BOM;
use sympatch::lang::{Language, SymbolKind};
use sympatch::merge::{
    BatchPatchRequest, FilePatchRequest, OutlineFilter, filter_outline_symbols, outline_file,
    patch_batch, patch_file, read_lines_from_file, read_symbol_slice_from_file,
};
use sympatch::patch::{PatchOp, PatchOptions, apply_ops_in_memory};
use sympatch::refs::{
    ProjectRenameRequest, find_references, find_references_with_options, rename_project,
};

#[test]
fn hook_undo_captures_edit_overwrite_and_create_and_restores_or_deletes_via_cas() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let existing = dir.path().join("app.rs");
    let orig = "pub fn answer() -> i32 {\n    1\n}\n";
    fs::write(&existing, orig).unwrap();

    // 1. Native edit_file produces exact CAS undo snapshot (even when indent-healed).
    let edit_tc = HookToolCall {
        name: "edit_file".into(),
        args: serde_json::json!({
            "Path": existing.to_str().unwrap(),
            "Target": "1",
            "Replacement": "42"
        }),
    };
    let (out, _metrics, snap) = evaluate_tool_call_full(&edit_tc);
    assert_eq!(out.decision, "allow");
    let snap = snap.expect("edit_file must yield undo snapshot");
    assert!(snap.existed_before);
    assert_eq!(snap.before_content, orig);

    // Simulate the host applying the edit on disk.
    let after_edit = "pub fn answer() -> i32 {\n    42\n}\n";
    fs::write(&existing, after_edit).unwrap();
    assert_eq!(snap.after_hash, hash::file_hash(after_edit));
    let id1 = record_transaction_in(&hist, vec![snap]).unwrap();

    // Undo restores original file cleanly.
    let u1 = undo_transaction_in(&hist, Some(&id1), false, false).unwrap();
    assert_eq!(u1.files_restored, 1);
    assert!(!u1.results[0].deleted);
    assert_eq!(fs::read_to_string(&existing).unwrap(), orig);

    // 2. Native write_file creating a brand-new file -> undo deletes the newly created file!
    let created = dir.path().join("fresh.rs");
    let created_src = "pub fn fresh() -> bool {\n    true\n}\n";
    let create_tc = HookToolCall {
        name: "write_file".into(),
        args: serde_json::json!({
            "Path": created.to_str().unwrap(),
            "Content": created_src,
            "Overwrite": false
        }),
    };
    let (out_c, _, snap_c) = evaluate_tool_call_full(&create_tc);
    assert_eq!(out_c.decision, "allow");
    let snap_c = snap_c.expect("write_file create must yield undo snapshot");
    assert!(!snap_c.existed_before);
    fs::write(&created, created_src).unwrap();
    let id2 = record_transaction_in(&hist, vec![snap_c]).unwrap();

    // If modified after creation, CAS refuses to delete without force.
    fs::write(&created, "pub fn fresh() -> bool {\n    false\n}\n").unwrap();
    let err = undo_transaction_in(&hist, Some(&id2), false, false).unwrap_err();
    assert!(matches!(err, SympatchError::StaleFile { .. }));
    assert!(created.exists());

    // Restore expected hash and undo -> deletes newly created file cleanly!
    fs::write(&created, created_src).unwrap();
    let u2 = undo_transaction_in(&hist, Some(&id2), false, false).unwrap();
    assert_eq!(u2.files_restored, 1);
    assert!(u2.results[0].deleted);
    assert!(!created.exists());

    // 3. Syntax-denied edit produces NO undo snapshot.
    let bad_tc = HookToolCall {
        name: "edit_file".into(),
        args: serde_json::json!({
            "Path": existing.to_str().unwrap(),
            "Target": "    1",
            "Replacement": "    let broken = (;"
        }),
    };
    let (out_bad, m_bad, snap_bad) = evaluate_tool_call_full(&bad_tc);
    assert_eq!(out_bad.decision, "deny");
    assert!(m_bad.syntax_blocked);
    assert!(snap_bad.is_none());

    // 4. Backward compatibility: legacy v0.4.0 JSON without `existed_before` defaults to true.
    let legacy_json = serde_json::json!({
        "id": "0000000000000001-1-0000",
        "created_unix_ms": 1,
        "files": [{
            "path": existing,
            "before_hash": hash::file_hash(orig),
            "after_hash": hash::file_hash(after_edit),
            "before_content": orig
        }]
    });
    let parsed: UndoEntry = serde_json::from_value(legacy_json).unwrap();
    assert!(parsed.files[0].existed_before);
}

#[test]
fn create_file_and_replace_lines_work_atomically_in_batches_with_syntax_cas_and_bom() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let lib_rs = dir.path().join("lib.rs");
    let new_mod = dir.path().join("nested").join("helper.rs");
    let orig_lib = format!("{UTF8_BOM}// header v1\r\npub fn base() -> i32 {{\r\n    1\r\n}}\r\n");
    fs::write(&lib_rs, &orig_lib).unwrap();

    // 1. Atomic batch: create nested file + replace line 1 (preserving BOM & CRLF!) in lib.rs.
    //    First verify broken create_file syntax rejects the ENTIRE batch and creates NO dirs/files!
    let bad_batch = patch_batch(&BatchPatchRequest {
        files: vec![
            FilePatchRequest {
                path: lib_rs.clone(),
                ops: vec![PatchOp::ReplaceLines {
                    start_line: 1,
                    end_line: 1,
                    content: "// header v2".into(),
                    auto_indent: Some(false),
                }],
                base_file_hash: None,
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            },
            FilePatchRequest {
                path: new_mod.clone(),
                ops: vec![PatchOp::CreateFile {
                    content: "pub fn broken( {\n".into(),
                }],
                base_file_hash: None,
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            },
        ],
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap_err();
    assert!(matches!(
        bad_batch,
        SympatchError::SyntaxErrorIntroduced { .. }
    ));
    assert!(!new_mod.exists());
    assert!(!new_mod.parent().unwrap().exists());
    assert_eq!(fs::read_to_string(&lib_rs).unwrap(), orig_lib);

    // 2. Valid atomic batch: creates nested/helper.rs + updates lib.rs line 1 + auto-indents line 3.
    let lib_hash = hash::file_hash(&orig_lib);
    let ok_batch = patch_batch(&BatchPatchRequest {
        files: vec![
            FilePatchRequest {
                path: lib_rs.clone(),
                ops: vec![
                    PatchOp::ReplaceLines {
                        start_line: 1,
                        end_line: 1,
                        content: "// header v2".into(),
                        auto_indent: Some(false),
                    },
                    PatchOp::ReplaceLines {
                        start_line: 3,
                        end_line: 3,
                        content: "99".into(),
                        auto_indent: Some(true),
                    },
                ],
                base_file_hash: Some(lib_hash.clone()),
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            },
            FilePatchRequest {
                path: new_mod.clone(),
                ops: vec![
                    PatchOp::CreateFile {
                        content: "pub fn double(v: i32) -> i32 {\n    v * 2\n}\n".into(),
                    },
                    PatchOp::EnsureImport {
                        import: "use std::fmt;".into(),
                    },
                ],
                base_file_hash: None,
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            },
        ],
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();
    assert_eq!(ok_batch.files_modified, 2);
    assert!(ok_batch.results[1].created);

    let updated_lib = fs::read_to_string(&lib_rs).unwrap();
    assert!(updated_lib.starts_with(UTF8_BOM), "BOM must stay intact");
    assert!(
        updated_lib.contains("// header v2\r\npub fn base() -> i32 {\r\n    99\r\n}\r\n"),
        "CRLF and auto_indent must stay intact: {updated_lib:?}"
    );
    let created_txt = fs::read_to_string(&new_mod).unwrap();
    assert!(created_txt.contains("use std::fmt;"));
    assert!(created_txt.contains("pub fn double"));

    // 3. CreateFile refuses to overwrite an existing file.
    let dup_err = patch_file(&FilePatchRequest {
        path: new_mod.clone(),
        ops: vec![PatchOp::CreateFile {
            content: "pub fn nope() {}\n".into(),
        }],
        base_file_hash: None,
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap_err();
    assert!(matches!(dup_err, SympatchError::InvalidOperation { .. }));

    // 4. ReplaceLines rejects stale base_file_hash (line numbers may have shifted!).
    let stale_err = patch_file(&FilePatchRequest {
        path: lib_rs.clone(),
        ops: vec![PatchOp::ReplaceLines {
            start_line: 1,
            end_line: 1,
            content: "// stale".into(),
            auto_indent: None,
        }],
        base_file_hash: Some(lib_hash),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap_err();
    assert!(matches!(stale_err, SympatchError::StaleFile { .. }));

    // 5. Empty content in ReplaceLines cleanly deletes lines without leaving ghost blank lines.
    let del = apply_ops_in_memory(
        "// drop me\npub fn keep() -> i32 {\n    1\n}\n",
        Language::Rust,
        "t.rs",
        &[PatchOp::ReplaceLines {
            start_line: 1,
            end_line: 1,
            content: String::new(),
            auto_indent: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert_eq!(del.patched_source, "pub fn keep() -> i32 {\n    1\n}\n");

    // 6. Unified multi-file undo (existing modified + newly created) restores lib.rs AND deletes helper.rs!
    let undo_id = record_transaction_in(
        &hist,
        vec![
            sympatch::history::UndoFileSnapshot {
                path: lib_rs.clone(),
                before_hash: hash::file_hash(&orig_lib),
                after_hash: hash::file_hash(&updated_lib),
                before_content: orig_lib.clone(),
                after_content: Some(updated_lib.clone()),
                existed_before: true,
            },
            sympatch::history::UndoFileSnapshot {
                path: new_mod.clone(),
                before_hash: hash::file_hash(""),
                after_hash: hash::file_hash(&created_txt),
                before_content: String::new(),
                after_content: Some(created_txt.clone()),
                existed_before: false,
            },
        ],
    )
    .unwrap();
    let undone = undo_transaction_in(&hist, Some(&undo_id), false, false).unwrap();
    assert_eq!(undone.files_restored, 2);
    assert_eq!(fs::read_to_string(&lib_rs).unwrap(), orig_lib);
    assert!(!new_mod.exists());
    assert!(list_entries_in(&hist).unwrap().is_empty());
}

#[test]
fn gitignore_parallel_refs_and_atomic_rename_project_across_languages() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let gen_dir = dir.path().join("generated_out");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&gen_dir).unwrap();

    // Custom .gitignore ignoring `generated_out/` and `*.gen.rs`
    fs::write(dir.path().join(".gitignore"), "generated_out/\n*.gen.rs\n").unwrap();

    // Create 10 real source files (triggers parallel scan workers!) + 2 gitignored files.
    let mut rs_files = Vec::new();
    for i in 0..8 {
        let p = src.join(format!("mod_{i}.rs"));
        let prefix = if i == 0 { UTF8_BOM } else { "" };
        fs::write(
            &p,
            format!(
                "{prefix}// oldToken in comment\npub fn fn_{i}() -> &'static str {{\n    let s = \"oldToken\";\n    let _ = oldToken();\n    s\n}}\n"
            ),
        )
        .unwrap();
        rs_files.push(p);
    }
    let ts_file = src.join("client.ts");
    fs::write(
        &ts_file,
        "export function oldToken(): number {\n  return 1;\n}\nexport function callIt(): number {\n  return oldToken();\n}\n",
    )
    .unwrap();
    let py_file = src.join("worker.py");
    fs::write(
        &py_file,
        "# oldToken comment\ndef run():\n    return oldToken()\n",
    )
    .unwrap();

    // Gitignored files must be skipped by default!
    let ignored_1 = gen_dir.join("auto.rs");
    let ignored_2 = src.join("schema.gen.rs");
    fs::write(&ignored_1, "pub fn oldToken() {}\n").unwrap();
    fs::write(&ignored_2, "pub fn oldToken() {}\n").unwrap();

    // 1. Parallel refs respects .gitignore by default (10 files: 8 rs + 1 ts + 1 py -> 8 + 2 + 1 = 11 hits).
    let report = find_references(dir.path(), "oldToken", None).unwrap();
    assert_eq!(report.files_scanned, 10);
    assert_eq!(report.total_hits, 11);
    assert!(!report.truncated);
    // Deterministic sorted order by path!
    for w in report.hits.windows(2) {
        assert!(
            (w[0].path.as_str(), w[0].line, w[0].column)
                <= (w[1].path.as_str(), w[1].line, w[1].column)
        );
    }

    // With respect_gitignore = false, both ignored files are included (12 files, 13 hits).
    let all_report = find_references_with_options(dir.path(), "oldToken", None, false).unwrap();
    assert_eq!(all_report.files_scanned, 12);
    assert_eq!(all_report.total_hits, 13);

    // 2. rename_project dry_run returns full diffs without modifying disk.
    let dry = rename_project(&ProjectRenameRequest {
        root: dir.path().to_path_buf(),
        identifier: "oldToken".into(),
        new_name: "newToken".into(),
        dry_run: true,
        allow_syntax_errors: false,
        max_files: None,
        respect_gitignore: true,
    })
    .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.files_modified, 0);
    assert_eq!(dry.results.len(), 10);
    assert_eq!(dry.total_occurrences_renamed, 11);
    assert!(fs::read_to_string(&ts_file).unwrap().contains("oldToken"));

    // 3. rename_project rejects reserved keyword (introduces syntax error) and touches ZERO files!
    let kw_err = rename_project(&ProjectRenameRequest {
        root: dir.path().to_path_buf(),
        identifier: "oldToken".into(),
        new_name: "else".into(),
        dry_run: false,
        allow_syntax_errors: false,
        max_files: None,
        respect_gitignore: true,
    })
    .unwrap_err();
    assert!(matches!(
        kw_err,
        SympatchError::SyntaxErrorIntroduced { .. }
    ));
    assert!(fs::read_to_string(&ts_file).unwrap().contains("oldToken"));

    // 4. max_files safety cap rejects when exceeded.
    let cap_err = rename_project(&ProjectRenameRequest {
        root: dir.path().to_path_buf(),
        identifier: "oldToken".into(),
        new_name: "newToken".into(),
        dry_run: false,
        allow_syntax_errors: false,
        max_files: Some(3),
        respect_gitignore: true,
    })
    .unwrap_err();
    assert!(matches!(cap_err, SympatchError::InvalidOperation { .. }));

    // 5. Real rename_project updates all 10 files atomically, preserves BOM, skips comments/strings/gitignored files!
    let real = rename_project(&ProjectRenameRequest {
        root: dir.path().to_path_buf(),
        identifier: "oldToken".into(),
        new_name: "newToken".into(),
        dry_run: false,
        allow_syntax_errors: false,
        max_files: None,
        respect_gitignore: true,
    })
    .unwrap();
    assert_eq!(real.files_modified, 10);
    assert_eq!(real.total_occurrences_renamed, 11);

    let mod0 = fs::read_to_string(&rs_files[0]).unwrap();
    assert!(mod0.starts_with(UTF8_BOM), "BOM preserved on rename");
    assert!(mod0.contains("// oldToken in comment"));
    assert!(mod0.contains("let s = \"oldToken\";"));
    assert!(mod0.contains("let _ = newToken();"));

    assert!(fs::read_to_string(&ts_file).unwrap().contains("newToken()"));
    assert!(fs::read_to_string(&py_file).unwrap().contains("newToken()"));
    // Gitignored files untouched!
    assert!(fs::read_to_string(&ignored_1).unwrap().contains("oldToken"));
    assert!(fs::read_to_string(&ignored_2).unwrap().contains("oldToken"));
}

#[test]
fn outline_filters_and_read_line_range_slice_symbol_and_raw_lines() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("big.rs");
    let mut src = format!("{UTF8_BOM}// line 1 banner\n// line 2 banner\n\n");
    src.push_str("pub struct Engine {\n    pub n: i32,\n}\n\n");
    src.push_str("impl Engine {\n");
    src.push_str("    pub fn compute_alpha(&self, x: i32) -> i32 {\n");
    for i in 1..=20 {
        src.push_str(&format!("        let v{i} = x + {i};\n"));
    }
    src.push_str("        v20\n");
    src.push_str("    }\n\n");
    src.push_str("    pub fn compute_beta(&self) -> i32 {\n        self.n\n    }\n");
    src.push_str("}\n\n");
    src.push_str("pub fn standalone_helper() -> i32 {\n    0\n}\n");
    fs::write(&file, &src).unwrap();

    // 1. Outline filters: max_depth = 0 returns top-level items only (Engine, impl Engine, standalone_helper).
    let outline = outline_file(&file).unwrap();
    assert_eq!(outline.symbols.len(), 5);

    let top_only = filter_outline_symbols(
        &outline,
        &OutlineFilter {
            query: None,
            kind: None,
            max_depth: Some(0),
        },
    );
    assert_eq!(top_only.len(), 3);
    assert!(top_only.iter().all(|s| !s.qualified_name.contains("::")));

    // Filter by kind = Method + query = "BETA" (case-insensitive)
    let beta_only = filter_outline_symbols(
        &outline,
        &OutlineFilter {
            query: Some("BETA".into()),
            kind: Some(SymbolKind::Method),
            max_depth: None,
        },
    );
    assert_eq!(beta_only.len(), 1);
    assert_eq!(beta_only[0].qualified_name, "Engine::compute_beta");

    // 2. Scoped read with start_line..=end_line slices a long symbol while keeping full symbol_hash!
    let full_alpha =
        read_symbol_slice_from_file(&file, "Engine::compute_alpha", true, None, None).unwrap();
    let sliced = read_symbol_slice_from_file(
        &file,
        "Engine::compute_alpha",
        true,
        Some(full_alpha.start_line + 2),
        Some(full_alpha.start_line + 5),
    )
    .unwrap();
    assert!(sliced.truncated);
    assert_eq!(sliced.symbol_hash, full_alpha.symbol_hash);
    assert_eq!(sliced.symbol_start_line, Some(full_alpha.start_line));
    assert_eq!(sliced.symbol_end_line, Some(full_alpha.end_line));
    assert_eq!(sliced.source.lines().count(), 4);
    assert!(sliced.source.contains("let v2 ="));

    // Non-overlapping line range returns clean InvalidOperation.
    let bad_slice =
        read_symbol_slice_from_file(&file, "Engine::compute_alpha", true, Some(1), Some(2))
            .unwrap_err();
    assert!(matches!(bad_slice, SympatchError::InvalidOperation { .. }));

    // 3. Raw line range read returns lines 1..=2 cleanly without eating UTF-8 BOM into line text.
    let raw = read_lines_from_file(&file, 1, Some(2)).unwrap();
    assert_eq!(raw.start_line, 1);
    assert_eq!(raw.end_line, 2);
    assert_eq!(raw.file_hash, outline.file_hash);
    assert_eq!(raw.source, "// line 1 banner\n// line 2 banner");
}

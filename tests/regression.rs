use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::hash;
use sympatch::lang::{Language, index_source};
use sympatch::merge::{
    BatchPatchRequest, FilePatchRequest, outline_file, patch_batch, patch_file,
    read_symbol_from_file,
};
use sympatch::patch::{InsertPosition, PatchOp, PatchOptions, apply_ops_in_memory};

#[test]
fn crlf_windows_file_stays_crlf_after_all_operations() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("win.rs");
    let src = "pub struct App {\r\n    pub port: u16,\r\n}\r\n\r\nimpl App {\r\n    pub fn port(&self) -> u16 {\r\n        self.port\r\n    }\r\n}\r\n\r\npub fn unused() -> i32 {\r\n    0\r\n}\r\n";
    fs::write(&path, src).unwrap();

    let res = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![
            PatchOp::ReplaceBody {
                symbol: "App::port".into(),
                content: "self.port.max(1024)".into(),
                expected_symbol_hash: None,
            },
            PatchOp::InsertInside {
                symbol: "impl App".into(),
                content: "pub fn is_priv(&self) -> bool {\n    self.port < 1024\n}".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            },
            PatchOp::DeleteSymbol {
                symbol: "unused".into(),
                expected_symbol_hash: None,
            },
        ],
        base_file_hash: None,
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    assert!(res.syntax_valid);
    let after = fs::read_to_string(&path).unwrap();
    assert!(after.contains("\r\n"));
    // Every '\n' MUST be preceded by '\r' (zero bare LF leaks!).
    let bytes = after.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            assert!(
                i > 0 && bytes[i - 1] == b'\r',
                "bare LF found at byte {i} in CRLF file:\n{after:?}"
            );
        }
    }
    assert!(after.contains("self.port.max(1024)"));
    assert!(after.contains("pub fn is_priv"));
    assert!(!after.contains("unused"));
}

#[test]
fn utf8_vietnamese_cjk_emoji_byte_offsets_preserved() {
    let src = r#"/// Hàm chào tiếng Việt 🚀 — 日本語コメント
pub fn chao_mung(ten: &str) -> String {
    format!("Xin chào, {ten}! 🎉")
}

/// Giữ nguyên toàn bộ chuỗi đa byte ở hàm bên dưới.
pub fn tinh_tong(a: i32, b: i32) -> i32 {
    let note = "Tổng hai số: 日本語 / Tiếng Việt ✅";
    let _ = note;
    a + b
}
"#;
    let out = apply_ops_in_memory(
        src,
        Language::Rust,
        "unicode.rs",
        &[PatchOp::ReplaceBody {
            symbol: "tinh_tong".into(),
            content: "let note = \"Tổng mới: Tiếng Việt chuẩn 100% 🔥\";\nlet _ = note;\na.wrapping_add(b)".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();

    assert!(out.syntax_valid);
    assert!(
        out.patched_source
            .contains("Hàm chào tiếng Việt 🚀 — 日本語コメント")
    );
    assert!(out.patched_source.contains("Xin chào, {ten}! 🎉"));
    assert!(
        out.patched_source
            .contains("Giữ nguyên toàn bộ chuỗi đa byte")
    );
    assert!(
        out.patched_source
            .contains("Tổng mới: Tiếng Việt chuẩn 100% 🔥")
    );
}

#[test]
fn indentation_drift_auto_reindents_cleanly() {
    let src = r#"pub struct Engine;

impl Engine {
    pub fn run(&self, x: i32) -> i32 {
        x + 1
    }
}
"#;
    // Agent supplies wildly drifted 2-space / 0-space replacement.
    let drifted = "  pub fn run(&self, x: i32) -> i32 {\n    let y = x * 2;\n    y + 1\n  }";
    let out = apply_ops_in_memory(
        src,
        Language::Rust,
        "engine.rs",
        &[PatchOp::ReplaceSymbol {
            symbol: "Engine::run".into(),
            content: drifted.into(),
            preserve_leading: None,
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();

    assert!(out.syntax_valid);
    assert!(out.patched_source.contains(
        "impl Engine {\n    pub fn run(&self, x: i32) -> i32 {\n      let y = x * 2;\n      y + 1\n    }\n}"
    ));
}

#[test]
fn replace_symbol_leading_preservation_modes() {
    let src = r#"/// Original doc.
#[inline]
pub fn score(x: i32) -> i32 {
    x
}
"#;
    // Default (None) + content without docs/attrs => preserves existing docs/attrs.
    let preserved = apply_ops_in_memory(
        src,
        Language::Rust,
        "score.rs",
        &[PatchOp::ReplaceSymbol {
            symbol: "score".into(),
            content: "pub fn score(x: i32) -> i32 {\n    x * 2\n}".into(),
            preserve_leading: None,
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(preserved.patched_source.contains("/// Original doc."));
    assert!(preserved.patched_source.contains("#[inline]"));
    assert!(preserved.patched_source.contains("x * 2"));

    // Explicit preserve_leading: Some(false) => replaces docs/attrs too.
    let replaced_all = apply_ops_in_memory(
        src,
        Language::Rust,
        "score.rs",
        &[PatchOp::ReplaceSymbol {
            symbol: "score".into(),
            content: "pub fn score(x: i32) -> i32 {\n    x * 3\n}".into(),
            preserve_leading: Some(false),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(!replaced_all.patched_source.contains("/// Original doc."));
    assert!(!replaced_all.patched_source.contains("#[inline]"));
    assert!(replaced_all.patched_source.contains("x * 3"));
}

#[test]
fn syntax_guard_leaves_disk_untouched_and_allows_explicit_override() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("guard.rs");
    let orig = "pub fn stable() -> i32 {\n    7\n}\n";
    fs::write(&path, orig).unwrap();
    let orig_hash = hash::file_hash(orig);

    let err = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "stable".into(),
            content: "if true { (".into(),
            expected_symbol_hash: None,
        }],
        base_file_hash: None,
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap_err();
    assert!(matches!(err, SympatchError::SyntaxErrorIntroduced { .. }));

    // Disk file is completely unchanged byte-for-byte.
    let on_disk = fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, orig);
    assert_eq!(hash::file_hash(&on_disk), orig_hash);

    // Explicit allow_syntax_errors: true permits writing and marks syntax_valid = false.
    let forced = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "stable".into(),
            content: "if true { (".into(),
            expected_symbol_hash: None,
        }],
        base_file_hash: None,
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: true,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();
    assert!(!forced.syntax_valid);
    assert!(forced.changed);
}

#[test]
fn ambiguous_symbol_reports_candidates_and_resolves_via_qualified_or_ordinal() {
    let src = r#"export class Alpha {
  run(): number {
    return 1;
  }
}

export class Beta {
  run(): number {
    return 2;
  }
}
"#;
    let err = apply_ops_in_memory(
        src,
        Language::TypeScript,
        "dup.ts",
        &[PatchOp::ReplaceBody {
            symbol: "run".into(),
            content: "return 99;".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap_err();

    match err {
        SympatchError::AmbiguousSymbol { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
            assert_eq!(candidates[0].qualified_name, "Alpha.run");
            assert_eq!(candidates[1].qualified_name, "Beta.run");
        }
        other => panic!("expected AmbiguousSymbol, got {other:?}"),
    }

    // Qualified path targets Beta.run unambiguously.
    let ok = apply_ops_in_memory(
        src,
        Language::TypeScript,
        "dup.ts",
        &[PatchOp::ReplaceBody {
            symbol: "Beta.run".into(),
            content: "return 99;".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(ok.syntax_valid);
    assert!(ok.patched_source.contains("return 1;"));
    assert!(ok.patched_source.contains("return 99;"));
}

#[test]
fn scoped_rename_only_touches_target_scope_and_auto_merges_concurrently() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scoped.rs");
    fs::write(
        &path,
        r#"pub fn first(val: i32) -> i32 {
    let msg = "val";
    let _ = msg;
    val + 1
}

pub fn second(val: i32) -> i32 {
    val + 2
}
"#,
    )
    .unwrap();

    let snap_first = read_symbol_from_file(&path, "first", true).unwrap();
    let snap_second = read_symbol_from_file(&path, "second", true).unwrap();

    // Agent A edits `second`.
    patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "second".into(),
            content: "val * 10".into(),
            expected_symbol_hash: Some(snap_second.symbol_hash),
        }],
        base_file_hash: Some(snap_second.file_hash.clone()),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    // Agent B tries a FILE-WIDE rename against the stale base_file_hash -> MUST reject as StaleFile!
    let err_wide = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::RenameSymbol {
            symbol: "first".into(),
            new_name: "primary".into(),
            scope: None,
            expected_symbol_hash: Some(snap_first.symbol_hash.clone()),
        }],
        base_file_hash: Some(snap_first.file_hash.clone()),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap_err();
    assert!(matches!(err_wide, SympatchError::StaleFile { .. }));

    // Agent B performs a SCOPED rename inside `first` with expected_symbol_hash -> auto-merges cleanly!
    let res_scoped = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::RenameSymbol {
            symbol: "val".into(),
            new_name: "amount".into(),
            scope: Some("first".into()),
            expected_symbol_hash: Some(snap_first.symbol_hash),
        }],
        base_file_hash: Some(snap_first.file_hash),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();
    assert!(res_scoped.merged_concurrently);
    assert!(res_scoped.syntax_valid);

    let final_src = fs::read_to_string(&path).unwrap();
    assert!(final_src.contains("pub fn first(amount: i32) -> i32"));
    assert!(final_src.contains("let msg = \"val\";"));
    assert!(final_src.contains("amount + 1"));
    assert!(final_src.contains("pub fn second(val: i32) -> i32"));
    assert!(final_src.contains("val * 10"));
}

#[test]
fn stale_file_without_symbol_hash_and_deleted_symbol_conflict() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("drift.rs");
    fs::write(
        &path,
        "pub fn keep() -> i32 {\n    1\n}\n\npub fn target() -> i32 {\n    2\n}\n",
    )
    .unwrap();

    let snap_target = read_symbol_from_file(&path, "target", true).unwrap();

    // Agent A deletes `target`.
    patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::DeleteSymbol {
            symbol: "target".into(),
            expected_symbol_hash: Some(snap_target.symbol_hash.clone()),
        }],
        base_file_hash: Some(snap_target.file_hash.clone()),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    // Agent B tries editing `keep` with stale base_file_hash and NO expected_symbol_hash -> StaleFile.
    let err_stale = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "keep".into(),
            content: "10".into(),
            expected_symbol_hash: None,
        }],
        base_file_hash: Some(snap_target.file_hash.clone()),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap_err();
    assert!(matches!(err_stale, SympatchError::StaleFile { .. }));

    // Agent C tries editing deleted `target` with its old symbol hash -> SymbolConflict (<deleted>).
    let err_del = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "target".into(),
            content: "20".into(),
            expected_symbol_hash: Some(snap_target.symbol_hash),
        }],
        base_file_hash: Some(snap_target.file_hash),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap_err();
    match err_del {
        SympatchError::SymbolConflict(details) => {
            assert_eq!(details.actual_hash, "<deleted>");
        }
        other => panic!("expected SymbolConflict, got {other:?}"),
    }
}

#[test]
fn multi_op_sequence_touching_same_symbol_honors_initial_cas_hash() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("seq.rs");
    fs::write(&path, "pub fn one() -> i32 {\n    1\n}\n").unwrap();

    let snap = read_symbol_from_file(&path, "one", true).unwrap();

    let res = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![
            PatchOp::ReplaceBody {
                symbol: "one".into(),
                content: "11".into(),
                expected_symbol_hash: Some(snap.symbol_hash.clone()),
            },
            PatchOp::InsertAfter {
                symbol: "one".into(),
                content: "pub fn two() -> i32 {\n    22\n}".into(),
                expected_symbol_hash: Some(snap.symbol_hash),
            },
        ],
        base_file_hash: Some(snap.file_hash),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    assert!(res.syntax_valid);
    assert_eq!(res.ops_applied, 2);
    let after = fs::read_to_string(&path).unwrap();
    assert!(after.contains("11"));
    assert!(after.contains("pub fn two()"));
}

#[test]
fn all_supported_languages_structural_roundtrip() {
    // 1. TypeScript + TSX
    let ts_src = "export class Repo {\n  get(id: string): string {\n    return id;\n  }\n}\n";
    let ts_out = apply_ops_in_memory(
        ts_src,
        Language::TypeScript,
        "repo.ts",
        &[
            PatchOp::InsertInside {
                symbol: "Repo".into(),
                content: "has(id: string): boolean {\n  return id.length > 0;\n}".into(),
                position: Some(InsertPosition::Top),
                expected_symbol_hash: None,
            },
            PatchOp::ReplaceBody {
                symbol: "Repo.get".into(),
                content: "return id.trim();".into(),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(ts_out.syntax_valid);
    assert!(ts_out.patched_source.contains("has(id: string): boolean"));
    assert!(ts_out.patched_source.contains("return id.trim();"));

    // 2. TSX component
    let tsx_src = "export function Badge({ label }: { label: string }) {\n  return <span>{label}</span>;\n}\n";
    let tsx_out = apply_ops_in_memory(
        tsx_src,
        Language::Tsx,
        "Badge.tsx",
        &[PatchOp::ReplaceBody {
            symbol: "Badge".into(),
            content: "return <strong className=\"badge\">{label}</strong>;".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(tsx_out.syntax_valid);
    assert!(
        tsx_out
            .patched_source
            .contains("<strong className=\"badge\">")
    );

    // 3. JavaScript
    let js_src = "export function format(v) {\n  return String(v);\n}\n";
    let js_out = apply_ops_in_memory(
        js_src,
        Language::JavaScript,
        "fmt.js",
        &[
            PatchOp::InsertBefore {
                symbol: "format".into(),
                content: "export function isEmpty(v) {\n  return !v;\n}".into(),
                expected_symbol_hash: None,
            },
            PatchOp::RenameSymbol {
                symbol: "format".into(),
                new_name: "formatValue".into(),
                scope: None,
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(js_out.syntax_valid);
    assert!(js_out.patched_source.contains("export function isEmpty(v)"));
    assert!(
        js_out
            .patched_source
            .contains("export function formatValue(v)")
    );

    // 4. Go
    let go_src = "package api\n\ntype Client struct {\n\tHost string\n}\n\nfunc (c *Client) Ping() string {\n\treturn c.Host\n}\n";
    let go_out = apply_ops_in_memory(
        go_src,
        Language::Go,
        "client.go",
        &[
            PatchOp::ReplaceBody {
                symbol: "Client.Ping".into(),
                content: "return \"https://\" + c.Host".into(),
                expected_symbol_hash: None,
            },
            PatchOp::InsertAfter {
                symbol: "Client.Ping".into(),
                content: "func (c *Client) Close() error {\n\treturn nil\n}".into(),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(go_out.syntax_valid);
    assert!(
        go_out
            .patched_source
            .contains("\treturn \"https://\" + c.Host")
    );
    assert!(
        go_out
            .patched_source
            .contains("func (c *Client) Close() error")
    );

    // 5. Python
    let py_src = "class Worker:\n    def start(self):\n        return True\n";
    let py_out = apply_ops_in_memory(
        py_src,
        Language::Python,
        "worker.py",
        &[
            PatchOp::InsertInside {
                symbol: "Worker".into(),
                content: "def stop(self):\n    return False".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            },
            PatchOp::ReplaceBody {
                symbol: "Worker.start".into(),
                content: "self.running = True\nreturn self.running".into(),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(py_out.syntax_valid);
    assert!(py_out.patched_source.contains("self.running = True"));
    assert!(py_out.patched_source.contains("    def stop(self):"));
}

#[test]
fn dry_run_produces_unified_diff_without_modifying_disk() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("dry.rs");
    let orig = "pub fn answer() -> i32 {\n    41\n}\n";
    fs::write(&path, orig).unwrap();

    let res = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "answer".into(),
            content: "42".into(),
            expected_symbol_hash: None,
        }],
        base_file_hash: None,
        base_symbol_hashes: BTreeMap::new(),
        dry_run: true,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    assert!(res.dry_run);
    assert!(res.changed);
    assert!(res.diff.contains("-    41"));
    assert!(res.diff.contains("+    42"));
    assert_eq!(fs::read_to_string(&path).unwrap(), orig);
}

#[test]
fn multi_file_batch_opposite_lock_order_never_deadlocks() {
    let dir = TempDir::new().unwrap();
    let file_a = dir.path().join("a.rs");
    let file_b = dir.path().join("b.rs");
    fs::write(
        &file_a,
        "pub fn left() -> i32 {\n    0\n}\n\npub fn right() -> i32 {\n    0\n}\n",
    )
    .unwrap();
    fs::write(
        &file_b,
        "pub fn left() -> i32 {\n    0\n}\n\npub fn right() -> i32 {\n    0\n}\n",
    )
    .unwrap();

    for round in 1..=10 {
        let oa = outline_file(&file_a).unwrap();
        let ob = outline_file(&file_b).unwrap();

        let fa_left = oa
            .symbols
            .iter()
            .find(|s| s.name == "left")
            .unwrap()
            .symbol_hash
            .clone();
        let fa_right = oa
            .symbols
            .iter()
            .find(|s| s.name == "right")
            .unwrap()
            .symbol_hash
            .clone();
        let fb_left = ob
            .symbols
            .iter()
            .find(|s| s.name == "left")
            .unwrap()
            .symbol_hash
            .clone();
        let fb_right = ob
            .symbols
            .iter()
            .find(|s| s.name == "right")
            .unwrap()
            .symbol_hash
            .clone();

        let barrier = Arc::new(Barrier::new(2));

        // Thread 1 locks [a, b] editing `left`
        let b1 = barrier.clone();
        let a1 = file_a.clone();
        let b1_path = file_b.clone();
        let fha1 = oa.file_hash.clone();
        let fhb1 = ob.file_hash.clone();
        let t1 = thread::spawn(move || {
            b1.wait();
            patch_batch(&BatchPatchRequest {
                files: vec![
                    FilePatchRequest {
                        path: a1,
                        ops: vec![PatchOp::ReplaceBody {
                            symbol: "left".into(),
                            content: format!("{round}"),
                            expected_symbol_hash: Some(fa_left),
                        }],
                        base_file_hash: Some(fha1),
                        base_symbol_hashes: BTreeMap::new(),
                        dry_run: false,
                        allow_syntax_errors: false,
                        verify_compiler: false,
                        idempotency_key: None,
                    },
                    FilePatchRequest {
                        path: b1_path,
                        ops: vec![PatchOp::ReplaceBody {
                            symbol: "left".into(),
                            content: format!("{round}"),
                            expected_symbol_hash: Some(fb_left),
                        }],
                        base_file_hash: Some(fhb1),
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
        });

        // Thread 2 locks [b, a] (REVERSED ORDER!) editing `right`
        let b2 = barrier.clone();
        let a2 = file_a.clone();
        let b2_path = file_b.clone();
        let fha2 = oa.file_hash.clone();
        let fhb2 = ob.file_hash.clone();
        let t2 = thread::spawn(move || {
            b2.wait();
            patch_batch(&BatchPatchRequest {
                files: vec![
                    FilePatchRequest {
                        path: b2_path,
                        ops: vec![PatchOp::ReplaceBody {
                            symbol: "right".into(),
                            content: format!("{}", round * 100),
                            expected_symbol_hash: Some(fb_right),
                        }],
                        base_file_hash: Some(fhb2),
                        base_symbol_hashes: BTreeMap::new(),
                        dry_run: false,
                        allow_syntax_errors: false,
                        verify_compiler: false,
                        idempotency_key: None,
                    },
                    FilePatchRequest {
                        path: a2,
                        ops: vec![PatchOp::ReplaceBody {
                            symbol: "right".into(),
                            content: format!("{}", round * 100),
                            expected_symbol_hash: Some(fa_right),
                        }],
                        base_file_hash: Some(fha2),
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
        });

        t1.join().unwrap().unwrap();
        t2.join().unwrap().unwrap();
    }

    let final_a = fs::read_to_string(&file_a).unwrap();
    let final_b = fs::read_to_string(&file_b).unwrap();
    assert!(final_a.contains("    10\n"));
    assert!(final_a.contains("    1000\n"));
    assert!(final_b.contains("    10\n"));
    assert!(final_b.contains("    1000\n"));
}

#[test]
fn outline_plus_single_symbol_read_saves_over_half_bytes_on_large_module() {
    let mut big = String::new();
    for i in 0..25 {
        big.push_str(&format!(
            "/// Processes batch item {i} with detailed validation and state transition.\n\
             pub fn process_item_{i}(input: &[u64], threshold: u64) -> u64 {{\n\
                 let mut acc = 0u64;\n\
                 for &value in input {{\n\
                     if value >= threshold {{\n\
                         acc = acc.saturating_add(value.wrapping_mul({i} + 1));\n\
                     }} else {{\n\
                         acc = acc.saturating_add(value / 2);\n\
                     }}\n\
                 }}\n\
                 if acc > 10_000 {{\n\
                     acc - 10_000\n\
                 }} else {{\n\
                     acc\n\
                 }}\n\
             }}\n\n"
        ));
    }

    let outline = index_source(&big, Language::Rust, "big.rs").unwrap();
    assert_eq!(outline.symbols.len(), 25);

    let compact_outline = serde_json::to_string(
        &outline
            .symbols
            .iter()
            .map(|s| (&s.qualified_name, s.start_line, s.end_line, &s.symbol_hash))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let target =
        sympatch::patch::read_symbol(&big, Language::Rust, "big.rs", "process_item_12", true)
            .unwrap();

    let combined = compact_outline.len() + target.source.len();
    assert!(
        combined * 3 < big.len(),
        "expected >66% reduction: combined={combined}, full={}",
        big.len()
    );
}

#[test]
fn nested_rust_mod_and_replace_body_brace_variants() {
    let src = r#"pub mod inner {
    pub struct Bag {
        pub count: usize,
    }

    impl Bag {
        pub fn get(&self) -> usize {
            self.count
        }

        pub fn clear(&mut self) {
            self.count = 0;
        }
    }
}
"#;
    let out = apply_ops_in_memory(
        src,
        Language::Rust,
        "nested.rs",
        &[
            // Braced multi-line input
            PatchOp::ReplaceBody {
                symbol: "inner::Bag::get".into(),
                content: "{\n    let c = self.count;\n    c\n}".into(),
                expected_symbol_hash: None,
            },
            // Empty braced input
            PatchOp::ReplaceBody {
                symbol: "inner::Bag::clear".into(),
                content: "{}".into(),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();

    assert!(out.syntax_valid);
    assert!(
        out.patched_source
            .contains("        pub fn get(&self) -> usize {\n            let c = self.count;\n            c\n        }")
    );
    assert!(out.patched_source.contains("pub fn clear(&mut self) {}"));
}

#[test]
fn python_single_line_body_expansion_and_decorator_preservation() {
    let src = "@lru_cache\ndef compute(x: int) -> int: pass\n";
    let out = apply_ops_in_memory(
        src,
        Language::Python,
        "py_edge.py",
        &[PatchOp::ReplaceBody {
            symbol: "compute".into(),
            content: "res = x * x\nreturn res".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();

    assert!(out.syntax_valid);
    assert!(
        out.patched_source
            .contains("@lru_cache\ndef compute(x: int) -> int:\n    res = x * x\n    return res\n")
    );
}

#[test]
fn rust_borrow_raw_identifier_has_zero_syntax_errors() {
    let src = r#"pub fn parse_raw(raw: String) -> usize {
    let r = &raw;
    r.len()
}
"#;
    let outline = index_source(src, Language::Rust, "raw_ident.rs").unwrap();
    assert!(
        outline.syntax_errors.is_empty(),
        "unexpected syntax errors on &raw: {:?}",
        outline.syntax_errors
    );
}

#[test]
fn token_stream_heals_multiline_to_single_line_and_mid_line_expressions() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("expr.rs");
    fs::write(
        &file,
        "pub fn run(a: i32, b: i32, c: i32) -> i32 {\n    let total = combine(a, b, c);\n    total\n}\n",
    )
    .unwrap();

    let payload = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "combine(\n    a,\n    b,\n    c\n)",
                "Replacement": "combine(a, b, c + 1)"
            }
        }
    });

    let (out, metrics) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&payload.to_string());
    assert_eq!(out.decision, "allow");
    assert_eq!(metrics.healed_tokens, 1);
    let ov = out.overwrite.expect("expected mid-line token overwrite");
    assert_eq!(ov["Target"].as_str().unwrap(), "combine(a, b, c)");
    assert_eq!(ov["Replacement"].as_str().unwrap(), "combine(a, b, c + 1)");
}

#[test]
fn token_stream_healed_target_with_broken_replacement_still_denied_by_syntax_guard() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("guard_tok.rs");
    fs::write(
        &file,
        "pub fn check(a: i32, b: i32) -> i32 {\n    let out =\n        a.saturating_add(b);\n    out\n}\n",
    )
    .unwrap();

    let payload = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "let out = a.saturating_add(b);",
                "Replacement": "let out = a.saturating_add(;"
            }
        }
    });

    let (out, metrics) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&payload.to_string());
    assert_eq!(out.decision, "deny");
    assert!(metrics.syntax_blocked);
}

#[test]
fn token_stream_handles_rust_lifetimes_char_literals_utf8_and_short_targets() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("lifetimes.rs");
    fs::write(
        &file,
        "pub fn label<'a>(prefix: &'a str, ch: char) -> &'a str {\n    let _nl = '\\n';\n    let _note = \"Xin chào 🚀\";\n    let out =\n        if ch == 'x' { prefix } else { \"default\" };\n    out\n}\n",
    )
    .unwrap();

    let ok_payload = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "let out = if ch == 'x' { prefix } else { \"default\" };",
                "Replacement": "let out = if ch == 'y' { prefix } else { \"fallback\" };"
            }
        }
    });
    let (out, metrics) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&ok_payload.to_string());
    assert_eq!(out.decision, "allow");
    assert_eq!(metrics.healed_tokens, 1);
    assert!(out.overwrite.is_some());

    let short_payload = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "out ;",
                "Replacement": "prefix"
            }
        }
    });
    let (out_short, metrics_short) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&short_payload.to_string());
    assert_eq!(out_short.decision, "allow");
    assert!(out_short.overwrite.is_none());
    assert_eq!(metrics_short.healed_tokens, 0);
}

#[test]
fn token_stream_handles_python_triple_quoted_strings_and_wrapping() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("fmt.py");
    fs::write(
        &file,
        "def render(a: int, b: int) -> str:\n    doc = \"\"\"keep  two  spaces\"\"\"\n    res = (\n        a + b\n    )\n    return f\"{doc}:{res}\"\n",
    )
    .unwrap();

    let ok_payload = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "res = (a + b)",
                "Replacement": "res = (a * b)"
            }
        }
    });
    let (out, metrics) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&ok_payload.to_string());
    assert_eq!(out.decision, "allow");
    assert_eq!(metrics.healed_tokens, 1);
    let ov = out.overwrite.unwrap();
    assert_eq!(
        ov["Target"].as_str().unwrap(),
        "    res = (\n        a + b\n    )"
    );
    assert_eq!(ov["Replacement"].as_str().unwrap(), "    res = (a * b)");

    let bad_str = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "doc = \"\"\"keep two spaces\"\"\"",
                "Replacement": "doc = \"\"\"changed\"\"\""
            }
        }
    });
    let (out2, metrics2) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&bad_str.to_string());
    assert_eq!(out2.decision, "allow");
    assert!(out2.overwrite.is_none());
    assert_eq!(metrics2.healed_tokens, 0);
}

#[test]
fn c_and_cpp_indexing_structural_patching_and_syntax_guard() {
    // 1. C file: struct, enum, typedef, macro, pointer-returning function
    let c_src = r#"#include <stddef.h>

typedef unsigned int u32_t;

#define CLAMP(x, lo, hi) ((x) < (lo) ? (lo) : ((x) > (hi) ? (hi) : (x)))

struct Buffer {
    size_t len;
};

enum Status {
    STATUS_OK = 0,
    STATUS_ERR = 1,
};

/* Allocates buffer pointer. */
void *alloc_buf(size_t n) {
    return (void *)n;
}
"#;
    let c_outline = index_source(c_src, Language::C, "buf.c").unwrap();
    assert!(c_outline.syntax_errors.is_empty());
    let c_names: Vec<&str> = c_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        c_names,
        vec!["u32_t", "CLAMP", "Buffer", "Status", "alloc_buf"]
    );

    let c_patched = apply_ops_in_memory(
        c_src,
        Language::C,
        "buf.c",
        &[
            PatchOp::ReplaceBody {
                symbol: "alloc_buf".into(),
                content: "if (n == 0) return NULL;\nreturn (void *)n;".into(),
                expected_symbol_hash: None,
            },
            PatchOp::RenameSymbol {
                symbol: "alloc_buf".into(),
                new_name: "create_buf".into(),
                scope: None,
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(c_patched.syntax_valid);
    assert!(
        c_patched
            .patched_source
            .contains("void *create_buf(size_t n)")
    );
    assert!(
        c_patched
            .patched_source
            .contains("/* Allocates buffer pointer. */")
    );

    // 2. C++ file: namespace, template, class + inline method, out-of-line qualified method
    let cpp_src = r#"namespace win {

template <typename T>
T max_val(T a, T b) {
    return a > b ? a : b;
}

class WindowHook {
public:
    int radius() const {
        return 20;
    }
};

void WindowHook::apply() {
    int r = radius();
    (void)r;
}

}
"#;
    let cpp_outline = index_source(cpp_src, Language::Cpp, "hook.cpp").unwrap();
    assert!(cpp_outline.syntax_errors.is_empty());
    let cpp_names: Vec<&str> = cpp_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(cpp_names.contains(&"win"));
    assert!(cpp_names.contains(&"win::max_val"));
    assert!(cpp_names.contains(&"win::WindowHook"));
    assert!(cpp_names.contains(&"win::WindowHook::radius"));
    assert!(cpp_names.contains(&"win::WindowHook::apply"));

    let cpp_patched = apply_ops_in_memory(
        cpp_src,
        Language::Cpp,
        "hook.cpp",
        &[PatchOp::ReplaceBody {
            symbol: "win::WindowHook::radius".into(),
            content: "return 26;".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(cpp_patched.syntax_valid);
    assert!(cpp_patched.patched_source.contains("return 26;"));

    // Syntax error in C++ rejected before disk write
    let cpp_err = apply_ops_in_memory(
        cpp_src,
        Language::Cpp,
        "hook.cpp",
        &[PatchOp::ReplaceBody {
            symbol: "win::WindowHook::radius".into(),
            content: "return (26 + ;".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        cpp_err,
        SympatchError::SyntaxErrorIntroduced { .. }
    ));
}

#[test]
fn json_and_jsonc_indexing_syntax_guard_and_hook_safety() {
    let dir = TempDir::new().unwrap();
    let pkg = dir.path().join("package.json");
    fs::write(
        &pkg,
        "{\n  \"name\": \"demo\",\n  \"dependencies\": {\n    \"zod\": \"^3.23.0\"\n  }\n}\n",
    )
    .unwrap();

    let outline = outline_file(&pkg).unwrap();
    assert!(outline.syntax_errors.is_empty());
    let names: Vec<&str> = outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(names, vec!["name", "dependencies"]);

    // Trailing comma / missing comma in package.json MUST be denied by PreToolUse syntax guard!
    let bad_edit = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": pkg.to_str().unwrap(),
                "Target": "    \"zod\": \"^3.23.0\"",
                "Replacement": "    \"zod\": \"^3.23.0\","
            }
        }
    });
    let (out, metrics) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&bad_edit.to_string());
    assert_eq!(out.decision, "deny");
    assert!(metrics.syntax_blocked);

    // JSONC file (`tsconfig.json` / `plugin.json`) with comments MUST NOT be falsely denied on write_file!
    let tsconfig = dir.path().join("tsconfig.json");
    let jsonc_write = serde_json::json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": tsconfig.to_str().unwrap(),
                "Content": "{\n  // Strict mode enabled\n  \"compilerOptions\": {\n    \"strict\": true,\n  }\n}\n",
                "Overwrite": true
            }
        }
    });
    let (out_jsonc, metrics_jsonc) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&jsonc_write.to_string());
    assert_eq!(out_jsonc.decision, "allow");
    assert!(!metrics_jsonc.syntax_blocked);
}

#[test]
fn toml_sections_concurrent_auto_merge_and_syntax_guard() {
    let dir = TempDir::new().unwrap();
    let cargo_toml = dir.path().join("Cargo.toml");
    fs::write(
        &cargo_toml,
        r#"[package]
name = "demo"
version = "0.1.0"
description = """
[not.a.section]
still a string
"""

[dependencies]
serde = "1.0"

[profile.release]
opt-level = 3
"#,
    )
    .unwrap();

    let outline = outline_file(&cargo_toml).unwrap();
    assert!(outline.syntax_errors.is_empty());
    let names: Vec<&str> = outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    // Must ignore `[not.a.section]` inside multiline string!
    assert_eq!(names, vec!["package", "dependencies", "profile.release"]);

    let base_fh = outline.file_hash.clone();
    let deps_hash = outline.symbols[1].symbol_hash.clone();
    let prof_hash = outline.symbols[2].symbol_hash.clone();

    // Agent A updates [dependencies]
    patch_file(&FilePatchRequest {
        path: cargo_toml.clone(),
        ops: vec![PatchOp::ReplaceSymbol {
            symbol: "dependencies".into(),
            content: "[dependencies]\nserde = \"1.0\"\ntoml = \"0.8\"".into(),
            preserve_leading: None,
            expected_symbol_hash: Some(deps_hash),
        }],
        base_file_hash: Some(base_fh.clone()),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    // Agent B concurrently updates [profile.release] using stale base_fh -> auto-merges cleanly!
    let res_b = patch_file(&FilePatchRequest {
        path: cargo_toml.clone(),
        ops: vec![PatchOp::ReplaceSymbol {
            symbol: "profile.release".into(),
            content: "[profile.release]\nopt-level = 3\nlto = \"thin\"".into(),
            preserve_leading: None,
            expected_symbol_hash: Some(prof_hash),
        }],
        base_file_hash: Some(base_fh),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();
    assert!(res_b.merged_concurrently);
    assert!(res_b.syntax_valid);

    let after = fs::read_to_string(&cargo_toml).unwrap();
    assert!(after.contains("toml = \"0.8\""));
    assert!(after.contains("lto = \"thin\""));

    // Invalid TOML via PreToolUse edit_file MUST be denied before touching disk!
    let bad_toml = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": cargo_toml.to_str().unwrap(),
                "Target": "opt-level = 3",
                "Replacement": "opt-level = [3, "
            }
        }
    });
    let (out, metrics) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&bad_toml.to_string());
    assert_eq!(out.decision, "deny");
    assert!(metrics.syntax_blocked);
    assert!(out.reason.unwrap().contains("TOML_ERROR"));
}

#[test]
fn hook_skips_oversized_and_minified_files_fast() {
    let dir = TempDir::new().unwrap();

    // 1. Minified single-line JS bundle (> 8 KiB on one line)
    let min_js = dir.path().join("bundle.min.js");
    let long_line = format!("var a = \"{}\";\n", "x".repeat(10_000));
    fs::write(&min_js, &long_line).unwrap();
    let payload_min = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": min_js.to_str().unwrap(),
                "Target": "var a =",
                "Replacement": "var a = ("
            }
        }
    });
    let (out_min, m_min) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&payload_min.to_string());
    assert_eq!(out_min.decision, "allow");
    assert!(m_min.skipped_large);

    // 2. Oversized Rust file (> 512 KiB)
    let huge_rs = dir.path().join("generated.rs");
    let mut huge = String::with_capacity(600_000);
    for i in 0..15_000 {
        huge.push_str(&format!("pub const ITEM_{i}: usize = {i};\n"));
    }
    assert!(huge.len() as u64 > sympatch::hook::MAX_HOOK_FILE_BYTES);
    fs::write(&huge_rs, &huge).unwrap();

    let payload_huge = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": huge_rs.to_str().unwrap(),
                "Target": "pub const ITEM_0: usize = 0;",
                "Replacement": "pub const ITEM_0: usize = 1;"
            }
        }
    });
    let (out_huge, m_huge) =
        sympatch::hook::evaluate_pre_tool_use_json_with_metrics(&payload_huge.to_string());
    assert_eq!(out_huge.decision, "allow");
    assert!(m_huge.skipped_large);
}

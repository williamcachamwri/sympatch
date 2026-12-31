use std::collections::BTreeMap;
use std::fs;

use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::hook::{HookPolicy, HookToolCall, evaluate_tool_call_with_policy};
use sympatch::lang::{Language, index_source};
use sympatch::merge::{FilePatchRequest, outline_file, patch_file};
use sympatch::patch::PatchOp;

fn generate_rust_of_approx_bytes(target_bytes: usize) -> String {
    let mut s = String::with_capacity(target_bytes + 128);
    let mut i = 0usize;
    while s.len() < target_bytes {
        s.push_str(&format!(
            "pub fn gen_fn_{i}(x: i32) -> i32 {{\n    let v = x.wrapping_add({i});\n    v\n}}\n\n"
        ));
        i += 1;
    }
    s
}

#[test]
fn large_files_from_1kib_to_5mib_index_without_panic_and_enforce_budgets() {
    // 1 KiB, 10 KiB, 100 KiB, 512 KiB, 1 MiB, 5 MiB
    for &size in &[
        1024usize,
        10 * 1024,
        100 * 1024,
        512 * 1024,
        1024 * 1024,
        5 * 1024 * 1024,
    ] {
        let src = generate_rust_of_approx_bytes(size);
        assert!(src.len() >= size);
        let outline = index_source(&src, Language::Rust, "scale.rs").unwrap();
        assert!(outline.syntax_errors.is_empty());
        assert!(!outline.symbols.is_empty());
    }

    // Verify configurable hook budget cleanly allows 1 MiB when budget is 2 MiB, and denies in Strict at 512 KiB!
    let dir = TempDir::new().unwrap();
    let one_mib = dir.path().join("one_mib.rs");
    let src_1m = generate_rust_of_approx_bytes(1024 * 1024);
    fs::write(&one_mib, &src_1m).unwrap();

    let tc = HookToolCall {
        name: "edit_file".into(),
        args: serde_json::json!({
            "Path": one_mib.to_str().unwrap(),
            "Target": "pub fn gen_fn_0(x: i32) -> i32 {\n    let v = x.wrapping_add(0);\n    v\n}",
            "Replacement": "pub fn gen_fn_0(x: i32) -> i32 {\n    x\n}"
        }),
    };

    // Strict at 512 KiB denies FILE_TOO_LARGE
    let (out_deny, m_deny, _) = evaluate_tool_call_with_policy(&tc, HookPolicy::Strict, 512 * 1024);
    assert_eq!(out_deny.decision, "deny");
    assert!(m_deny.skipped_large);

    // Strict at 2 MiB validates and allows!
    let (out_ok, m_ok, _) =
        evaluate_tool_call_with_policy(&tc, HookPolicy::Strict, 2 * 1024 * 1024);
    assert_eq!(out_ok.decision, "allow");
    assert!(!m_ok.skipped_large);
}

#[test]
fn filesystem_edge_cases_unicode_filenames_binary_and_mixed_eol() {
    let dir = TempDir::new().unwrap();

    // 1. Unicode filename (Vietnamese + CJK)
    let uni = dir.path().join("tính_thuế_日本語.rs");
    fs::write(&uni, "pub fn calc() -> i32 {\n    1\n}\n").unwrap();
    let res = patch_file(&FilePatchRequest {
        path: uni.clone(),
        ops: vec![PatchOp::ReplaceBody {
            symbol: "calc".into(),
            content: "42".into(),
            expected_symbol_hash: None,
        }],
        base_file_hash: None,
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();
    assert!(res.syntax_valid);
    assert!(fs::read_to_string(&uni).unwrap().contains("42"));

    // 2. Binary / invalid UTF-8 file -> clean IO error without corrupting bytes!
    let bin = dir.path().join("corrupt.rs");
    let raw_bytes = [0xFFu8, 0xFE, 0x00, 0x80, 0xC3, 0x28];
    fs::write(&bin, raw_bytes).unwrap();
    let bin_err = outline_file(&bin).unwrap_err();
    assert!(matches!(bin_err, SympatchError::Io { .. }));
    assert_eq!(fs::read(&bin).unwrap(), raw_bytes);

    // 3. Mixed CRLF/LF file stays valid and non-panicking
    let mixed = dir.path().join("mixed.rs");
    fs::write(
        &mixed,
        "pub fn a() -> i32 {\r\n    1\n}\r\npub fn b() -> i32 {\n    2\r\n}\n",
    )
    .unwrap();
    let m_ol = outline_file(&mixed).unwrap();
    assert!(m_ol.syntax_errors.is_empty());
    assert_eq!(m_ol.symbols.len(), 2);
}

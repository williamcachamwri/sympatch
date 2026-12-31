use std::collections::BTreeMap;
use std::fs;

use proptest::prelude::*;
use tempfile::TempDir;

use sympatch::cache::{clear_cache, index_source_cached};
use sympatch::hash;
use sympatch::history::{
    UndoFileSnapshot, record_transaction_in, redo_transaction_in, undo_transaction_in,
};
use sympatch::lang::{
    IncrementalByteEdit, Language, find_syntax_errors, index_source, parse_source,
    parse_source_incremental,
};
use sympatch::merge::{FilePatchRequest, patch_file};
use sympatch::patch::{PatchOp, PatchOptions, apply_ops_in_memory};
use sympatch::refs::find_references_paginated;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// Property 1: Undo(Apply(x)) == x AND Redo(Undo(Apply(x))) == Apply(x).
    #[test]
    fn prop_undo_and_redo_roundtrip_restores_exact_bytes(
        a in -10_000i32..10_000i32,
        b in -10_000i32..10_000i32,
    ) {
        let dir = TempDir::new().unwrap();
        let hist = dir.path().join("hist");
        let file = dir.path().join("prop.rs");
        let orig = format!("pub fn compute(x: i32) -> i32 {{\n    x.wrapping_add({a})\n}}\n");
        fs::write(&file, &orig).unwrap();

        let patched = apply_ops_in_memory(
            &orig,
            Language::Rust,
            "prop.rs",
            &[PatchOp::ReplaceBody {
                symbol: "compute".into(),
                content: format!("x.wrapping_add({b})"),
                expected_symbol_hash: None,
            }],
            &PatchOptions::default(),
        ).unwrap();
        prop_assert!(patched.syntax_valid);
        fs::write(&file, &patched.patched_source).unwrap();

        let id = record_transaction_in(&hist, vec![UndoFileSnapshot {
            path: file.clone(),
            before_hash: hash::file_hash(&orig),
            after_hash: hash::file_hash(&patched.patched_source),
            before_content: orig.clone(),
            after_content: Some(patched.patched_source.clone()),
            existed_before: true,
        }]).unwrap();

        let _ = undo_transaction_in(&hist, Some(&id), false, false).unwrap();
        prop_assert_eq!(fs::read_to_string(&file).unwrap(), orig);

        let _ = redo_transaction_in(&hist, Some(&id), false, false).unwrap();
        prop_assert_eq!(fs::read_to_string(&file).unwrap(), patched.patched_source);
    }

    /// Property 2: DryRun(x) NEVER mutates disk bytes or file_hash.
    #[test]
    fn prop_dry_run_never_modifies_disk(val in 0i32..50_000i32) {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("dry.rs");
        let orig = "pub fn value() -> i32 {\n    1\n}\n";
        fs::write(&file, orig).unwrap();

        let res = patch_file(&FilePatchRequest {
            path: file.clone(),
            ops: vec![PatchOp::ReplaceBody {
                symbol: "value".into(),
                content: format!("{val}"),
                expected_symbol_hash: None,
            }],
            base_file_hash: None,
            base_symbol_hashes: BTreeMap::new(),
            dry_run: true,
            allow_syntax_errors: false,
            verify_compiler: false,
            idempotency_key: None,
        }).unwrap();
        prop_assert!(res.dry_run);
        prop_assert_eq!(fs::read_to_string(&file).unwrap(), orig);
    }

    /// Property 3 (Differential): Incremental Tree-sitter parse MUST match full parse S-expression and errors.
    #[test]
    fn prop_incremental_parse_matches_full_parse(
        v1 in 0i32..1000i32,
        v2 in 0i32..1000i32,
        extra_lines in 0usize..5usize,
    ) {
        let prefix = "pub fn alpha(x: i32) -> i32 {\n    let a = ";
        let suffix = ";\n    a + x\n}\n\npub fn beta() -> i32 {\n    99\n}\n";
        let old_mid = format!("{v1}");
        let mut new_mid = format!("{v2}");
        for k in 0..extra_lines {
            new_mid.push_str(&format!(" + {k}\n    "));
        }

        let old_src = format!("{prefix}{old_mid}{suffix}");
        let new_src = format!("{prefix}{new_mid}{suffix}");

        let start = prefix.len();
        let old_end = start + old_mid.len();
        let new_end = start + new_mid.len();

        let old_tree = parse_source(&old_src, Language::Rust, "inc.rs").unwrap();
        let inc_tree = parse_source_incremental(
            &old_src,
            &old_tree,
            &new_src,
            IncrementalByteEdit {
                start_byte: start,
                old_end_byte: old_end,
                new_end_byte: new_end,
            },
            Language::Rust,
            "inc.rs",
        ).unwrap();
        let full_tree = parse_source(&new_src, Language::Rust, "inc.rs").unwrap();

        prop_assert_eq!(inc_tree.root_node().to_sexp(), full_tree.root_node().to_sexp());
        prop_assert_eq!(
            find_syntax_errors(&inc_tree, &new_src),
            find_syntax_errors(&full_tree, &new_src)
        );
    }

    /// Property 4 (Differential): Cached outline MUST equal uncached fresh `index_source`.
    #[test]
    fn prop_cached_outline_equals_fresh_outline(v in 0u32..1000u32) {
        let src = format!("pub fn f(n: u32) -> u32 {{\n    n + {v}\n}}\n");
        let cached = index_source_cached(&src, Language::Rust, "diff_cache.rs").unwrap();
        let fresh = index_source(&src, Language::Rust, "diff_cache.rs").unwrap();
        prop_assert_eq!(cached.file_hash.as_str(), fresh.file_hash.as_str());
        prop_assert_eq!(&cached.symbols, &fresh.symbols);
        prop_assert_eq!(&cached.syntax_errors, &fresh.syntax_errors);
    }

    /// Property 5 (Metamorphic): Adding unrelated comments & blank lines shifts line numbers
    /// without altering `qualified_name`, `signature`, or `symbol_hash`.
    #[test]
    fn prop_metamorphic_leading_comments_preserve_symbol_identity(
        blank_count in 1usize..8usize,
        comment_count in 1usize..5usize,
    ) {
        let base = "pub fn stable(x: i32) -> i32 {\n    x * 4\n}\n";
        let mut shifted = String::new();
        for c in 0..comment_count {
            shifted.push_str(&format!("// unrelated banner line {c}\n"));
        }
        for _ in 0..blank_count {
            shifted.push('\n');
        }
        shifted.push_str(base);

        let o1 = index_source(base, Language::Rust, "meta.rs").unwrap();
        let o2 = index_source(&shifted, Language::Rust, "meta.rs").unwrap();
        prop_assert_eq!(o1.symbols.len(), o2.symbols.len());
        prop_assert_eq!(&o1.symbols[0].qualified_name, &o2.symbols[0].qualified_name);
        prop_assert_eq!(&o1.symbols[0].signature, &o2.symbols[0].signature);
        prop_assert_eq!(&o1.symbols[0].symbol_hash, &o2.symbols[0].symbol_hash);
        prop_assert!(o2.symbols[0].start_line > o1.symbols[0].start_line);
    }

    /// Property 6 (Pagination): Concatenating paginated `refs` equals full result for any page size.
    #[test]
    fn prop_pagination_union_equals_full_refs(page_size in 1usize..=8usize) {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for i in 0..7 {
            fs::write(
                src.join(format!("f{i}.rs")),
                format!("pub fn caller_{i}() {{ ping_fn(); }}\n"),
            ).unwrap();
        }
        let full = find_references_paginated(dir.path(), "ping_fn", Some(100), 0, true).unwrap();
        let mut offset = 0usize;
        let mut acc = Vec::new();
        loop {
            let page = find_references_paginated(dir.path(), "ping_fn", Some(page_size), offset, true).unwrap();
            prop_assert_eq!(page.total_hits, full.total_hits);
            acc.extend(page.hits);
            if !page.truncated {
                break;
            }
            offset += page_size;
        }
        prop_assert_eq!(acc.len(), full.hits.len());
        for (a, b) in acc.iter().zip(full.hits.iter()) {
            prop_assert_eq!((&a.path, a.line, a.column), (&b.path, b.line, b.column));
        }
    }
}

#[test]
fn cache_eviction_does_not_alter_query_results() {
    clear_cache();
    let sample = "pub fn keep() -> i32 {\n    7\n}\n";
    let before = index_source_cached(sample, Language::Rust, "evict_target.rs").unwrap();
    // Flood beyond MAX_CACHE_ENTRIES (128) to force LRU eviction!
    for i in 0..160 {
        let s = format!("pub fn f_{i}() -> i32 {{ {i} }}\n");
        let _ = index_source_cached(&s, Language::Rust, &format!("flood_{i}.rs")).unwrap();
    }
    let after = index_source_cached(sample, Language::Rust, "evict_target.rs").unwrap();
    assert_eq!(before.file_hash, after.file_hash);
    assert_eq!(before.symbols, after.symbols);
}

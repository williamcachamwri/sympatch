use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::merge::{BatchPatchRequest, FilePatchRequest, outline_file, patch_batch, patch_file};
use sympatch::patch::PatchOp;

#[test]
fn stress_32_concurrent_disjoint_writers_preserve_all_updates() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("stress32.rs");
    let mut src = String::new();
    for i in 0..32 {
        src.push_str(&format!(
            "pub fn worker_{i}(x: i32) -> i32 {{\n    x + {i}\n}}\n\n"
        ));
    }
    fs::write(&file, &src).unwrap();

    let initial = outline_file(&file).unwrap();
    let base_fh = initial.file_hash.clone();
    let syms: Vec<(String, String)> = initial
        .symbols
        .iter()
        .map(|s| (s.qualified_name.clone(), s.symbol_hash.clone()))
        .collect();

    let barrier = Arc::new(Barrier::new(32));
    let mut handles = Vec::with_capacity(32);
    for (idx, (name, sh)) in syms.into_iter().enumerate() {
        let p = file.clone();
        let b = barrier.clone();
        let fh = base_fh.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            patch_file(&FilePatchRequest {
                path: p,
                ops: vec![PatchOp::ReplaceBody {
                    symbol: name,
                    content: format!("x * 100 + {}", idx + 1000),
                    expected_symbol_hash: Some(sh),
                }],
                base_file_hash: Some(fh),
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            })
        }));
    }

    let mut merged = 0usize;
    for h in handles {
        let res = h.join().unwrap().unwrap();
        assert!(res.syntax_valid);
        if res.merged_concurrently {
            merged += 1;
        }
    }
    assert_eq!(merged, 31);

    let final_src = fs::read_to_string(&file).unwrap();
    let final_ol = outline_file(&file).unwrap();
    assert!(final_ol.syntax_errors.is_empty());
    assert_eq!(final_ol.symbols.len(), 32);
    for i in 0..32 {
        assert!(final_src.contains(&format!("x * 100 + {}", i + 1000)));
    }
}

#[test]
fn mixed_readers_disjoint_writers_and_same_symbol_racer_invariants() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("mixed24.rs");
    let mut src = String::from("pub fn hot_target(x: i32) -> i32 {\n    x\n}\n\n");
    for i in 0..8 {
        src.push_str(&format!(
            "pub fn independent_{i}(x: i32) -> i32 {{\n    x + {i}\n}}\n\n"
        ));
    }
    fs::write(&file, &src).unwrap();

    let initial = outline_file(&file).unwrap();
    let base_fh = initial.file_hash.clone();
    let hot_hash = initial.symbols[0].symbol_hash.clone();
    let indep: Vec<(String, String)> = initial.symbols[1..]
        .iter()
        .map(|s| (s.qualified_name.clone(), s.symbol_hash.clone()))
        .collect();

    // 24 concurrent threads: 8 readers + 8 disjoint writers + 8 writers racing on `hot_target`.
    let barrier = Arc::new(Barrier::new(24));
    let mut reader_handles = Vec::new();
    let mut indep_handles = Vec::new();
    let mut racer_handles = Vec::new();

    for _ in 0..8 {
        let p = file.clone();
        let b = barrier.clone();
        reader_handles.push(thread::spawn(move || {
            b.wait();
            for _ in 0..5 {
                let ol = outline_file(&p).unwrap();
                assert!(ol.syntax_errors.is_empty());
                assert_eq!(ol.symbols.len(), 9);
            }
        }));
    }

    for (i, (name, sh)) in indep.into_iter().enumerate() {
        let p = file.clone();
        let b = barrier.clone();
        let fh = base_fh.clone();
        indep_handles.push(thread::spawn(move || {
            b.wait();
            patch_file(&FilePatchRequest {
                path: p,
                ops: vec![PatchOp::ReplaceBody {
                    symbol: name,
                    content: format!("x + {}", 500 + i),
                    expected_symbol_hash: Some(sh),
                }],
                base_file_hash: Some(fh),
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            })
        }));
    }

    for i in 0..8 {
        let p = file.clone();
        let b = barrier.clone();
        let fh = base_fh.clone();
        let hh = hot_hash.clone();
        racer_handles.push(thread::spawn(move || {
            b.wait();
            patch_file(&FilePatchRequest {
                path: p,
                ops: vec![PatchOp::ReplaceBody {
                    symbol: "hot_target".into(),
                    content: format!("x * {}", i + 2),
                    expected_symbol_hash: Some(hh),
                }],
                base_file_hash: Some(fh),
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            })
        }));
    }

    for h in reader_handles {
        h.join().unwrap();
    }
    for h in indep_handles {
        assert!(h.join().unwrap().unwrap().syntax_valid);
    }

    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for h in racer_handles {
        match h.join().unwrap() {
            Ok(_) => winners += 1,
            Err(SympatchError::SymbolConflict(_)) => conflicts += 1,
            Err(other) => panic!("unexpected racer error: {other:?}"),
        }
    }
    assert_eq!(winners, 1, "exactly one racer must win hot_target");
    assert_eq!(
        conflicts, 7,
        "all 7 losers must get deterministic SymbolConflict"
    );
}

#[test]
fn stress_32_thread_opposite_order_multi_file_batches_never_deadlock() {
    let dir = TempDir::new().unwrap();
    let files: Vec<_> = (0..3)
        .map(|k| {
            let p = dir.path().join(format!("b{k}.rs"));
            let mut s = String::new();
            for i in 0..32 {
                s.push_str(&format!("pub fn f_{i}() -> i32 {{ {i} }}\n"));
            }
            fs::write(&p, s).unwrap();
            p
        })
        .collect();

    let outlines: Vec<_> = files.iter().map(|p| outline_file(p).unwrap()).collect();
    let barrier = Arc::new(Barrier::new(32));
    let mut handles = Vec::new();

    for t in 0..32 {
        let fs_clone = files.clone();
        let b = barrier.clone();
        let fh: Vec<String> = outlines.iter().map(|o| o.file_hash.clone()).collect();
        let sh: Vec<String> = outlines
            .iter()
            .map(|o| o.symbols[t].symbol_hash.clone())
            .collect();
        handles.push(thread::spawn(move || {
            let order: [usize; 3] = if t % 2 == 0 { [0, 1, 2] } else { [2, 1, 0] };
            let req_files = order
                .into_iter()
                .map(|idx| FilePatchRequest {
                    path: fs_clone[idx].clone(),
                    ops: vec![PatchOp::ReplaceBody {
                        symbol: format!("f_{t}"),
                        content: format!("{}", t + 900),
                        expected_symbol_hash: Some(sh[idx].clone()),
                    }],
                    base_file_hash: Some(fh[idx].clone()),
                    base_symbol_hashes: BTreeMap::new(),
                    dry_run: false,
                    allow_syntax_errors: false,
                    verify_compiler: false,
                    idempotency_key: None,
                })
                .collect();
            b.wait();
            patch_batch(&BatchPatchRequest {
                files: req_files,
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            })
        }));
    }

    for h in handles {
        let res = h.join().unwrap().unwrap();
        assert_eq!(res.files_modified, 3);
    }
}

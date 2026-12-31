use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::hash;
use sympatch::history::{
    MAX_HISTORY_ENTRIES, UndoFileSnapshot, list_entries_in, record_transaction_in,
    undo_transaction_in,
};
use sympatch::hook::evaluate_pre_tool_use_json_with_metrics;
use sympatch::indent::UTF8_BOM;
use sympatch::lang::{Language, check_syntax_errors, index_source};
use sympatch::merge::{FilePatchRequest, outline_file, patch_file};
use sympatch::patch::{PatchOp, PatchOptions, apply_ops_in_memory};
use sympatch::refs::find_references;

#[test]
fn utf8_bom_preserved_across_toml_yaml_markdown_csharp_and_hook() {
    let dir = TempDir::new().unwrap();

    // 1. TOML with UTF-8 BOM
    let cargo = dir.path().join("Cargo.toml");
    let toml_src = format!(
        "{UTF8_BOM}[package]\nname = \"bom\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n"
    );
    fs::write(&cargo, &toml_src).unwrap();
    let toml_outline = outline_file(&cargo).unwrap();
    assert!(toml_outline.syntax_errors.is_empty());
    assert_eq!(toml_outline.symbols[0].qualified_name, "package");

    let patched_toml = apply_ops_in_memory(
        &toml_src,
        Language::Toml,
        "Cargo.toml",
        &[PatchOp::ReplaceSymbol {
            symbol: "package".into(),
            content: "[package]\nname = \"bom\"\nversion = \"0.2.0\"".into(),
            preserve_leading: None,
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(patched_toml.syntax_valid);
    assert!(
        patched_toml.patched_source.starts_with(UTF8_BOM),
        "TOML BOM must be preserved"
    );
    assert!(patched_toml.patched_source.contains("version = \"0.2.0\""));

    // 2. YAML with UTF-8 BOM
    let yml = format!("{UTF8_BOM}services:\n  web:\n    port: 80\n");
    let yml_outline = index_source(&yml, Language::Yaml, "app.yml").unwrap();
    assert!(yml_outline.syntax_errors.is_empty());
    assert_eq!(yml_outline.symbols[0].qualified_name, "services");

    // 3. Markdown with UTF-8 BOM
    let md = format!("{UTF8_BOM}# Title\n\nBody text.\n");
    let md_outline = index_source(&md, Language::Markdown, "README.md").unwrap();
    assert_eq!(md_outline.symbols[0].qualified_name, "Title");

    // 4. C# with UTF-8 BOM + hook write_file BOM preservation + edit_file line 0 healing
    let cs_path = dir.path().join("Program.cs");
    fs::write(
        &cs_path,
        format!("{UTF8_BOM}namespace App;\r\n\r\npublic class Runner {{\r\n    public int Go() {{\r\n        return 1;\r\n    }}\r\n}}\r\n"),
    )
    .unwrap();
    let cs_outline = outline_file(&cs_path).unwrap();
    assert!(cs_outline.syntax_errors.is_empty());

    // Overwriting BOM file with non-BOM LF content preserves BOTH BOM and CRLF via hook overwrite!
    let write_req = serde_json::json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": cs_path.to_str().unwrap(),
                "Content": "namespace App;\n\npublic class Runner {\n    public int Go() {\n        return 2;\n    }\n}\n",
                "Overwrite": true
            }
        }
    });
    let (out_w, _) = evaluate_pre_tool_use_json_with_metrics(&write_req.to_string());
    assert_eq!(out_w.decision, "allow");
    let ov_w = out_w
        .overwrite
        .expect("expected BOM + CRLF preservation overwrite");
    let new_content = ov_w["Content"].as_str().unwrap();
    assert!(new_content.starts_with(UTF8_BOM));
    assert!(new_content.contains("\r\n"));

    // Hook edit_file with indent drift on line 0 of BOM file matches cleanly without eating BOM
    let edit_req = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": cs_path.to_str().unwrap(),
                "Target": "  namespace App;",
                "Replacement": "namespace App.V2;"
            }
        }
    });
    let (out_e, m_e) = evaluate_pre_tool_use_json_with_metrics(&edit_req.to_string());
    assert_eq!(out_e.decision, "allow");
    assert_eq!(m_e.healed_indent, 1);
    let ov_e = out_e.overwrite.unwrap();
    assert_eq!(ov_e["Target"].as_str().unwrap(), "namespace App;");
}

#[test]
fn multi_edit_hook_caches_once_preserves_keys_and_refuses_partial_overwrite() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("multi.rs");
    fs::write(
        &file,
        "pub fn one(a: i32) -> i32 {\n    let x =\n        a + 1;\n    x\n}\n\npub fn two(b: i32) -> i32 {\n    b + 2\n}\n",
    )
    .unwrap();

    // 1. Multi-edit where edit 1 heals via token-stream and edit 2 heals via indent drift (mixed keys!)
    let ok_multi = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Edits": [
                    {
                        "Target": "let x = a + 1;",
                        "Replacement": "let x = a + 10;"
                    },
                    {
                        "target": "b + 2",
                        "replacement": "b + 20"
                    }
                ]
            }
        }
    });
    let (out_ok, m_ok) = evaluate_pre_tool_use_json_with_metrics(&ok_multi.to_string());
    assert_eq!(out_ok.decision, "allow");
    assert_eq!(m_ok.healed_tokens, 1);
    let ov = out_ok.overwrite.unwrap();
    let arr = ov["Edits"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // Preserves each item's own key casing!
    assert!(arr[0].get("Target").is_some());
    assert!(arr[1].get("target").is_some());

    // 2. Partial match (edit 1 heals, edit 2 missing) MUST NOT emit partial overwrite!
    let partial = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Edits": [
                    {
                        "Target": "let x = a + 1;",
                        "Replacement": "let x = a + 99;"
                    },
                    {
                        "Target": "nonexistent_line_xyz",
                        "Replacement": "anything"
                    }
                ]
            }
        }
    });
    let (out_p, m_p) = evaluate_pre_tool_use_json_with_metrics(&partial.to_string());
    assert_eq!(out_p.decision, "allow");
    assert!(out_p.overwrite.is_none());
    assert_eq!(m_p.healed_tokens, 0);

    // 3. Multi-edit introducing a syntax error in edit 2 -> denied!
    let bad_multi = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Edits": [
                    {
                        "Target": "let x = a + 1;",
                        "Replacement": "let x = a + 10;"
                    },
                    {
                        "Target": "    b + 2",
                        "Replacement": "    let broken = (;"
                    }
                ]
            }
        }
    });
    let (out_bad, m_bad) = evaluate_pre_tool_use_json_with_metrics(&bad_multi.to_string());
    assert_eq!(out_bad.decision, "deny");
    assert!(m_bad.syntax_blocked);
}

#[test]
fn empty_and_comment_only_files_never_panic_across_all_20_languages() {
    let samples = [
        ("a.rs", Language::Rust, "// just a comment\n"),
        ("a.ts", Language::TypeScript, "// comment\n"),
        ("a.tsx", Language::Tsx, "/* comment */\n"),
        ("a.js", Language::JavaScript, "// js\n"),
        ("a.jsx", Language::Jsx, "// jsx\n"),
        ("a.py", Language::Python, "# py\n"),
        ("a.go", Language::Go, "package main\n"),
        ("a.c", Language::C, "/* c */\n"),
        ("a.cpp", Language::Cpp, "// cpp\n"),
        ("a.java", Language::Java, "// java\n"),
        ("a.cs", Language::CSharp, "// cs\n"),
        ("a.sh", Language::Bash, "#!/bin/bash\n"),
        ("a.rb", Language::Ruby, "# rb\n"),
        ("a.php", Language::Php, "<?php\n// php\n"),
        ("a.html", Language::Html, "<!-- html -->\n"),
        ("a.css", Language::Css, "/* css */\n"),
        ("a.json", Language::Json, "{}\n"),
        ("a.toml", Language::Toml, "# toml\n"),
        ("a.yaml", Language::Yaml, "# yaml\n"),
        ("a.md", Language::Markdown, "Plain text without headings.\n"),
    ];

    for (name, lang, comment_src) in samples {
        // Empty 0-byte file
        let _ = index_source("", lang, name).unwrap();
        let _ = check_syntax_errors("", lang, name).unwrap();
        // Comment-only file
        let outline = index_source(comment_src, lang, name).unwrap();
        assert!(
            outline.syntax_errors.is_empty(),
            "unexpected errors on minimal {name}: {:?}",
            outline.syntax_errors
        );
    }
}

#[test]
fn ensure_import_works_across_languages_and_is_idempotent() {
    // 1. Rust: respects #![allow(...)] header, inserts once, idempotent second time
    let rs = "#![allow(dead_code)]\n\nuse std::fmt;\n\npub fn hi() {}\n";
    let r1 = apply_ops_in_memory(
        rs,
        Language::Rust,
        "lib.rs",
        &[PatchOp::EnsureImport {
            import: "use std::sync::Arc;".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(r1.changed);
    assert!(r1.syntax_valid);
    assert!(
        r1.patched_source
            .contains("use std::fmt;\nuse std::sync::Arc;\n")
    );
    let r2 = apply_ops_in_memory(
        &r1.patched_source,
        Language::Rust,
        "lib.rs",
        &[PatchOp::EnsureImport {
            import: "use  std::sync::Arc;".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(!r2.changed);

    // 2. TypeScript: after 'use client'; and multi-line import
    let ts = "'use client';\n\nimport {\n  useState,\n} from 'react';\n\nexport function App() { return null; }\n";
    let t1 = apply_ops_in_memory(
        ts,
        Language::Tsx,
        "App.tsx",
        &[PatchOp::EnsureImport {
            import: "import { useEffect } from 'react';".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(t1.changed && t1.syntax_valid);
    assert!(
        t1.patched_source
            .contains("} from 'react';\nimport { useEffect } from 'react';\n")
    );

    // 3. Go: inserts inside grouped `import ( ... )`, idempotent with/without `import ` prefix
    let go = "package main\n\nimport (\n\t\"os\"\n)\n\nfunc main() {}\n";
    let g1 = apply_ops_in_memory(
        go,
        Language::Go,
        "main.go",
        &[PatchOp::EnsureImport {
            import: "import \"fmt\"".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(g1.changed && g1.syntax_valid);
    assert!(g1.patched_source.contains("\t\"os\"\n\t\"fmt\"\n)"));
    let g2 = apply_ops_in_memory(
        &g1.patched_source,
        Language::Go,
        "main.go",
        &[PatchOp::EnsureImport {
            import: "\"fmt\"".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(!g2.changed);

    // 4. Python: after shebang, idempotent
    let py = "#!/usr/bin/env python3\n\ndef main():\n    return 1\n";
    let p1 = apply_ops_in_memory(
        py,
        Language::Python,
        "run.py",
        &[PatchOp::EnsureImport {
            import: "import json".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(p1.changed && p1.syntax_valid);
    assert!(
        p1.patched_source
            .starts_with("#!/usr/bin/env python3\n\nimport json\n")
    );

    // 5. C++: after #pragma once & #include
    let cpp = "#pragma once\n#include <vector>\n\nint f() { return 0; }\n";
    let c1 = apply_ops_in_memory(
        cpp,
        Language::Cpp,
        "a.hpp",
        &[PatchOp::EnsureImport {
            import: "#include <string>".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(c1.changed && c1.syntax_valid);
    assert!(
        c1.patched_source
            .contains("#include <vector>\n#include <string>\n")
    );

    // 6. C#: ignores `using (` inside method body, inserts top-level using
    let cs = "namespace App;\n\nusing System;\n\npublic class C {\n    public void M() {\n        using (var x = Get()) {}\n    }\n}\n";
    let cs1 = apply_ops_in_memory(
        cs,
        Language::CSharp,
        "C.cs",
        &[PatchOp::EnsureImport {
            import: "using System.Linq;".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(cs1.changed && cs1.syntax_valid);
    assert!(
        cs1.patched_source
            .contains("using System;\nusing System.Linq;\n")
    );

    // 7. PHP: after <?php and namespace
    let php = "<?php\nnamespace App;\n\nfunction hi(): void {}\n";
    let php1 = apply_ops_in_memory(
        php,
        Language::Php,
        "app.php",
        &[PatchOp::EnsureImport {
            import: "use DateTimeImmutable;".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(php1.changed && php1.syntax_valid);
    assert!(
        php1.patched_source
            .contains("namespace App;\n\nuse DateTimeImmutable;\n")
    );

    // 8. UTF-8 BOM preserved when inserting import AND renaming identifier at top of file
    let bom_rs = format!("{UTF8_BOM}pub fn calc(n: i32) -> i32 {{\n    n + 1\n}}\n");
    let bom_r = apply_ops_in_memory(
        &bom_rs,
        Language::Rust,
        "bom.rs",
        &[
            PatchOp::EnsureImport {
                import: "use std::io;".into(),
            },
            PatchOp::RenameSymbol {
                symbol: "calc".into(),
                new_name: "compute".into(),
                scope: None,
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(bom_r.changed && bom_r.syntax_valid);
    assert!(bom_r.patched_source.starts_with(UTF8_BOM));
    assert!(
        bom_r
            .patched_source
            .contains("use std::io;\n\npub fn compute(")
    );

    // 8b. Go with NO imports yet and with single-line import
    let go_empty = "package util\n\nfunc Double(x int) int {\n\treturn x * 2\n}\n";
    let ge1 = apply_ops_in_memory(
        go_empty,
        Language::Go,
        "util.go",
        &[PatchOp::EnsureImport {
            import: "\"strings\"".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(ge1.changed && ge1.syntax_valid);
    assert!(
        ge1.patched_source
            .contains("package util\n\nimport \"strings\"\n\nfunc Double")
    );
    let ge2 = apply_ops_in_memory(
        &ge1.patched_source,
        Language::Go,
        "util.go",
        &[PatchOp::EnsureImport {
            import: "import \"fmt\"".into(),
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(ge2.changed && ge2.syntax_valid);
    assert!(
        ge2.patched_source
            .contains("import \"strings\"\nimport \"fmt\"\n")
    );

    // 9. Unsupported markup/data formats return InvalidOperation cleanly
    for (lang, name, src) in [
        (Language::Json, "a.json", "{}\n"),
        (Language::Yaml, "a.yaml", "k: v\n"),
        (Language::Markdown, "a.md", "# Hi\n"),
    ] {
        let err = apply_ops_in_memory(
            src,
            lang,
            name,
            &[PatchOp::EnsureImport {
                import: "import x".into(),
            }],
            &PatchOptions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, SympatchError::InvalidOperation { .. }),
            "expected InvalidOperation for {name}, got {err:?}"
        );
    }
}

#[test]
fn concurrent_agents_ensure_import_and_edit_disjoint_symbols_auto_merge() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("swarm_imports.rs");
    let mut src = String::from("use std::fmt;\n\n");
    for i in 0..6 {
        src.push_str(&format!("pub fn fn_{i}() -> usize {{\n    {i}\n}}\n\n"));
    }
    fs::write(&file, &src).unwrap();

    let initial = outline_file(&file).unwrap();
    let base_fh = initial.file_hash.clone();
    let mods = [
        "use std::collections::HashMap;",
        "use std::collections::BTreeSet;",
        "use std::path::PathBuf;",
        "use std::sync::Arc;",
        "use std::time::Duration;",
        "use std::io::Write;",
    ];

    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for (i, imp) in mods.into_iter().enumerate() {
        let p = file.clone();
        let b = barrier.clone();
        let fh = base_fh.clone();
        let sym_name = initial.symbols[i].qualified_name.clone();
        let sym_hash = initial.symbols[i].symbol_hash.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            patch_file(&FilePatchRequest {
                path: p,
                ops: vec![
                    PatchOp::EnsureImport { import: imp.into() },
                    PatchOp::ReplaceBody {
                        symbol: sym_name,
                        content: format!("{}", i + 100),
                        expected_symbol_hash: Some(sym_hash),
                    },
                ],
                base_file_hash: Some(fh),
                base_symbol_hashes: BTreeMap::new(),
                dry_run: false,
                allow_syntax_errors: false,
                verify_compiler: false,
                idempotency_key: None,
            })
        }));
    }

    for h in handles {
        let res = h.join().unwrap().unwrap();
        assert!(res.syntax_valid);
    }

    let final_src = fs::read_to_string(&file).unwrap();
    for imp in [
        "use std::collections::HashMap;",
        "use std::collections::BTreeSet;",
        "use std::path::PathBuf;",
        "use std::sync::Arc;",
        "use std::time::Duration;",
        "use std::io::Write;",
    ] {
        assert!(final_src.contains(imp), "missing concurrent import {imp}");
    }
    for i in 0..6 {
        assert!(final_src.contains(&format!("    {}\n", i + 100)));
    }
}

#[test]
fn undo_ring_pruning_dry_run_and_multi_file_atomic_restore() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let f1 = dir.path().join("one.rs");
    let f2 = dir.path().join("two.rs");

    let o1 = "pub fn one() -> i32 {\n    1\n}\n";
    let o2 = "pub fn two() -> i32 {\n    2\n}\n";
    let n1 = "pub fn one() -> i32 {\n    11\n}\n";
    let n2 = "pub fn two() -> i32 {\n    22\n}\n";
    fs::write(&f1, n1).unwrap();
    fs::write(&f2, n2).unwrap();

    // Record 25 entries to verify ring-buffer prunes to MAX_HISTORY_ENTRIES (20).
    let mut last_id = String::new();
    for _ in 0..25 {
        last_id = record_transaction_in(
            &hist,
            vec![
                UndoFileSnapshot {
                    path: f1.clone(),
                    before_hash: hash::file_hash(o1),
                    after_hash: hash::file_hash(n1),
                    before_content: o1.into(),
                    after_content: Some(n1.into()),
                    existed_before: true,
                },
                UndoFileSnapshot {
                    path: f2.clone(),
                    before_hash: hash::file_hash(o2),
                    after_hash: hash::file_hash(n2),
                    before_content: o2.into(),
                    after_content: Some(n2.into()),
                    existed_before: true,
                },
            ],
        )
        .unwrap();
    }
    assert_eq!(list_entries_in(&hist).unwrap().len(), MAX_HISTORY_ENTRIES);

    // Dry-run leaves disk untouched and does not delete entry
    let dry = undo_transaction_in(&hist, Some(&last_id), false, true).unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.files_restored, 0);
    assert_eq!(dry.results.len(), 2);
    assert_eq!(fs::read_to_string(&f1).unwrap(), n1);
    assert_eq!(list_entries_in(&hist).unwrap().len(), MAX_HISTORY_ENTRIES);

    // If ONE file drifted externally, CAS rejects the entire multi-file undo without modifying f1
    let drifted = "pub fn two() -> i32 {\n    999\n}\n";
    fs::write(&f2, drifted).unwrap();
    let stale_err = undo_transaction_in(&hist, Some(&last_id), false, false).unwrap_err();
    assert!(matches!(stale_err, SympatchError::StaleFile { .. }));
    assert_eq!(fs::read_to_string(&f1).unwrap(), n1);
    assert_eq!(fs::read_to_string(&f2).unwrap(), drifted);

    // Restore f2 to expected post-patch hash and verify real undo restores BOTH files atomically
    fs::write(&f2, n2).unwrap();
    let real = undo_transaction_in(&hist, Some(&last_id), false, false).unwrap();
    assert_eq!(real.files_restored, 2);
    assert_eq!(fs::read_to_string(&f1).unwrap(), o1);
    assert_eq!(fs::read_to_string(&f2).unwrap(), o2);
    assert_eq!(
        list_entries_in(&hist).unwrap().len(),
        MAX_HISTORY_ENTRIES - 1
    );
}

#[test]
fn cross_file_ast_refs_multi_language_and_truncation() {
    let dir = TempDir::new().unwrap();
    let app = dir.path().join("app");
    let nm = dir.path().join("node_modules");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&nm).unwrap();

    fs::write(
        app.join("service.ts"),
        "// issueToken comment\nexport class Auth {\n  issueToken(id: string): string {\n    const label = \"issueToken\";\n    return label + id;\n  }\n  login(id: string): string {\n    return this.issueToken(id);\n  }\n}\n",
    )
    .unwrap();
    fs::write(
        app.join("handler.py"),
        "# issueToken in python comment\ndef handle(auth, uid):\n    return auth.issueToken(uid)\n",
    )
    .unwrap();
    // Ignored directory must be skipped
    fs::write(nm.join("lib.js"), "function issueToken() {}\n").unwrap();

    let report = find_references(dir.path(), "issueToken", None).unwrap();
    assert_eq!(report.files_scanned, 2);
    assert_eq!(report.total_hits, 3);
    assert!(!report.truncated);
    assert_eq!(report.hits[0].enclosing_symbol.as_deref(), Some("handle"));
    assert_eq!(
        report.hits[1].enclosing_symbol.as_deref(),
        Some("Auth.issueToken")
    );
    assert_eq!(
        report.hits[2].enclosing_symbol.as_deref(),
        Some("Auth.login")
    );

    // Truncation limit honored cleanly while total_hits stays accurate!
    let limited = find_references(dir.path(), "issueToken", Some(2)).unwrap();
    assert_eq!(limited.total_hits, 3);
    assert_eq!(limited.returned_hits, 2);
    assert_eq!(limited.hits.len(), 2);
    assert!(limited.truncated);

    // Single-file path + UTF-8 BOM file resolves enclosing symbol accurately
    let bom_file = app.join("bom_ref.rs");
    fs::write(
        &bom_file,
        format!("{UTF8_BOM}pub fn caller() -> i32 {{\n    issueToken()\n}}\n"),
    )
    .unwrap();
    let single = find_references(&bom_file, "issueToken", None).unwrap();
    assert_eq!(single.files_scanned, 1);
    assert_eq!(single.total_hits, 1);
    assert_eq!(single.hits[0].enclosing_symbol.as_deref(), Some("caller"));
    assert!(single.hits[0].enclosing_symbol_hash.is_some());
}

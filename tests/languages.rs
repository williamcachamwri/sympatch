use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::hook::evaluate_pre_tool_use_json_with_metrics;
use sympatch::lang::{BodyStyle, Language, index_source, resolve_symbol};
use sympatch::merge::{FilePatchRequest, outline_file, patch_file};
use sympatch::patch::{InsertPosition, PatchOp, PatchOptions, apply_ops_in_memory};

#[test]
fn yaml_indexing_block_scalars_multidoc_concurrent_merge_and_syntax_guard() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("docker-compose.yml");
    fs::write(
        &path,
        r#"# Core services
services:
  web:
    image: nginx:latest
    environment:
      URL: https://example.com:8443/api
      SCRIPT: |
        not_a_top_key: 123
        echo "hello"

# Persistent volumes
volumes:
  db_data: {}
"#,
    )
    .unwrap();

    let outline = outline_file(&path).unwrap();
    assert!(
        outline.syntax_errors.is_empty(),
        "unexpected YAML errors: {:?}",
        outline.syntax_errors
    );
    let names: Vec<&str> = outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    // Must ignore indented keys inside block scalar `SCRIPT: |` and URL colons!
    assert_eq!(names, vec!["services", "volumes"]);

    // Concurrent CAS auto-merge on disjoint top-level YAML sections
    let base_fh = outline.file_hash.clone();
    let services_hash = outline.symbols[0].symbol_hash.clone();
    let volumes_hash = outline.symbols[1].symbol_hash.clone();

    patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceSymbol {
            symbol: "services".into(),
            content: "services:\n  web:\n    image: nginx:1.27".into(),
            preserve_leading: None,
            expected_symbol_hash: Some(services_hash),
        }],
        base_file_hash: Some(base_fh.clone()),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    let res_b = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceSymbol {
            symbol: "volumes".into(),
            content: "volumes:\n  db_data: {}\n  cache_data: {}".into(),
            preserve_leading: None,
            expected_symbol_hash: Some(volumes_hash),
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
    let after = fs::read_to_string(&path).unwrap();
    assert!(after.contains("# Core services"));
    assert!(after.contains("nginx:1.27"));
    assert!(after.contains("cache_data: {}"));

    // Logic guard: replace_body on YAML section must fail cleanly (never inject `{}`)
    let err_body = apply_ops_in_memory(
        &after,
        Language::Yaml,
        "docker-compose.yml",
        &[PatchOp::ReplaceBody {
            symbol: "volumes".into(),
            content: "db: {}".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err_body, SympatchError::InvalidOperation { .. }));

    // Broken YAML via PreToolUse edit_file (tab indentation / unclosed flow seq) -> MUST deny!
    let bad_yaml = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": path.to_str().unwrap(),
                "Target": "  cache_data: {}",
                "Replacement": "  cache_data: [1, 2"
            }
        }
    });
    let (out_bad, m_bad) = evaluate_pre_tool_use_json_with_metrics(&bad_yaml.to_string());
    assert_eq!(out_bad.decision, "deny");
    assert!(m_bad.syntax_blocked);
    assert!(out_bad.reason.unwrap().contains("YAML_ERROR"));

    // Logic guard: token-stream healing MUST NOT collapse separate YAML lines into one!
    let collapse_try = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": path.to_str().unwrap(),
                "Target": "db_data: {} cache_data: {}",
                "Replacement": "db_data: {}"
            }
        }
    });
    let (out_col, m_col) = evaluate_pre_tool_use_json_with_metrics(&collapse_try.to_string());
    assert_eq!(out_col.decision, "allow");
    assert!(out_col.overwrite.is_none());
    assert_eq!(m_col.healed_tokens, 0);

    // Multi-document YAML + GitHub Actions quoted `"on":` + Helm template write_file safety
    let multi = "---\n\"on\":\n  push:\n    branches: [main]\n---\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
    let multi_outline = index_source(multi, Language::Yaml, "ci.yml").unwrap();
    assert!(multi_outline.syntax_errors.is_empty());
    let multi_names: Vec<&str> = multi_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(multi_names, vec!["on", "jobs"]);

    let helm_path = dir.path().join("deployment.yaml");
    let helm_write = serde_json::json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": helm_path.to_str().unwrap(),
                "Content": "apiVersion: v1\n{{- if .Values.enabled }}\nkind: ConfigMap\n{{- end }}\n",
                "Overwrite": true
            }
        }
    });
    let (out_helm, m_helm) = evaluate_pre_tool_use_json_with_metrics(&helm_write.to_string());
    assert_eq!(out_helm.decision, "allow");
    assert!(!m_helm.syntax_blocked);
}

#[test]
fn markdown_hierarchical_sections_fenced_blocks_concurrent_merge_and_no_false_deny() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("GUIDE.md");
    fs::write(
        &path,
        r#"# SymPatch Guide

Intro paragraph.

## Cài đặt 🚀

### Windows

Install via binary.

### Linux

Build from source.

## Usage

````markdown
```bash
# NOT A HEADING INSIDE NESTED BACKTICKS
echo hi
```
````

~~~text
## ALSO NOT A HEADING INSIDE TILDES
~~~

Run `sympatch outline`.
"#,
    )
    .unwrap();

    let outline = outline_file(&path).unwrap();
    assert!(outline.syntax_errors.is_empty());

    let qnames: Vec<&str> = outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        qnames,
        vec![
            "SymPatch Guide",
            "SymPatch Guide > Cài đặt 🚀",
            "SymPatch Guide > Cài đặt 🚀 > Windows",
            "SymPatch Guide > Cài đặt 🚀 > Linux",
            "SymPatch Guide > Usage",
        ]
    );

    // Hierarchy span check: `Cài đặt 🚀` includes `Windows` & `Linux`, while `Windows` does not include `Linux`.
    let src = fs::read_to_string(&path).unwrap();
    let install = resolve_symbol(&outline.symbols, "Cài đặt 🚀").unwrap();
    let win = resolve_symbol(&outline.symbols, "Windows").unwrap();
    let install_txt = &src[install.span.start..install.span.end];
    let win_txt = &src[win.span.start..win.span.end];
    assert!(install_txt.contains("### Windows") && install_txt.contains("### Linux"));
    assert!(win_txt.contains("Install via binary.") && !win_txt.contains("### Linux"));

    // Concurrent CAS auto-merge editing `Windows` and `Usage`
    let base_fh = outline.file_hash.clone();
    let win_hash = win.symbol_hash.clone();
    let usage_hash = resolve_symbol(&outline.symbols, "Usage")
        .unwrap()
        .symbol_hash
        .clone();

    patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceSymbol {
            symbol: "Windows".into(),
            content: "### Windows\n\nDownload `sympatch.exe`.".into(),
            preserve_leading: None,
            expected_symbol_hash: Some(win_hash),
        }],
        base_file_hash: Some(base_fh.clone()),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();

    let res_u = patch_file(&FilePatchRequest {
        path: path.clone(),
        ops: vec![PatchOp::ReplaceSymbol {
            symbol: "Usage".into(),
            content: "## Usage\n\nRun `sympatch mcp`.".into(),
            preserve_leading: None,
            expected_symbol_hash: Some(usage_hash),
        }],
        base_file_hash: Some(base_fh),
        base_symbol_hashes: BTreeMap::new(),
        dry_run: false,
        allow_syntax_errors: false,
        verify_compiler: false,
        idempotency_key: None,
    })
    .unwrap();
    assert!(res_u.merged_concurrently);

    // Logic guard: Markdown prose with arbitrary punctuation `(` / `[` is NEVER denied by write_file hook!
    let prose_write = serde_json::json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": dir.path().join("notes.md").to_str().unwrap(),
                "Content": "# Notes\n\nSmiley :) and unmatched (paren [bracket\n",
                "Overwrite": true
            }
        }
    });
    let (out_md, m_md) = evaluate_pre_tool_use_json_with_metrics(&prose_write.to_string());
    assert_eq!(out_md.decision, "allow");
    assert!(!m_md.syntax_blocked);
}

#[test]
fn html_landmarks_ids_void_elements_body_ops_and_hook_guard() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("index.html");
    fs::write(
        &path,
        r#"<!DOCTYPE html>
<html>
<head>
  <style id="theme">
    body { margin: 0; }
  </style>
</head>
<body>
  <main>
    <!-- Hero banner -->
    <section id="hero">
      <h1>Hello</h1>
    </section>
    <input id="email" type="email">
  </main>
  <script id="boot">
    console.log("ready");
  </script>
</body>
</html>
"#,
    )
    .unwrap();

    let outline = outline_file(&path).unwrap();
    assert!(outline.syntax_errors.is_empty());
    let names: Vec<&str> = outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(names.contains(&"head"));
    assert!(names.contains(&"style#theme"));
    assert!(names.contains(&"body"));
    assert!(names.contains(&"main"));
    assert!(names.contains(&"section#hero"));
    assert!(names.contains(&"input#email"));
    assert!(names.contains(&"script#boot"));

    // Void element `<input id="email">` MUST have body_span == None and reject replace_body cleanly.
    let input_sym = resolve_symbol(&outline.symbols, "input#email").unwrap();
    assert!(input_sym.body_span.is_none());

    // `replace_body` and `insert_inside` on `section#hero` must preserve tags and NEVER insert `{}`!
    let src = fs::read_to_string(&path).unwrap();
    let patched = apply_ops_in_memory(
        &src,
        Language::Html,
        "index.html",
        &[
            PatchOp::ReplaceBody {
                symbol: "section#hero".into(),
                content: "<h1>Welcome</h1>".into(),
                expected_symbol_hash: None,
            },
            PatchOp::InsertInside {
                symbol: "section#hero".into(),
                content: "<p>Fast AST patching</p>".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(patched.syntax_valid);
    assert!(patched.patched_source.contains("<h1>Welcome</h1>"));
    assert!(patched.patched_source.contains("<p>Fast AST patching</p>"));
    assert!(!patched.patched_source.contains("<section id=\"hero\">{"));
    assert!(patched.patched_source.contains("</section>"));

    // Hook token-stream heals multi-line HTML tag drift cleanly
    let html_wrap = dir.path().join("btn.html");
    fs::write(
        &html_wrap,
        "<div id=\"box\">\n  <button\n    class=\"primary\"\n    type=\"submit\"\n  >Go</button>\n</div>\n",
    )
    .unwrap();
    let heal_req = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": html_wrap.to_str().unwrap(),
                "Target": "<button class=\"primary\" type=\"submit\">Go</button>",
                "Replacement": "<button class=\"primary\" type=\"button\">Go</button>"
            }
        }
    });
    let (out_heal, m_heal) = evaluate_pre_tool_use_json_with_metrics(&heal_req.to_string());
    assert_eq!(out_heal.decision, "allow");
    assert_eq!(m_heal.healed_tokens, 1);
}

#[test]
fn css_rules_media_keyframes_hex_colors_and_syntax_guard() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("styles.css");
    fs::write(
        &path,
        r#":root {
  --accent: #3b82f6;
}

/* Card surface */
.card {
  color: #ff00aa;
  padding: 12px;
}

@media (max-width: 768px) {
  .card {
    padding: 8px;
  }
}

@keyframes fadeIn {
  from { opacity: 0; }
  to { opacity: 1; }
}
"#,
    )
    .unwrap();

    let outline = outline_file(&path).unwrap();
    assert!(outline.syntax_errors.is_empty());
    let names: Vec<&str> = outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(names.contains(&":root"));
    assert!(names.contains(&".card"));
    assert!(names.contains(&"@media (max-width: 768px)"));
    assert!(names.contains(&"@media (max-width: 768px) > .card"));
    assert!(names.contains(&"@keyframes fadeIn"));

    let src = fs::read_to_string(&path).unwrap();
    let patched = apply_ops_in_memory(
        &src,
        Language::Css,
        "styles.css",
        &[PatchOp::InsertInside {
            symbol: ".card".into(),
            content: "border-radius: 12px;".into(),
            position: Some(InsertPosition::Bottom),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(patched.syntax_valid);
    assert!(patched.patched_source.contains("  border-radius: 12px;\n}"));

    // Token-stream healing on CSS containing `#ff00aa` hex color (proves `#` is NOT treated as comment!)
    let css_tok = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": path.to_str().unwrap(),
                "Target": ".card { color: #ff00aa; padding: 12px; }",
                "Replacement": ".card {\n  color: #10b981;\n  padding: 16px;\n}"
            }
        }
    });
    let (out_tok, m_tok) = evaluate_pre_tool_use_json_with_metrics(&css_tok.to_string());
    assert_eq!(out_tok.decision, "allow");
    assert_eq!(m_tok.healed_tokens, 1);

    // Broken CSS syntax (unclosed brace) denied by hook
    let css_bad = serde_json::json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": dir.path().join("bad.css").to_str().unwrap(),
                "Content": ".broken { color: red;\n",
                "Overwrite": true
            }
        }
    });
    let (out_bad, m_bad) = evaluate_pre_tool_use_json_with_metrics(&css_bad.to_string());
    assert_eq!(out_bad.decision, "deny");
    assert!(m_bad.syntax_blocked);
}

#[test]
fn java_csharp_bash_ruby_and_php_full_roundtrip_and_syntax_guards() {
    // 1. Java
    let java_src = r#"public record Point(int x, int y) {}

public class Greeter {
    /** Says hello. */
    public String greet(String name) {
        String note = "greet";
        return note + ":" + name;
    }
}
"#;
    let java_outline = index_source(java_src, Language::Java, "Greeter.java").unwrap();
    assert!(java_outline.syntax_errors.is_empty());
    let jnames: Vec<&str> = java_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(jnames, vec!["Point", "Greeter", "Greeter.greet"]);
    let java_patched = apply_ops_in_memory(
        java_src,
        Language::Java,
        "Greeter.java",
        &[
            PatchOp::ReplaceBody {
                symbol: "Greeter.greet".into(),
                content: "return \"hi \" + name;".into(),
                expected_symbol_hash: None,
            },
            PatchOp::InsertInside {
                symbol: "Greeter".into(),
                content: "public String bye(String name) {\n    return \"bye \" + name;\n}".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(java_patched.syntax_valid);
    assert!(
        java_patched
            .patched_source
            .contains("return \"hi \" + name;")
    );
    assert!(java_patched.patched_source.contains("public String bye"));

    // 2. C#
    let cs_src = r#"namespace App.Core {
    public class Engine {
        public int Count { get; set; }

        public int Run(int x) {
            return x + Count;
        }
    }
}
"#;
    let cs_outline = index_source(cs_src, Language::CSharp, "Engine.cs").unwrap();
    assert!(cs_outline.syntax_errors.is_empty());
    let cs_names: Vec<&str> = cs_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(cs_names.contains(&"App.Core"));
    assert!(cs_names.contains(&"App.Core.Engine"));
    assert!(cs_names.contains(&"App.Core.Engine.Count"));
    assert!(cs_names.contains(&"App.Core.Engine.Run"));
    let cs_patched = apply_ops_in_memory(
        cs_src,
        Language::CSharp,
        "Engine.cs",
        &[PatchOp::ReplaceBody {
            symbol: "App.Core.Engine.Run".into(),
            content: "return x * 2 + Count;".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(cs_patched.syntax_valid);
    assert!(cs_patched.patched_source.contains("return x * 2 + Count;"));

    // 3. Bash
    let sh_src = r#"#!/usr/bin/env bash
# Deploy app
deploy() {
  echo "deploying"
}

function cleanup {
  echo "cleaning"
}
"#;
    let sh_outline = index_source(sh_src, Language::Bash, "deploy.sh").unwrap();
    assert!(sh_outline.syntax_errors.is_empty());
    let sh_names: Vec<&str> = sh_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(sh_names, vec!["deploy", "cleanup"]);
    let sh_patched = apply_ops_in_memory(
        sh_src,
        Language::Bash,
        "deploy.sh",
        &[PatchOp::ReplaceBody {
            symbol: "deploy".into(),
            content: "echo \"v2 deploy\"".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(sh_patched.syntax_valid);
    assert!(sh_patched.patched_source.contains("echo \"v2 deploy\""));
    // Unclosed `if` in Bash rejected
    let sh_err = apply_ops_in_memory(
        sh_src,
        Language::Bash,
        "deploy.sh",
        &[PatchOp::ReplaceBody {
            symbol: "deploy".into(),
            content: "if true; then\n  echo missing_fi".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        sh_err,
        SympatchError::SyntaxErrorIntroduced { .. }
    ));

    // 4. Ruby (non-empty method + empty method + class insert_inside + syntax guard)
    let rb_src = r#"module Billing
  class Invoice
    def self.create(amount)
      new(amount)
    end

    def total
      100
    end

    def noop
    end
  end
end
"#;
    let rb_outline = index_source(rb_src, Language::Ruby, "invoice.rb").unwrap();
    assert!(rb_outline.syntax_errors.is_empty());
    let rb_names: Vec<&str> = rb_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        rb_names,
        vec![
            "Billing",
            "Billing::Invoice",
            "Billing::Invoice::self.create",
            "Billing::Invoice::total",
            "Billing::Invoice::noop",
        ]
    );
    let rb_patched = apply_ops_in_memory(
        rb_src,
        Language::Ruby,
        "invoice.rb",
        &[
            PatchOp::ReplaceBody {
                symbol: "Billing::Invoice::total".into(),
                content: "tax = 10\n100 + tax".into(),
                expected_symbol_hash: None,
            },
            PatchOp::ReplaceBody {
                symbol: "Billing::Invoice::noop".into(),
                content: "nil".into(),
                expected_symbol_hash: None,
            },
            PatchOp::InsertInside {
                symbol: "Billing::Invoice".into(),
                content: "def paid?\n  true\nend".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(rb_patched.syntax_valid);
    assert!(!rb_patched.patched_source.contains('{'));
    assert!(
        rb_patched
            .patched_source
            .contains("      tax = 10\n      100 + tax\n    end")
    );
    assert!(
        rb_patched
            .patched_source
            .contains("    def noop\n      nil\n    end")
    );
    assert!(
        rb_patched
            .patched_source
            .contains("    def paid?\n      true\n    end")
    );

    // Ruby syntax error (missing `end`) rejected
    let rb_err = apply_ops_in_memory(
        rb_src,
        Language::Ruby,
        "invoice.rb",
        &[PatchOp::ReplaceBody {
            symbol: "Billing::Invoice::total".into(),
            content: "if true\n  100".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        rb_err,
        SympatchError::SyntaxErrorIntroduced { .. }
    ));

    // 5. PHP
    let php_src = r#"<?php

class AuthService {
    /** Verify token. */
    public function verify(string $token): bool {
        return strlen($token) > 0;
    }
}

function boot(): string {
    return "ok";
}
"#;
    let php_outline = index_source(php_src, Language::Php, "auth.php").unwrap();
    assert!(php_outline.syntax_errors.is_empty());
    let php_names: Vec<&str> = php_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        php_names,
        vec!["AuthService", "AuthService::verify", "boot"]
    );
    let php_patched = apply_ops_in_memory(
        php_src,
        Language::Php,
        "auth.php",
        &[
            PatchOp::ReplaceBody {
                symbol: "AuthService::verify".into(),
                content: "return trim($token) !== '';".into(),
                expected_symbol_hash: None,
            },
            PatchOp::InsertInside {
                symbol: "AuthService".into(),
                content: "public function revoke(): void {\n    // done\n}".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(php_patched.syntax_valid);
    assert!(
        php_patched
            .patched_source
            .contains("return trim($token) !== '';")
    );
    assert!(
        php_patched
            .patched_source
            .contains("public function revoke(): void")
    );
}

#[test]
fn all_20_languages_path_detection_and_body_style_invariants() {
    let cases = [
        ("a.rs", Language::Rust, BodyStyle::Braced, true),
        ("a.ts", Language::TypeScript, BodyStyle::Braced, true),
        ("a.tsx", Language::Tsx, BodyStyle::Braced, true),
        ("a.js", Language::JavaScript, BodyStyle::Braced, true),
        ("a.jsx", Language::Jsx, BodyStyle::Braced, true),
        ("a.py", Language::Python, BodyStyle::PythonIndent, true),
        ("a.go", Language::Go, BodyStyle::Braced, true),
        ("a.c", Language::C, BodyStyle::Braced, true),
        ("a.h", Language::C, BodyStyle::Braced, true),
        ("a.cpp", Language::Cpp, BodyStyle::Braced, true),
        ("a.hpp", Language::Cpp, BodyStyle::Braced, true),
        ("a.java", Language::Java, BodyStyle::Braced, true),
        ("a.cs", Language::CSharp, BodyStyle::Braced, true),
        ("a.sh", Language::Bash, BodyStyle::Braced, true),
        ("a.rb", Language::Ruby, BodyStyle::RubyEnd, true),
        ("a.php", Language::Php, BodyStyle::Braced, true),
        ("a.html", Language::Html, BodyStyle::HtmlElement, true),
        ("a.css", Language::Css, BodyStyle::Braced, true),
        ("a.json", Language::Json, BodyStyle::Braced, true),
        ("a.toml", Language::Toml, BodyStyle::Section, true),
        ("a.yaml", Language::Yaml, BodyStyle::Section, false),
        ("a.yml", Language::Yaml, BodyStyle::Section, false),
        ("a.md", Language::Markdown, BodyStyle::Section, false),
    ];

    for (filename, expected_lang, expected_style, expected_tok_heal) in cases {
        let lang = Language::from_path(Path::new(filename))
            .unwrap_or_else(|| panic!("expected language for {filename}"));
        assert_eq!(lang, expected_lang, "wrong lang for {filename}");
        assert_eq!(
            lang.body_style(),
            expected_style,
            "wrong BodyStyle for {filename}"
        );
        assert_eq!(
            lang.supports_token_stream_healing(),
            expected_tok_heal,
            "wrong token-stream policy for {filename}"
        );
    }
}

#[test]
fn yaml_multiline_quoted_string_and_indent_drift_and_tab_rejection() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cfg.yaml");
    fs::write(
        &path,
        "description: \"hello\n  fake_key: 123\"\nservices:\n  api:\n    port: 8080\n",
    )
    .unwrap();

    // `fake_key` inside double-quoted multiline string MUST NOT be indexed!
    let outline = outline_file(&path).unwrap();
    assert!(outline.syntax_errors.is_empty());
    let names: Vec<&str> = outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(names, vec!["description", "services"]);

    // Indentation drift healing on nested YAML block preserves valid YAML structure
    let heal_req = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": path.to_str().unwrap(),
                "Target": "api:\n  port: 8080",
                "Replacement": "api:\n  port: 9090"
            }
        }
    });
    let (out, m) = evaluate_pre_tool_use_json_with_metrics(&heal_req.to_string());
    assert_eq!(out.decision, "allow");
    assert_eq!(m.healed_indent, 1);
    let ov = out.overwrite.unwrap();
    assert_eq!(
        ov["Replacement"].as_str().unwrap(),
        "  api:\n    port: 9090"
    );

    // Tab indentation in YAML MUST be denied by syntax guard
    let tab_bad = serde_json::json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": path.to_str().unwrap(),
                "Target": "    port: 8080",
                "Replacement": "\tport: 8080"
            }
        }
    });
    let (out_tab, m_tab) = evaluate_pre_tool_use_json_with_metrics(&tab_bad.to_string());
    assert_eq!(out_tab.decision, "deny");
    assert!(m_tab.syntax_blocked);
}

#[test]
fn html_empty_single_line_and_script_body_operations() {
    let src = "<!DOCTYPE html>\n<html>\n<body>\n  <div id=\"empty\"></div>\n  <p id=\"inline\">old</p>\n  <script id=\"app\">\n    const x = 1;\n  </script>\n</body>\n</html>\n";
    let patched = apply_ops_in_memory(
        src,
        Language::Html,
        "page.html",
        &[
            PatchOp::InsertInside {
                symbol: "div#empty".into(),
                content: "<span>filled</span>".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            },
            PatchOp::ReplaceBody {
                symbol: "p#inline".into(),
                content: "new".into(),
                expected_symbol_hash: None,
            },
            PatchOp::ReplaceBody {
                symbol: "script#app".into(),
                content: "const x = 42;".into(),
                expected_symbol_hash: None,
            },
        ],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(patched.syntax_valid);
    assert!(
        patched
            .patched_source
            .contains("<div id=\"empty\">\n    <span>filled</span>\n  </div>")
    );
    assert!(patched.patched_source.contains("<p id=\"inline\">new</p>"));
    assert!(patched.patched_source.contains("const x = 42;"));
}

#[test]
fn markdown_crlf_delete_and_replace_preserve_crlf() {
    let src = "# Doc\r\n\r\n## RemoveMe\r\nOld text\r\n\r\n## KeepMe\r\nKept text\r\n";
    let patched = apply_ops_in_memory(
        src,
        Language::Markdown,
        "DOC.md",
        &[PatchOp::DeleteSymbol {
            symbol: "RemoveMe".into(),
            expected_symbol_hash: None,
        }],
        &PatchOptions::default(),
    )
    .unwrap();
    assert!(patched.syntax_valid);
    assert!(!patched.patched_source.contains("RemoveMe"));
    assert!(patched.patched_source.contains("## KeepMe\r\nKept text"));
    // Verify 100% CRLF preserved (zero bare LF)
    let bytes = patched.patched_source.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            assert!(i > 0 && bytes[i - 1] == b'\r', "bare LF at {i}");
        }
    }
}

#[test]
fn csharp_file_scoped_namespace_and_php_unbraced_namespace_indexing() {
    let cs_src = "namespace App.Modern;\n\npublic class Worker {\n    public int Tick(int n) {\n        return n + 1;\n    }\n}\n";
    let cs_outline = index_source(cs_src, Language::CSharp, "Worker.cs").unwrap();
    assert!(cs_outline.syntax_errors.is_empty());
    let cs_names: Vec<&str> = cs_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        cs_names.iter().any(|n| n.ends_with("Worker")),
        "missing Worker in {cs_names:?}"
    );
    assert!(
        cs_names.iter().any(|n| n.ends_with("Worker.Tick")),
        "missing Worker.Tick in {cs_names:?}"
    );

    let php_src = "<?php\nnamespace App\\Services;\n\nclass Billing {\n    public function charge(int $cents): int {\n        return $cents;\n    }\n}\n";
    let php_outline = index_source(php_src, Language::Php, "Billing.php").unwrap();
    assert!(php_outline.syntax_errors.is_empty());
    let php_names: Vec<&str> = php_outline
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        php_names.iter().any(|n| n.ends_with("Billing")),
        "missing Billing in {php_names:?}"
    );
    assert!(
        php_names.iter().any(|n| n.ends_with("Billing::charge")),
        "missing Billing::charge in {php_names:?}"
    );
}

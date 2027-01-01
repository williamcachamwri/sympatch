use serde_json::json;
use std::fs;
use sympatch::hook::{HookPolicy, HookToolCall, evaluate_tool_call_with_policy, route_antigravity};
use sympatch::lang::Language;
use sympatch::patch::{PatchOp, PatchOptions, apply_ops_in_memory};
use sympatch::refactor::organize_imports_in_source;
use tempfile::tempdir;

#[test]
fn installed_plugin_preserves_native_edits_and_does_not_gate_reads_or_turns() {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../integrations/antigravity/hooks.json")).unwrap();
    let hooks = &config["sympatch-edit-guard"];
    assert_eq!(hooks["enabled"], true);
    assert!(hooks.get("PreInvocation").is_none());
    assert!(hooks.get("PostInvocation").is_none());
    assert_eq!(config.as_object().unwrap().len(), 1);
    assert_eq!(hooks.as_object().unwrap().len(), 3);
    assert_eq!(
        hooks["PreToolUse"][0]["matcher"],
        hooks["PostToolUse"][0]["matcher"]
    );
    for (event, action) in [
        ("PreToolUse", "pre-tool-use"),
        ("PostToolUse", "post-tool-use"),
    ] {
        let groups = hooks[event].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(
            groups[0]["hooks"][0]["command"],
            format!("bin\\sympatch.exe hook {action}")
        );
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("native.py");
    let original = "def f():\n    return 1\n";
    fs::write(&path, original).unwrap();
    let names: Vec<_> = hooks["PreToolUse"][0]["matcher"]
        .as_str()
        .unwrap()
        .split('|')
        .collect();
    assert!(names.contains(&"edit_file") && names.contains(&"write_file"));
    for &name in &names {
        let args = |new: &str| match name {
            "edit_file" => json!({"Path":path,"Edits":[{"Target":"return 1","Replacement":new}]}),
            "replace_file_content" => {
                json!({"TargetFile":path,"TargetContent":"return 1","ReplacementContent":new})
            }
            "multi_replace_file_content" => {
                json!({"TargetFile":path,"ReplacementChunks":[{"TargetContent":"return 1","ReplacementContent":new}]})
            }
            "write_file" => json!({"Path":path,"Content":format!("def f():\n    {new}\n")}),
            "write_to_file" => {
                json!({"target_file":path,"code_content":format!("def f():\n    {new}\n")})
            }
            "create_file" => {
                json!({"Path":dir.path().join("fresh.py"),"Content":format!("def f():\n    {new}\n")})
            }
            "append_file" => json!({"path":path,"content":format!("    {new}\n")}),
            _ => panic!("unexpected native matcher {name}"),
        };
        let check = |new: &str| {
            evaluate_tool_call_with_policy(
                &HookToolCall {
                    name: name.into(),
                    args: args(new),
                },
                HookPolicy::Balanced,
                4096,
            )
        };
        let (output, _, candidate) = check("return 2");
        assert_eq!(output.decision, "allow", "{name}");
        let candidate = candidate.unwrap();
        assert_eq!(candidate.existed_before, name != "create_file");
        let expected = if name == "append_file" {
            format!("{original}    return 2\n")
        } else {
            original.replace("return 1", "return 2")
        };
        assert_eq!(candidate.after_content, Some(expected), "{name}");
        let (output, _, candidate) = check("return (");
        assert_eq!(output.decision, "deny", "{name}");
        assert!(candidate.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!dir.path().join("fresh.py").exists());
    }
}

#[test]
fn native_edits_record_undo_without_injecting_messages_or_diff_files() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let dir = tempdir().unwrap();
    let path = dir.path().join("first file.py");
    let history = dir.path().join("journal");
    let hook = |event: &str, payload: &serde_json::Value| -> serde_json::Value {
        let mut proc = Command::new(env!("CARGO_BIN_EXE_sympatch"))
            .args(["hook", event])
            .env_remove("SYMPATCH_DISABLE_HISTORY")
            .env("SYMPATCH_HISTORY_DIR", &history)
            .env("SYMPATCH_DISABLE_STATS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        proc.stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = proc.wait_with_output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let create = json!({"conversationId":"A","toolCall":{"name":"write_file","id":"1",
        "args":{"Path":path,"Content":"a = 1\n"}}});
    let edit = json!({"conversationId":"A","toolCall":{"name":"edit_file","id":"2",
        "args":{"Path":path,"Target":"a = 1","Replacement":"a = 2\nb = 3"}}});
    for (call, source) in [(&create, "a = 1\n"), (&edit, "a = 2\nb = 3\n")] {
        assert_eq!(hook("pre-tool-use", call)["decision"], "allow");
        fs::write(&path, source).unwrap();
        assert_eq!(hook("post-tool-use", call), json!({}));
        assert_eq!(hook("post-tool-use", call), json!({}));
    }
    let entries = sympatch::history::list_entries_in(&history).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(!history.join("native-diffs").exists());

    // Cancelled and mismatching writes must not add undo entries.
    fs::write(&path, "a = 1\n").unwrap();
    for failed in [true, false] {
        assert_eq!(hook("pre-tool-use", &edit)["decision"], "allow");
        let mut post = edit.clone();
        if failed {
            post["error"] = json!("cancelled");
        }
        assert_eq!(hook("post-tool-use", &post), json!({}));
        assert_eq!(
            sympatch::history::list_entries_in(&history).unwrap().len(),
            2
        );
    }
}

#[test]
fn explicit_mcp_only_mode_remains_available_for_manual_configurations() {
    let message = route_antigravity(&json!({"invocationNum":0}), true);
    assert!(
        message["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .contains("sympatch_patch")
    );
    assert_eq!(
        route_antigravity(&json!({"invocationNum":1}), true),
        json!({})
    );
    let route = |name: &str, path: &str| {
        route_antigravity(
            &json!({"toolCall":{"name":name,"args":{"TargetFile":path}}}),
            false,
        )
    };
    for tool in [
        "read_file",
        "view_file",
        "view_file_outline",
        "view_code_item",
        "read_file_range",
        "edit_file",
        "write_file",
        "replace_file_content",
        "multi_replace_file_content",
        "write_to_file",
        "create_file",
        "append_file",
    ] {
        assert_eq!(route(tool, "src/f.rs")["decision"], "deny", "{tool}");
        assert_eq!(route(tool, "art.png"), json!({}));
    }
    for tool in [
        "run_command",
        "sympatch_patch",
        "mcp_sympatch_sympatch_read",
    ] {
        assert_eq!(route(tool, "f.rs"), json!({}));
    }
}

#[test]
fn strict_hook_checks_append_chunks_and_python_scope() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("f.py");
    fs::write(&path, "if flag:\n    one()\ntwo()\n").unwrap();
    for args in [
        json!({"TargetFile":path,"ReplacementChunks":[{"TargetContent":"two()","ReplacementContent":"("}]}),
        json!({"targetFile":path,"targetContent":"if flag:\n    one()\n    two()","replacementContent":"pass"}),
        json!({"path":path,"target":"missing","replacement":"pass"}),
        json!({"path":path,"append":true,"content":")"}),
    ] {
        let name = if args.get("append").is_some() {
            "write_file"
        } else {
            "edit_file"
        };
        let call = HookToolCall {
            name: name.into(),
            args,
        };
        let (output, _, snapshot) = evaluate_tool_call_with_policy(&call, HookPolicy::Strict, 4096);
        assert_eq!(output.decision, "deny", "{call:?}");
        assert!(snapshot.is_none() && output.overwrite.is_none());
    }
}

#[test]
fn imports_preserve_docstrings_conditions_and_side_effects() {
    let source = "\"\"\"module\nimport sys\n\"\"\"\nvalue = 1\n";
    let ensure = |statement: &str| {
        apply_ops_in_memory(
            source,
            Language::Python,
            "m.py",
            &[PatchOp::EnsureImport {
                import: statement.into(),
            }],
            &PatchOptions::default(),
        )
    };
    assert!(
        ensure("import sys")
            .unwrap()
            .patched_source
            .starts_with("\"\"\"module\nimport sys\n\"\"\"\nimport sys\n")
    );
    assert!(ensure("import os\nrun()").is_err());
    for (lang, src) in [
        (
            Language::Rust,
            "#[cfg(windows)]\nuse std::thread;\nuse std::fs;\n\n\n",
        ),
        (Language::TypeScript, "import 'z';\nimport 'a';\n"),
        (
            Language::Go,
            "package p\nimport (\"fmt\")\nfunc f(){\nprintln(2)\nprintln(1)\n}\n",
        ),
    ] {
        assert_eq!(organize_imports_in_source(src, lang).unwrap(), src);
    }
}

#[test]
fn grouped_import_diff_does_not_count_return_as_binding() {
    let src = "package p\nimport (\n\t\"fmt\"\n)\nfunc f() string {\n return \"hello\"\n}\n";
    let diff =
        sympatch::diff::diff_source(src, &src.replace("fmt", "io"), Language::Go, "p.go").unwrap();
    assert_eq!(diff.imports.added, ["\"io\""]);
    assert_eq!(diff.imports.removed, ["\"fmt\""]);
    let report =
        sympatch::refactor::detect_unused_imports_in_source(src, Language::Go, "p.go").unwrap();
    assert_eq!(report.unused.len(), 1);
    assert_eq!(report.unused[0].binding, "fmt");
}

#[test]
fn partial_project_scan_cannot_commit() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.rs");
    fs::write(&path, "fn old() {}").unwrap();
    fs::write(dir.path().join("invalid.rs"), [0xff]).unwrap();
    let mut request: sympatch::refs::ProjectRenameRequest = serde_json::from_value(json!({
        "root":dir.path(),"identifier":"old","new_name":"updated","dry_run":true
    }))
    .unwrap();
    assert_eq!(
        sympatch::refs::rename_project(&request)
            .unwrap()
            .files_failed,
        1
    );
    request.dry_run = false;
    assert!(sympatch::refs::rename_project(&request).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "fn old() {}");
}

#[test]
fn context_budget_and_recursive_definition_are_distinct() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.rs");
    fs::write(&path, "fn f() { f(); }\n").unwrap();
    let impact = sympatch::impact::analyze_impact(dir.path(), "f", None).unwrap();
    assert_eq!((impact.definitions.len(), impact.callers.len()), (1, 1));
    assert!(sympatch::impact::pack_context(dir.path(), &path, "f", Some(1), None).is_err());
}

#[test]
fn file_uri_roundtrip_preserves_literal_percent_sequence() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a%20 #đ.rs");
    fs::write(&path, "").unwrap();
    let uri = sympatch::lsp::path_to_file_uri(&path);
    assert!(uri.contains("%2520%20%23%C4%91"));
    assert_eq!(
        fs::canonicalize(sympatch::lsp::file_uri_to_path(&uri)).unwrap(),
        fs::canonicalize(path).unwrap()
    );
}

#[test]
fn misspelled_dry_run_is_rejected_before_writing() {
    assert!(
        serde_json::from_value::<sympatch::merge::FilePatchRequest>(json!({
            "path":"f.rs","dryRun":true,"ops":[{"op":"create_file","content":"fn f() {}"}]
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<PatchOp>(
            json!({"op":"replace_lines","start_line":1,"end_line":2})
        )
        .is_err()
    );
}

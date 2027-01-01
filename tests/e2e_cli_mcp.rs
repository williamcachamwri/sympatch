use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

fn cmd_no_stats() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_sympatch"));
    c.env("SYMPATCH_DISABLE_STATS", "1");
    c.env("SYMPATCH_DISABLE_HISTORY", "1");
    c
}

fn cmd_with_stats(stats_path: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_sympatch"));
    c.env_remove("SYMPATCH_DISABLE_STATS");
    c.env("SYMPATCH_STATS_PATH", stats_path);
    c.env("SYMPATCH_DISABLE_HISTORY", "1");
    c
}

#[test]
fn cli_outline_read_patch_and_apply_end_to_end() {
    let dir = TempDir::new().unwrap();
    let file_a = dir.path().join("math.rs");
    let file_b = dir.path().join("extra.rs");
    fs::write(
        &file_a,
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\npub fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
    )
    .unwrap();
    fs::write(
        &file_b,
        "pub fn mul(a: i32, b: i32) -> i32 {\n    a * b\n}\n",
    )
    .unwrap();

    // 1. CLI outline --json
    let out = cmd_no_stats()
        .args(["outline", file_a.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let outline_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outline_json["symbols"].as_array().unwrap().len(), 2);
    let base_file_hash = outline_json["file_hash"].as_str().unwrap().to_string();
    let add_hash = outline_json["symbols"][0]["symbol_hash"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. CLI read --json
    let out = cmd_no_stats()
        .args(["read", file_a.to_str().unwrap(), "add", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let read_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(read_json["symbols"][0]["symbol_hash"], add_hash);

    // 3. CLI patch --dry-run --json
    let out = cmd_no_stats()
        .args([
            "patch",
            file_a.to_str().unwrap(),
            "--op",
            "replace-body",
            "--symbol",
            "add",
            "--content",
            "a.saturating_add(b)",
            "--base-file-hash",
            &base_file_hash,
            "--expected-symbol-hash",
            &add_hash,
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let dry_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert!(
        dry_json["diff"]
            .as_str()
            .unwrap()
            .contains("saturating_add")
    );
    // Unchanged on disk after dry-run
    assert!(
        !fs::read_to_string(&file_a)
            .unwrap()
            .contains("saturating_add")
    );

    // 4. CLI apply - (atomic multi-file batch via stdin)
    let batch_spec = json!({
        "files": [
            {
                "path": file_a.to_str().unwrap(),
                "base_file_hash": base_file_hash,
                "ops": [{
                    "op": "replace_body",
                    "symbol": "add",
                    "content": "a.saturating_add(b)",
                    "expected_symbol_hash": add_hash
                }]
            },
            {
                "path": file_b.to_str().unwrap(),
                "ops": [{
                    "op": "replace_body",
                    "symbol": "mul",
                    "content": "a.saturating_mul(b)"
                }]
            }
        ]
    });

    let mut child = cmd_no_stats()
        .args(["apply", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(batch_spec.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let batch_res: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(batch_res["files_modified"], 2);
    assert!(
        fs::read_to_string(&file_a)
            .unwrap()
            .contains("saturating_add")
    );
    assert!(
        fs::read_to_string(&file_b)
            .unwrap()
            .contains("saturating_mul")
    );

    // 5. CLI syntax error returns non-zero exit code + structured JSON payload on stderr
    let out = cmd_no_stats()
        .args([
            "patch",
            file_a.to_str().unwrap(),
            "--op",
            "replace-body",
            "--symbol",
            "sub",
            "--content",
            "let broken = (;",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err_json: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err_json["code"], "SYNTAX_ERROR_INTRODUCED");
}

#[test]
fn mcp_stdio_subprocess_full_protocol_and_conflict_flow() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("service.ts");
    fs::write(
        &file,
        "export function login(user: string): boolean {\n  return user.length > 0;\n}\n\nexport function logout(user: string): void {\n  console.log(user);\n}\n",
    )
    .unwrap();
    let p = file.to_str().unwrap().to_string();

    let file_b = dir.path().join("helper.ts");
    fs::write(
        &file_b,
        "export function ping(): string {\n  return \"pong\";\n}\n",
    )
    .unwrap();
    let pb = file_b.to_str().unwrap().to_string();

    // Pre-fetch hashes via library so we can test concurrent auto-merge + conflict in one MCP session.
    let initial = sympatch::merge::outline_file(&file).unwrap();
    let base_fh = initial.file_hash.clone();
    let login_hash = initial.symbols[0].symbol_hash.clone();
    let logout_hash = initial.symbols[1].symbol_hash.clone();

    let messages = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}).to_string(),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"ping","params":{}}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}).to_string(),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"sympatch_read","arguments":{"path":p,"symbols":["login","logout"]}}}).to_string(),
        // Edit 1: updates `login` cleanly
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"sympatch_patch","arguments":{"path":p,"base_file_hash":base_fh,"ops":[{"op":"replace_body","symbol":"login","content":"return user.trim().length > 0;","expected_symbol_hash":login_hash}]}}}).to_string(),
        // Edit 2: uses OLD base_file_hash to edit disjoint `logout` -> MUST auto-merge!
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"sympatch_patch","arguments":{"path":p,"base_file_hash":base_fh,"ops":[{"op":"replace_body","symbol":"logout","content":"console.info(\"bye\", user);","expected_symbol_hash":logout_hash}]}}}).to_string(),
        // Edit 3: uses OLD login_hash on `login` again -> MUST return isError: true + SYMBOL_CONFLICT!
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"sympatch_patch","arguments":{"path":p,"base_file_hash":base_fh,"ops":[{"op":"replace_body","symbol":"login","content":"return false;","expected_symbol_hash":login_hash}]}}}).to_string(),
        // Edit 4: sympatch_batch atomic update across helper.ts
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"sympatch_batch","arguments":{"files":[{"path":pb,"ops":[{"op":"replace_body","symbol":"ping","content":"return \"ok\";"}]}]}}}).to_string(),
        // Unknown method -> JSON-RPC -32601
        json!({"jsonrpc":"2.0","id":9,"method":"unknown/method","params":{}}).to_string(),
        // Malformed JSON -> JSON-RPC -32700
        "{not valid json".to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = cmd_no_stats()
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
        .write_all(messages.as_bytes())
        .unwrap();
    drop(child.stdin.take());

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout_str = String::from_utf8(out.stdout).unwrap();
    let resps: Vec<Value> = stdout_str
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    // 11 lines sent - 1 notification = 10 JSON-RPC responses
    assert_eq!(resps.len(), 10);
    assert_eq!(resps[0]["result"]["serverInfo"]["name"], "sympatch");
    assert_eq!(resps[1]["result"], json!({}));
    assert_eq!(resps[2]["result"]["tools"].as_array().unwrap().len(), 13);

    // Read returned both symbols
    let read_payload: Value =
        serde_json::from_str(resps[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(read_payload["symbols"].as_array().unwrap().len(), 2);

    // Edit 1 succeeded without concurrent merge
    let p1: Value =
        serde_json::from_str(resps[4]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(resps[4]["result"]["isError"], false);
    assert_eq!(p1["merged_concurrently"], false);

    // Edit 2 auto-merged concurrently!
    let p2: Value =
        serde_json::from_str(resps[5]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(resps[5]["result"]["isError"], false);
    assert_eq!(p2["merged_concurrently"], true);

    // Edit 3 rejected as SYMBOL_CONFLICT!
    assert_eq!(resps[6]["result"]["isError"], true);
    let p3: Value =
        serde_json::from_str(resps[6]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(p3["code"], "SYMBOL_CONFLICT");

    // Edit 4 sympatch_batch succeeded!
    assert_eq!(resps[7]["result"]["isError"], false);
    let p4: Value =
        serde_json::from_str(resps[7]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(p4["files_modified"], 1);
    assert!(
        fs::read_to_string(&file_b)
            .unwrap()
            .contains("return \"ok\";")
    );

    // Unknown method -32601
    assert_eq!(resps[8]["error"]["code"], -32601);
    // Malformed JSON -32700
    assert_eq!(resps[9]["error"]["code"], -32700);

    // Verify final disk state contains both Edit 1 and Edit 2, and NOT Edit 3
    let final_disk = fs::read_to_string(&file).unwrap();
    assert!(final_disk.contains("user.trim().length > 0"));
    assert!(final_disk.contains("console.info(\"bye\", user)"));
    assert!(!final_disk.contains("return false;"));
}

#[test]
fn cross_process_concurrent_cli_agents_auto_merge_disjoint_symbols() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("swarm.rs");
    let mut initial = String::new();
    for i in 0..6 {
        initial.push_str(&format!(
            "pub fn worker_{i}(v: i32) -> i32 {{\n    v + {i}\n}}\n\n"
        ));
    }
    fs::write(&file, &initial).unwrap();

    let outline = sympatch::merge::outline_file(&file).unwrap();
    let base_fh = outline.file_hash.clone();

    // Spawn 6 independent OS processes simultaneously, all using the SAME stale base_file_hash.
    let mut children = Vec::new();
    for (i, sym) in outline.symbols.iter().enumerate() {
        let child = cmd_no_stats()
            .args([
                "patch",
                file.to_str().unwrap(),
                "--op",
                "replace-body",
                "--symbol",
                &sym.qualified_name,
                "--content",
                &format!("v * 100 + {i}"),
                "--base-file-hash",
                &base_fh,
                "--expected-symbol-hash",
                &sym.symbol_hash,
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        children.push((i, child));
    }

    let mut merged = 0usize;
    for (i, child) in children {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "worker process {i} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let res: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(res["syntax_valid"], true);
        if res["merged_concurrently"] == true {
            merged += 1;
        }
    }
    // 5 of 6 independent OS processes observed file drift and auto-merged cleanly via OS File::lock!
    assert_eq!(merged, 5);

    let final_outline = sympatch::merge::outline_file(&file).unwrap();
    assert!(final_outline.syntax_errors.is_empty());
    let final_src = fs::read_to_string(&file).unwrap();
    for i in 0..6 {
        assert!(
            final_src.contains(&format!("v * 100 + {i}")),
            "missing cross-process edit from worker {i}"
        );
    }
}

#[test]
fn cli_hook_pre_tool_use_guards_syntax_and_heals_drift() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("hooked.rs");
    fs::write(
        &file,
        "impl Calc {\r\n    pub fn sum(&self, a: i32) -> i32 {\r\n        a + 1\r\n    }\r\n}\r\n",
    )
    .unwrap();

    // 1. Drifted indentation + LF target -> allow + overwrite with exact CRLF/4-space Target & Replacement
    let heal_payload = json!({
        "hookEventName": "PreToolUse",
        "toolCall": {
            "id": "call_1",
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "pub fn sum(&self, a: i32) -> i32 {\n    a + 1\n}",
                "Replacement": "pub fn sum(&self, a: i32) -> i32 {\n    a + 10\n}"
            }
        }
    });

    let mut child = cmd_no_stats()
        .args(["hook", "pre-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(heal_payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let resp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(resp["decision"], "allow");
    assert_eq!(
        resp["overwrite"]["Target"].as_str().unwrap(),
        "    pub fn sum(&self, a: i32) -> i32 {\r\n        a + 1\r\n    }"
    );
    assert_eq!(
        resp["overwrite"]["Replacement"].as_str().unwrap(),
        "    pub fn sum(&self, a: i32) -> i32 {\r\n        a + 10\r\n    }"
    );

    // 2. Broken syntax edit_file -> deny with syntax guard message
    let bad_payload = json!({
        "hookEventName": "PreToolUse",
        "toolCall": {
            "id": "call_2",
            "name": "edit_file",
            "args": {
                "Path": file.to_str().unwrap(),
                "Target": "        a + 1",
                "Replacement": "        let x = (;"
            }
        }
    });
    let mut child = cmd_no_stats()
        .args(["hook", "pre-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(bad_payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let resp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(resp["decision"], "deny");
    assert!(resp["reason"].as_str().unwrap().contains("syntax guard"));
}

#[test]
fn cli_and_mcp_stats_record_real_telemetry_and_reset() {
    let dir = TempDir::new().unwrap();
    let stats_file = dir.path().join("telemetry.json");
    let code_file = dir.path().join("sample.rs");
    fs::write(
        &code_file,
        "pub fn alpha(x: i32) -> i32 {\n    let v =\n        x + 1;\n    v\n}\n\npub fn beta(x: i32) -> i32 {\n    x + 2\n}\n",
    )
    .unwrap();

    let stats_env = stats_file.to_str().unwrap();

    // 1. CLI outline + read record real byte counters
    let out = cmd_with_stats(stats_env)
        .args(["outline", code_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = cmd_with_stats(stats_env)
        .args(["read", code_file.to_str().unwrap(), "alpha"])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 2. Hook token-stream heal + syntax deny record real hook metrics
    let token_heal = json!({
        "hookEventName": "PreToolUse",
        "toolCall": {
            "id": "t1",
            "name": "edit_file",
            "args": {
                "Path": code_file.to_str().unwrap(),
                "Target": "let v = x + 1;",
                "Replacement": "let v = x + 10;"
            }
        }
    });
    let mut child = cmd_with_stats(stats_env)
        .args(["hook", "pre-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(token_heal.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let resp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(resp["decision"], "allow");
    assert!(
        resp["overwrite"]["Target"]
            .as_str()
            .unwrap()
            .contains("let v =\n")
    );

    let bad_hook = json!({
        "hookEventName": "PreToolUse",
        "toolCall": {
            "id": "t2",
            "name": "edit_file",
            "args": {
                "Path": code_file.to_str().unwrap(),
                "Target": "    x + 2",
                "Replacement": "    let bad = (;"
            }
        }
    });
    let mut child = cmd_with_stats(stats_env)
        .args(["hook", "pre-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(bad_hook.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let resp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(resp["decision"], "deny");

    // 3. CLI stats --json reflects exact counts
    let out = cmd_with_stats(stats_env)
        .args(["stats", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["stats"]["outline_calls"], 1);
    assert_eq!(report["stats"]["read_calls"], 1);
    assert_eq!(report["stats"]["hook_calls"], 2);
    assert_eq!(report["stats"]["hook_healed_tokens"], 1);
    assert_eq!(report["stats"]["hook_syntax_blocked"], 1);
    assert_eq!(report["total_hook_heals"], 1);
    assert_eq!(report["total_syntax_errors_blocked"], 1);

    // 4. MCP sympatch_stats reads and resets cleanly
    let msgs = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sympatch_stats","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sympatch_stats","arguments":{"reset":true}}}).to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = cmd_with_stats(stats_env)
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
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);

    let before_reset: Value =
        serde_json::from_str(lines[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(before_reset["stats"]["hook_healed_tokens"], 1);

    let after_reset: Value =
        serde_json::from_str(lines[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(after_reset["stats"]["hook_healed_tokens"], 0);
    assert_eq!(after_reset["stats"]["outline_calls"], 0);
}

#[test]
fn cli_and_mcp_ensure_import_undo_and_refs_end_to_end() {
    let dir = TempDir::new().unwrap();
    let hist_dir = dir.path().join("history");
    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let f1 = src_dir.join("lib.rs");
    let f2 = src_dir.join("caller.rs");
    let orig_f1 = "pub fn target_fn(x: i32) -> i32 {\n    x + 1\n}\n";
    fs::write(&f1, orig_f1).unwrap();
    fs::write(
        &f2,
        "// target_fn in comment\npub fn run() -> i32 {\n    target_fn(5)\n}\n",
    )
    .unwrap();

    // 1. CLI ensure-import records undo history
    let out = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist_dir.to_str().unwrap())
        .args([
            "patch",
            f1.to_str().unwrap(),
            "--op",
            "ensure-import",
            "--content",
            "use std::sync::Arc;",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let patch_res: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(patch_res["undo_id"].as_str().is_some());
    assert!(
        fs::read_to_string(&f1)
            .unwrap()
            .contains("use std::sync::Arc;")
    );

    // 2. CLI refs finds exact AST hits (skips comment)
    let out = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env("SYMPATCH_DISABLE_HISTORY", "1")
        .args(["refs", src_dir.to_str().unwrap(), "target_fn", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let refs_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(refs_json["total_hits"], 2);

    // 3. MCP sympatch_undo --list and revert + sympatch_refs
    let msgs = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sympatch_undo","arguments":{"list":true}}}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sympatch_undo","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sympatch_refs","arguments":{"path":src_dir.to_str().unwrap(),"identifier":"target_fn"}}}).to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist_dir.to_str().unwrap())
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
    assert_eq!(resps.len(), 3);

    let list_val: Value =
        serde_json::from_str(resps[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(list_val["entries"].as_array().unwrap().len(), 1);

    let undo_val: Value =
        serde_json::from_str(resps[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(undo_val["files_restored"], 1);
    assert_eq!(fs::read_to_string(&f1).unwrap(), orig_f1);

    let refs_val: Value =
        serde_json::from_str(resps[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(refs_val["total_hits"], 2);
}

#[test]
fn cli_and_mcp_v05_hook_undo_create_replace_lines_rename_project_and_filters() {
    let dir = TempDir::new().unwrap();
    let hist_dir = dir.path().join("hist");
    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(dir.path().join(".gitignore"), "ignored_dir/\n").unwrap();
    let ign = dir.path().join("ignored_dir");
    fs::create_dir_all(&ign).unwrap();
    fs::write(ign.join("skip.rs"), "pub fn old_api() {}\n").unwrap();

    let f_lib = src_dir.join("lib.rs");
    let orig_lib = "// top comment\npub struct Svc;\nimpl Svc {\n    pub fn old_api(&self) -> i32 {\n        let a = 1;\n        let b = 2;\n        a + b\n    }\n}\n";
    fs::write(&f_lib, orig_lib).unwrap();

    let f_new = src_dir.join("extra").join("caller.rs");

    // Only the matching PostToolUse confirmation may publish an undo entry.
    let hook_payload = json!({
        "toolCall": {
            "id":"native-test",
            "name": "edit_file",
            "args": {
                "Path": f_lib.to_str().unwrap(),
                "Target": "// top comment",
                "Replacement": "// updated comment"
            }
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist_dir.to_str().unwrap())
        .args(["hook", "pre-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(hook_payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let hook_resp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hook_resp["decision"], "allow");
    // Simulate host applying native edit_file, then undo via CLI!
    fs::write(
        &f_lib,
        orig_lib.replace("// top comment", "// updated comment"),
    )
    .unwrap();
    assert!(
        sympatch::history::list_entries_in(&hist_dir)
            .unwrap()
            .is_empty()
    );
    let mut post = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", &hist_dir)
        .args(["hook", "post-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    post.stdin
        .take()
        .unwrap()
        .write_all(hook_payload.to_string().as_bytes())
        .unwrap();
    assert!(post.wait().unwrap().success());
    let undo_out = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist_dir.to_str().unwrap())
        .args(["undo", "--json"])
        .output()
        .unwrap();
    assert!(
        undo_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&undo_out.stderr)
    );
    assert_eq!(fs::read_to_string(&f_lib).unwrap(), orig_lib);

    // 2. CLI outline --max-depth 0 + read --start-line 1 --end-line 2 + patch create-file + patch replace-lines
    let out = cmd_no_stats()
        .args([
            "outline",
            f_lib.to_str().unwrap(),
            "--max-depth",
            "0",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let ol: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ol["total_symbols"], 3);
    assert_eq!(ol["symbols"].as_array().unwrap().len(), 2);

    let out = cmd_no_stats()
        .args([
            "read",
            f_lib.to_str().unwrap(),
            "--start-line",
            "1",
            "--end-line",
            "2",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let rd: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rd["source"], "// top comment\npub struct Svc;");

    // 3. MCP session: batch create_file + replace_lines -> sympatch_rename_project -> sympatch_undo (reverts rename) -> sympatch_undo (deletes created file & reverts replace_lines)!
    let msgs = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sympatch_batch","arguments":{"files":[
            {"path":f_new.to_str().unwrap(),"ops":[{"op":"create_file","content":"pub fn invoke(s: &crate::Svc) -> i32 {\n    s.old_api()\n}\n"}]},
            {"path":f_lib.to_str().unwrap(),"ops":[{"op":"replace_lines","start_line":1,"end_line":1,"content":"// batch banner"}]}
        ]}}}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sympatch_rename_project","arguments":{"path":dir.path().to_str().unwrap(),"identifier":"old_api","new_name":"new_api"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sympatch_outline","arguments":{"path":f_lib.to_str().unwrap(),"kind":"method","query":"new_api"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"sympatch_read","arguments":{"path":f_lib.to_str().unwrap(),"symbols":["Svc::new_api"],"start_line":5,"end_line":6}}}).to_string(),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"sympatch_undo","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"sympatch_undo","arguments":{}}}).to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = Command::new(env!("CARGO_BIN_EXE_sympatch"))
        .env("SYMPATCH_DISABLE_STATS", "1")
        .env_remove("SYMPATCH_DISABLE_HISTORY")
        .env("SYMPATCH_HISTORY_DIR", hist_dir.to_str().unwrap())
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

    let batch_val: Value =
        serde_json::from_str(resps[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(batch_val["files_modified"], 2);
    assert!(batch_val["undo_id"].as_str().is_some());

    let ren_val: Value =
        serde_json::from_str(resps[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ren_val["files_modified"], 2);
    assert_eq!(ren_val["total_occurrences_renamed"], 2);

    let ol_val: Value =
        serde_json::from_str(resps[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ol_val["symbols"].as_array().unwrap().len(), 1);
    assert_eq!(ol_val["symbols"][0]["qualified_name"], "Svc::new_api");

    let slice_val: Value =
        serde_json::from_str(resps[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(slice_val["symbols"][0]["truncated"], true);

    // After both undos: rename reverted AND created file deleted AND lib.rs back to orig_lib!
    assert!(!f_new.exists());
    assert_eq!(fs::read_to_string(&f_lib).unwrap(), orig_lib);
    // Gitignored file was never touched!
    assert!(
        fs::read_to_string(ign.join("skip.rs"))
            .unwrap()
            .contains("old_api")
    );
}

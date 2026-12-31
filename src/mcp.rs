use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::SympatchError;
use crate::history;
use crate::merge::{
    BatchPatchRequest, FilePatchRequest, outline_file, patch_batch, patch_file,
    read_symbol_from_file,
};
use crate::patch::PatchOp;
use crate::refs;
use crate::stats;

const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

/// Run the MCP JSON-RPC 2.0 server over standard input and output.
pub fn run_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(stdin.lock(), stdout.lock())
}

/// Generic MCP JSON-RPC 2.0 transport loop (line-delimited JSON).
pub fn serve<R: BufRead, W: Write>(mut reader: R, mut writer: W) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) => handle_request(req),
            Err(e) => Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id: Value::Null,
                result: None,
                error: Some(JsonRpcError {
                    code: -32700,
                    message: format!("parse error: {e}"),
                    data: None,
                }),
            }),
        };

        if let Some(resp) = response {
            serde_json::to_writer(&mut writer, &resp)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn handle_request(req: JsonRpcRequest) -> Option<JsonRpcResponse> {
    // Notifications have no `id` and must not receive a JSON-RPC response.
    let id = req.id?;

    let (result, error) = match req.method.as_str() {
        "initialize" => {
            let client_ver = req
                .params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            let res = json!({
                "protocolVersion": client_ver,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "sympatch",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            (Some(res), None)
        }
        "ping" => (Some(json!({})), None),
        "tools/list" => (Some(json!({ "tools": tool_definitions() })), None),
        "tools/call" => match handle_tool_call(&req.params) {
            Ok(val) => (Some(val), None),
            Err(err) => (None, Some(err)),
        },
        other => (
            None,
            Some(JsonRpcError {
                code: -32601,
                message: format!("method not found: {other}"),
                data: None,
            }),
        ),
    };

    Some(JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result,
        error,
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "sympatch_outline",
            "description": "Parse a source file with Tree-sitter and return a compact symbol outline with qualified names, kinds, line ranges, signatures, file_hash, and per-symbol hashes.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to the source file (.rs, .ts, .tsx, .js, .jsx, .py, .go, .c, .h, .cpp, .hpp, .java, .cs, .sh, .rb, .php, .html, .css, .json, .toml, .yaml, .yml, .md)." }
                }
            }
        },
        {
            "name": "sympatch_read",
            "description": "Read exact source code, line range, file_hash, and symbol_hash for one or more symbols without loading the full file.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "symbols"],
                "properties": {
                    "path": { "type": "string", "description": "Path to the source file." },
                    "symbols": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "One or more symbol queries (qualified name, unambiguous leaf name, or name#ordinal)."
                    },
                    "include_leading": {
                        "type": "boolean",
                        "default": true,
                        "description": "Include contiguous leading doc comments, attributes, or decorators."
                    }
                }
            }
        },
        {
            "name": "sympatch_patch",
            "description": "Apply structural AST symbol patch operations with automatic indentation/EOL matching, pre-write Tree-sitter syntax verification, and concurrent symbol-level CAS auto-merge.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "ops"],
                "properties": {
                    "path": { "type": "string" },
                    "ops": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Ordered list of AST patch operations (replace_symbol, replace_body, insert_before, insert_after, insert_inside, delete_symbol, rename_symbol, ensure_import).",
                        "items": { "type": "object" }
                    },
                    "base_file_hash": {
                        "type": "string",
                        "description": "Optional file_hash from outline/read to enable concurrent drift detection and symbol-level auto-merge."
                    },
                    "base_symbol_hashes": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Optional map of symbol_query -> expected symbol_hash for concurrent auto-merge."
                    },
                    "dry_run": { "type": "boolean", "default": false },
                    "allow_syntax_errors": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_batch",
            "description": "Atomically apply structural AST patches across multiple files with deadlock-free locking, in-memory validation, and rollback on failure.",
            "inputSchema": {
                "type": "object",
                "required": ["files"],
                "properties": {
                    "files": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "object" }
                    },
                    "dry_run": { "type": "boolean", "default": false },
                    "allow_syntax_errors": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_stats",
            "description": "Return measured telemetry counters (context bytes saved, syntax errors blocked, concurrent auto-merges, and PreToolUse hook heals). Optionally reset counters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reset": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_undo",
            "description": "Atomically undo a recent sympatch_patch or sympatch_batch transaction with CAS hash verification, or list available undo history entries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "list": { "type": "boolean", "default": false, "description": "List recent undoable transactions instead of reverting." },
                    "id": { "type": "string", "description": "Optional specific undo entry id (defaults to latest)." },
                    "force": { "type": "boolean", "default": false, "description": "Bypass CAS check if file changed since the transaction." },
                    "dry_run": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_refs",
            "description": "Find exact Tree-sitter AST identifier references across a file or directory (skips comments, string literals, and build directories) with enclosing symbol names and hashes.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "identifier"],
                "properties": {
                    "path": { "type": "string", "description": "File or root directory to search." },
                    "identifier": { "type": "string", "description": "Exact identifier name to find." },
                    "max_results": { "type": "integer", "minimum": 1, "default": 200 }
                }
            }
        }
    ])
}

#[derive(Debug, Deserialize)]
struct StatsArgs {
    #[serde(default)]
    reset: bool,
}

#[derive(Debug, Deserialize)]
struct UndoArgs {
    #[serde(default)]
    list: bool,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Deserialize)]
struct RefsArgs {
    path: PathBuf,
    identifier: String,
    #[serde(default)]
    max_results: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct OutlineArgs {
    path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: PathBuf,
    symbols: Vec<String>,
    #[serde(default = "default_true")]
    include_leading: bool,
}

#[derive(Debug, Deserialize)]
struct PatchArgs {
    path: PathBuf,
    ops: Vec<PatchOp>,
    #[serde(default)]
    base_file_hash: Option<String>,
    #[serde(default)]
    base_symbol_hashes: BTreeMap<String, String>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    allow_syntax_errors: bool,
}

fn default_true() -> bool {
    true
}

fn handle_tool_call(params: &Value) -> std::result::Result<Value, JsonRpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| JsonRpcError {
            code: -32602,
            message: "missing tool name".into(),
            data: None,
        })?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome: std::result::Result<Value, SympatchError> = match name {
        "sympatch_outline" => {
            let args: OutlineArgs =
                serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                    code: -32602,
                    message: format!("invalid arguments for sympatch_outline: {e}"),
                    data: None,
                })?;
            outline_file(&args.path).map(|o| {
                let compact_symbols: Vec<Value> = o
                    .symbols
                    .iter()
                    .map(|s| {
                        json!({
                            "qualified_name": s.qualified_name,
                            "kind": s.kind,
                            "start_line": s.start_line,
                            "end_line": s.end_line,
                            "signature": s.signature,
                            "symbol_hash": s.symbol_hash,
                            "occurrence": s.occurrence,
                        })
                    })
                    .collect();
                let payload = json!({
                    "path": o.path,
                    "language": o.language,
                    "file_hash": o.file_hash,
                    "total_lines": o.total_lines,
                    "total_bytes": o.total_bytes,
                    "syntax_errors": o.syntax_errors,
                    "symbols": compact_symbols,
                });
                let emitted = serde_json::to_string(&payload)
                    .map(|s| s.len())
                    .unwrap_or(0) as u64;
                let raw_bytes = o.total_bytes as u64;
                stats::record(|st| {
                    st.outline_calls += 1;
                    st.outline_raw_bytes += raw_bytes;
                    st.outline_emitted_bytes += emitted;
                });
                payload
            })
        }
        "sympatch_read" => {
            let args: ReadArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_read: {e}"),
                data: None,
            })?;
            if args.symbols.is_empty() {
                Err(SympatchError::InvalidOperation {
                    message: "symbols array must not be empty".into(),
                })
            } else {
                let raw_file_bytes = std::fs::metadata(&args.path).map(|m| m.len()).unwrap_or(0);
                let mut reads = Vec::with_capacity(args.symbols.len());
                let mut err_out = None;
                for sym in &args.symbols {
                    match read_symbol_from_file(&args.path, sym, args.include_leading) {
                        Ok(r) => reads.push(r),
                        Err(e) => {
                            err_out = Some(e);
                            break;
                        }
                    }
                }
                match err_out {
                    Some(e) => Err(e),
                    None => {
                        let emitted: u64 = reads.iter().map(|r| r.source.len() as u64).sum();
                        stats::record(|st| {
                            st.read_calls += 1;
                            st.read_raw_file_bytes += raw_file_bytes;
                            st.read_emitted_bytes += emitted;
                        });
                        Ok(json!({
                            "path": reads[0].path,
                            "language": reads[0].language,
                            "file_hash": reads[0].file_hash,
                            "symbols": reads,
                        }))
                    }
                }
            }
        }
        "sympatch_patch" => {
            let args: PatchArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_patch: {e}"),
                data: None,
            })?;
            let res = patch_file(&FilePatchRequest {
                path: args.path,
                ops: args.ops,
                base_file_hash: args.base_file_hash,
                base_symbol_hashes: args.base_symbol_hashes,
                dry_run: args.dry_run,
                allow_syntax_errors: args.allow_syntax_errors,
            });
            match &res {
                Ok(r) => stats::record(|st| {
                    st.patch_calls += 1;
                    if r.merged_concurrently {
                        st.patch_auto_merges += 1;
                    }
                }),
                Err(SympatchError::SymbolConflict(_)) => stats::record(|st| {
                    st.patch_calls += 1;
                    st.patch_conflicts_blocked += 1;
                }),
                Err(SympatchError::SyntaxErrorIntroduced { .. }) => stats::record(|st| {
                    st.patch_calls += 1;
                    st.patch_syntax_blocked += 1;
                }),
                Err(_) => stats::record(|st| {
                    st.patch_calls += 1;
                }),
            }
            res.map(|r| serde_json::to_value(r).unwrap())
        }
        "sympatch_batch" => {
            let args: BatchPatchRequest =
                serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                    code: -32602,
                    message: format!("invalid arguments for sympatch_batch: {e}"),
                    data: None,
                })?;
            let res = patch_batch(&args);
            match &res {
                Ok(r) => stats::record(|st| {
                    st.batch_calls += 1;
                    st.batch_files_modified += r.files_modified as u64;
                    st.patch_auto_merges += r.files_merged_concurrently as u64;
                }),
                Err(SympatchError::SymbolConflict(_)) => stats::record(|st| {
                    st.batch_calls += 1;
                    st.patch_conflicts_blocked += 1;
                }),
                Err(SympatchError::SyntaxErrorIntroduced { .. }) => stats::record(|st| {
                    st.batch_calls += 1;
                    st.patch_syntax_blocked += 1;
                }),
                Err(_) => stats::record(|st| {
                    st.batch_calls += 1;
                }),
            }
            res.map(|r| serde_json::to_value(r).unwrap())
        }
        "sympatch_stats" => {
            let args: StatsArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_stats: {e}"),
                data: None,
            })?;
            let report = if args.reset {
                stats::reset_default_stats()
            } else {
                stats::load_default_report()
            };
            report.map(|r| serde_json::to_value(r).unwrap())
        }
        "sympatch_undo" => {
            let args: UndoArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_undo: {e}"),
                data: None,
            })?;
            if args.list {
                history::list_entries().map(|entries| json!({ "entries": entries }))
            } else {
                history::undo_transaction(args.id.as_deref(), args.force, args.dry_run)
                    .map(|r| serde_json::to_value(r).unwrap())
            }
        }
        "sympatch_refs" => {
            let args: RefsArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_refs: {e}"),
                data: None,
            })?;
            refs::find_references(&args.path, &args.identifier, args.max_results)
                .map(|r| serde_json::to_value(r).unwrap())
        }
        unknown => {
            return Err(JsonRpcError {
                code: -32601,
                message: format!("unknown tool: {unknown}"),
                data: None,
            });
        }
    };

    match outcome {
        Ok(value) => Ok(json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&value).unwrap()
            }],
            "isError": false
        })),
        Err(err) => Ok(json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&err.to_payload()).unwrap()
            }],
            "isError": true
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use tempfile::TempDir;

    #[test]
    fn mcp_initialize_list_outline_read_and_patch() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("demo.rs");
        fs::write(
            &file,
            "pub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    2\n}\n",
        )
        .unwrap();

        let p = file.display().to_string();
        let input_lines = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}).to_string(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}).to_string(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sympatch_outline","arguments":{"path":p}}}).to_string(),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"sympatch_patch","arguments":{"path":p,"ops":[{"op":"replace_body","symbol":"beta","content":"42"}]}}}).to_string(),
        ]
        .join("\n")
            + "\n";

        let mut out_buf = Vec::new();
        serve(Cursor::new(input_lines.into_bytes()), &mut out_buf).unwrap();

        let out_str = String::from_utf8(out_buf).unwrap();
        let responses: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        // Notification must not produce a response -> 4 responses for 4 requests with ids.
        assert_eq!(responses.len(), 4);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["serverInfo"]["name"], "sympatch");

        let tools = responses[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 7);

        let outline_text = responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let outline_json: Value = serde_json::from_str(outline_text).unwrap();
        assert_eq!(outline_json["symbols"].as_array().unwrap().len(), 2);

        assert_eq!(responses[3]["result"]["isError"], false);
        assert!(fs::read_to_string(&file).unwrap().contains("42"));
    }
}

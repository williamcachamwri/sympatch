use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
    mpsc,
};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cache;
use crate::compiler;
use crate::diff;
use crate::error::SympatchError;
use crate::history;
use crate::impact;
use crate::lang::{Language, SymbolKind};
use crate::lsp;
use crate::merge::{
    BatchPatchRequest, FilePatchRequest, OutlineFilter, filter_outline_symbols, outline_file,
    patch_batch, patch_file, read_lines_from_file, read_symbols_from_file,
};
use crate::patch::PatchOp;
use crate::refactor;
use crate::refs::{self, ProjectRenameRequest};
use crate::stats;

const PROTOCOL_VERSION: &str = "2024-11-05";
const RUNNING: u8 = 0;
const CANCELLED: u8 = 1;
const WRITING: u8 = 2;
thread_local! {
    static ACTIVE: std::cell::RefCell<Option<Arc<AtomicU8>>> = const {std::cell::RefCell::new(None)};
}

// An admitted transaction must run to commit or rollback, even if a late cancel arrives.
pub(crate) fn before_write() -> crate::error::Result<()> {
    ACTIVE.with_borrow(|current| {
        if let Some(flag) = current
            && flag.compare_exchange(RUNNING, WRITING, Ordering::AcqRel, Ordering::Acquire)
                == Err(CANCELLED)
        {
            return Err(SympatchError::InvalidOperation {
                message: "Request cancelled".into(),
            });
        }
        Ok(())
    })
}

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
    serve(stdin.lock(), stdout)
}

/// Generic MCP JSON-RPC 2.0 transport loop (line-delimited JSON).
/// Supports request cancellation notifications (`$/cancelRequest` & `notifications/cancelled`)
/// and cleanly shuts down pooled LSP sessions on EOF.
pub fn serve<R: BufRead, W: Write + Send>(reader: R, mut writer: W) -> io::Result<()> {
    type Job = (serde_json::Result<JsonRpcRequest>, Arc<AtomicU8>);
    let live = Mutex::new(HashMap::<String, Arc<AtomicU8>>::new());
    let result = std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel::<Job>(256);
        let registry = &live;
        let worker = scope.spawn(move || -> io::Result<()> {
            for (request, flag) in rx {
                let response = match request {
                    Ok(req) => {
                        let id = req.id.clone().unwrap_or_default();
                        ACTIVE.set(Some(flag.clone()));
                        let result = if flag.load(Ordering::Acquire) == CANCELLED {
                            None
                        } else {
                            handle_request(req)
                        };
                        ACTIVE.set(None);
                        let mut pending = registry.lock().unwrap();
                        if pending
                            .get(&id.to_string())
                            .is_some_and(|v| Arc::ptr_eq(v, &flag))
                        {
                            pending.remove(&id.to_string());
                        }
                        drop(pending);
                        if flag.load(Ordering::Acquire) == CANCELLED {
                            stats::emit_structured_log(
                                &json!({"event":"mcp_request_cancelled","request_id":id}),
                            );
                            Some(JsonRpcResponse {
                                jsonrpc: "2.0",
                                id,
                                result: None,
                                error: Some(JsonRpcError {
                                    code: -32800,
                                    message: "Request cancelled".into(),
                                    data: Some(json!({"code":"REQUEST_CANCELLED"})),
                                }),
                            })
                        } else {
                            result
                        }
                    }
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
        });
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let request = serde_json::from_str::<JsonRpcRequest>(&line);
            let flag = Arc::new(AtomicU8::new(RUNNING));
            if let Ok(req) = &request {
                if let Some(id) = &req.id {
                    live.lock().unwrap().insert(id.to_string(), flag.clone());
                } else {
                    if matches!(
                        req.method.as_str(),
                        "$/cancelRequest" | "notifications/cancelled"
                    ) && let Some(id) =
                        req.params.get("requestId").or_else(|| req.params.get("id"))
                        && let Some(active) = live.lock().unwrap().get(&id.to_string())
                    {
                        let _ = active.compare_exchange(
                            RUNNING,
                            CANCELLED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                    }
                    continue;
                }
            }
            if tx.send((request, flag)).is_err() {
                break;
            }
        }
        drop(tx);
        worker
            .join()
            .map_err(|_| io::Error::other("MCP worker terminated"))?
    });
    lsp::shutdown_all_sessions();
    result
}

fn handle_request(req: JsonRpcRequest) -> Option<JsonRpcResponse> {
    let id = req.id?;
    let (result, error) = match req.method.as_str() {
        "initialize" => {
            let client_ver = req
                .params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            let res = json!({
                "protocolVersion": match client_ver { "2025-03-26" | "2025-06-18" | "2025-11-25" => client_ver, _=> PROTOCOL_VERSION },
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
    let operation = json!({
        "type":"object","additionalProperties":false,"required":["op"],
        "properties":{
            "op":{"type":"string","enum":["replace_symbol","replace_body","replace_signature","insert_before","insert_after","insert_inside","delete_symbol","rename_symbol","ensure_import","remove_import","organize_imports","create_file","replace_lines"]},
            "symbol":{"type":"string","description":"Required for symbol operations. Use a qualified name and optional #ordinal."},
            "content":{"type":"string","description":"Required for replacements, insertions and create_file."},
            "expected_symbol_hash":{"type":"string"},
            "new_name":{"type":"string","description":"Required for rename_symbol."},
            "import":{"type":"string","description":"Required for ensure_import and remove_import. One declaration."},
            "scope":{"type":"string"},"preserve_leading":{"type":"boolean"},
            "position":{"type":"string","enum":["top","bottom"]},
            "start_line":{"type":"integer","minimum":1,"description":"Required for replace_lines."},
            "end_line":{"type":"integer","minimum":1,"description":"Required for replace_lines, inclusive."},
            "auto_indent":{"type":"boolean"}
        }
    });
    json!([
        {
            "name": "sympatch_outline",
            "description": "Parse a source file with Tree-sitter and return a compact symbol outline with qualified names, kinds, line ranges, signatures, file_hash, and per-symbol hashes. Supports optional filtering by query, kind, or max_depth.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to the source file (.rs, .ts, .tsx, .js, .jsx, .py, .go, .c, .h, .cpp, .hpp, .java, .cs, .sh, .rb, .php, .html, .css, .json, .toml, .yaml, .yml, .md)." },
                    "query": { "type": "string", "description": "Optional case-insensitive substring filter on qualified_name or signature." },
                    "kind": { "type": "string", "description": "Optional symbol kind filter (function, method, struct, enum, trait, impl, class, interface, type_alias, const, static, var, module, macro)." },
                    "max_depth": { "type": "integer", "minimum": 0, "description": "Optional nesting depth limit (0 = top-level only, 1 = top-level and direct members)." }
                }
            }
        },
        {
            "name": "sympatch_read",
            "description": "Read exact source code, line range, file_hash, and symbol_hash for one or more symbols (optionally sliced by start_line/end_line), or read a raw line range when symbols is omitted.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to the source file." },
                    "symbols": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Symbol queries (qualified name, unambiguous leaf name, or name#ordinal). Omit with start_line to read raw lines."
                    },
                    "include_leading": {
                        "type": "boolean",
                        "default": true,
                        "description": "Include contiguous leading doc comments, attributes, or decorators."
                    },
                    "start_line": { "type": "integer", "minimum": 1, "description": "Optional 1-indexed inclusive start line (slices symbol output or reads raw file lines when symbols is omitted)." },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Optional 1-indexed inclusive end line." }
                }
            }
        },
        {
            "name": "sympatch_patch",
            "description": "Apply structural AST symbol patch operations (or create_file / replace_lines) with automatic indentation/EOL matching, pre-write Tree-sitter syntax verification, and concurrent symbol-level CAS auto-merge.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "ops"],
                "properties": {
                    "path": { "type": "string" },
                    "ops": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Ordered list of patch operations (replace_symbol, replace_body, replace_signature, insert_before, insert_after, insert_inside, delete_symbol, rename_symbol, ensure_import, remove_import, organize_imports, create_file, replace_lines).",
                        "items": operation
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
                    "idempotency_key": {
                        "type": "string",
                        "description": "Optional idempotency key; retries with the same key return the cached receipt without duplicating side effects."
                    },
                    "dry_run": { "type": "boolean", "default": false },
                    "allow_syntax_errors": { "type": "boolean", "default": false },
                    "verify_compiler": { "type": "boolean", "default": false, "description": "Run differential compiler check (cargo check/tsc/go vet) before & after commit and automatically roll back on new compiler errors." }
                }
            }
        },
        {
            "name": "sympatch_batch",
            "description": "Atomically apply structural AST patches (including create_file and replace_lines) across multiple files with deadlock-free locking, durable WAL, in-memory validation, optional compiler verification, and rollback on failure.",
            "inputSchema": {
                "type": "object",
                "required": ["files"],
                "properties": {
                    "files": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type":"object","required":["path","ops"],"additionalProperties":false,
                            "properties":{"path":{"type":"string"},"ops":{"type":"array","minItems":1,"items":operation},
                                "base_file_hash":{"type":"string"},"base_symbol_hashes":{"type":"object","additionalProperties":{"type":"string"}},
                                "verify_compiler":{"type":"boolean"},"allow_syntax_errors":{"type":"boolean"},"dry_run":{"type":"boolean"}}}
                    },
                    "idempotency_key": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": false },
                    "allow_syntax_errors": { "type": "boolean", "default": false },
                    "verify_compiler": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_stats",
            "description": "Return measured telemetry counters (context bytes saved, syntax errors blocked, concurrent auto-merges, hook heals, and content-addressed AST cache metrics). Optionally reset counters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reset": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_undo",
            "description": "Atomically undo a recent sympatch_patch, sympatch_batch, sympatch_rename_project, or PreToolUse-guarded edit_file/write_file transaction with CAS hash and checksum verification, or list available undo history entries.",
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
            "name": "sympatch_redo",
            "description": "Atomically re-apply a previously undone transaction with CAS verification, or list available redo entries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "list": { "type": "boolean", "default": false },
                    "id": { "type": "string" },
                    "force": { "type": "boolean", "default": false },
                    "dry_run": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_recover",
            "description": "Inspect WAL journal for crashed or incomplete transactions and safely roll back partial writes or promote completed commits without overwriting external modifications.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "sympatch_refs",
            "description": "Find exact Tree-sitter AST identifier references in parallel across a file or directory (skipping comments and strings), or opt into semantic LSP resolution (semantic=true with line/column) via a pooled external language server.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "File or root directory to search." },
                    "identifier": { "type": "string", "description": "Exact identifier name to find (required when semantic=false)." },
                    "semantic": { "type": "boolean", "default": false, "description": "Use pooled external LSP server (fails explicitly with SEMANTIC_UNAVAILABLE if absent)." },
                    "file": { "type": "string", "description": "Target file path for semantic=true when path is the workspace root." },
                    "line": { "type": "integer", "minimum": 1, "description": "1-based line number (required when semantic=true)." },
                    "column": { "type": "integer", "minimum": 1, "description": "1-based column number (required when semantic=true)." },
                    "timeout_ms": { "type": "integer", "minimum": 100 },
                    "max_results": { "type": "integer", "minimum": 1, "default": 200 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "respect_gitignore": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "sympatch_rename_project",
            "description": "Atomically rename an exact Tree-sitter AST identifier across all matching files under a root directory, or perform an LSP-verified semantic rename (semantic=true with line/column) with WAL/CAS rollback and unified undo.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "new_name"],
                "properties": {
                    "path": { "type": "string", "description": "File or root directory to rename across." },
                    "identifier": { "type": "string", "description": "Exact current identifier name (required when semantic=false)." },
                    "new_name": { "type": "string", "description": "New valid identifier name." },
                    "semantic": { "type": "boolean", "default": false, "description": "Use pooled external LSP server textDocument/rename (fails explicitly with SEMANTIC_UNAVAILABLE if absent)." },
                    "file": { "type": "string", "description": "Target file path for semantic=true when path is the workspace root." },
                    "line": { "type": "integer", "minimum": 1, "description": "1-based line number (required when semantic=true)." },
                    "column": { "type": "integer", "minimum": 1, "description": "1-based column number (required when semantic=true)." },
                    "timeout_ms": { "type": "integer", "minimum": 100 },
                    "dry_run": { "type": "boolean", "default": false },
                    "allow_syntax_errors": { "type": "boolean", "default": false },
                    "max_files": { "type": "integer", "minimum": 1, "default": 200 },
                    "respect_gitignore": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "sympatch_diff",
            "description": "Compute a structural AST symbol, import, and differential syntax diagnostic diff between two files or inline source strings.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "before_path": { "type": "string", "description": "Path to baseline file." },
                    "after_path": { "type": "string", "description": "Path to modified file." },
                    "path": { "type": "string", "description": "Logical filename (for language detection) when diffing inline before_source and after_source." },
                    "before_source": { "type": "string" },
                    "after_source": { "type": "string" }
                }
            }
        },
        {
            "name": "sympatch_impact",
            "description": "Analyze structural reverse dependencies (definitions, enclosing callers, affected test files) or pack a byte/token-budgeted context bundle (target symbol + imports + caller signatures).",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "mode": { "type": "string", "enum": ["impact", "context"], "default": "impact" },
                    "path": { "type": "string", "description": "Workspace root directory." },
                    "identifier": { "type": "string", "description": "Identifier for impact analysis (mode=impact)." },
                    "file": { "type": "string", "description": "Target file path (mode=context)." },
                    "symbol": { "type": "string", "description": "Target symbol query (mode=context)." },
                    "max_hits": { "type": "integer", "minimum": 1 },
                    "max_bytes": { "type": "integer", "minimum": 1 },
                    "max_estimated_tokens": { "type": "integer", "minimum": 1 }
                }
            }
        },
        {
            "name": "sympatch_refactor",
            "description": "Safe structural refactorings and compiler checks: move_symbol (cross-file atomic move with WAL undo), organize_imports (dedup & sort), unused_imports (Tree-sitter structural AST report), and compiler_check (cargo check/tsc/go vet structured diagnostics).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["move_symbol", "organize_imports", "unused_imports", "compiler_check"] },
                    "path": { "type": "string", "description": "Target file or project root (organize_imports, unused_imports, compiler_check)." },
                    "from_path": { "type": "string", "description": "Source file for move_symbol." },
                    "to_path": { "type": "string", "description": "Destination file for move_symbol (created if absent)." },
                    "symbol": { "type": "string", "description": "Target symbol query for move_symbol." },
                    "dry_run": { "type": "boolean", "default": false },
                    "allow_syntax_errors": { "type": "boolean", "default": false },
                    "timeout_ms": { "type": "integer", "minimum": 100 }
                }
            }
        }
    ])
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatsArgs {
    #[serde(default)]
    reset: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
struct RecoverArgs {
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Deserialize)]
struct RefsArgs {
    path: PathBuf,
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    semantic: bool,
    #[serde(default)]
    file: Option<PathBuf>,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    column: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_true")]
    respect_gitignore: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefactorArgs {
    action: String,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    from_path: Option<PathBuf>,
    #[serde(default)]
    to_path: Option<PathBuf>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    allow_syntax_errors: bool,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct DiffArgs {
    #[serde(default)]
    before_path: Option<PathBuf>,
    #[serde(default)]
    after_path: Option<PathBuf>,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    before_source: Option<String>,
    #[serde(default)]
    after_source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ImpactArgs {
    #[serde(default)]
    mode: Option<String>,
    path: PathBuf,
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    file: Option<PathBuf>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    max_hits: Option<usize>,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    max_estimated_tokens: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameProjectArgs {
    #[serde(alias = "root")]
    path: PathBuf,
    #[serde(default)]
    identifier: Option<String>,
    new_name: String,
    #[serde(default)]
    semantic: bool,
    #[serde(default)]
    file: Option<PathBuf>,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    column: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    allow_syntax_errors: bool,
    #[serde(default)]
    max_files: Option<usize>,
    #[serde(default = "default_true")]
    respect_gitignore: bool,
}

#[derive(Debug, Deserialize)]
struct OutlineArgs {
    path: PathBuf,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    kind: Option<SymbolKind>,
    #[serde(default)]
    max_depth: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: PathBuf,
    #[serde(default)]
    symbols: Vec<String>,
    #[serde(default = "default_true")]
    include_leading: bool,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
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
    #[serde(default)]
    verify_compiler: bool,
    #[serde(default)]
    idempotency_key: Option<String>,
}

fn default_true() -> bool {
    true
}

fn handle_tool_call(params: &Value) -> std::result::Result<Value, JsonRpcError> {
    let started = Instant::now();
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
            let filter = OutlineFilter {
                query: args.query,
                kind: args.kind,
                max_depth: args.max_depth,
            };
            outline_file(&args.path).map(|o| {
                let filtered = filter_outline_symbols(&o, &filter);
                let compact_symbols: Vec<Value> = filtered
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
                    "total_symbols": o.symbols.len(),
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
            let raw_file_bytes = std::fs::metadata(&args.path).map(|m| m.len()).unwrap_or(0);
            if args.symbols.is_empty() {
                if let Some(start) = args.start_line {
                    read_lines_from_file(&args.path, start, args.end_line).map(|slice| {
                        let emitted = slice.source.len() as u64;
                        stats::record(|st| {
                            st.read_calls += 1;
                            st.read_raw_file_bytes += raw_file_bytes;
                            st.read_emitted_bytes += emitted;
                        });
                        serde_json::to_value(slice).unwrap()
                    })
                } else {
                    Err(SympatchError::InvalidOperation {
                        message: "provide at least one symbol in 'symbols' or specify 'start_line'"
                            .into(),
                    })
                }
            } else {
                match read_symbols_from_file(
                    &args.path,
                    &args.symbols,
                    args.include_leading,
                    args.start_line,
                    args.end_line,
                ) {
                    Err(e) => Err(e),
                    Ok(reads) => {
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
                verify_compiler: args.verify_compiler,
                idempotency_key: args.idempotency_key,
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
                before_write().and_then(|_| stats::reset_default_stats())
            } else {
                stats::load_default_report()
            };
            report.map(|r| {
                let mut val = serde_json::to_value(r).unwrap();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "cache".into(),
                        serde_json::to_value(cache::cache_metrics()).unwrap(),
                    );
                    obj.insert(
                        "latency_ms".into(),
                        serde_json::to_value(stats::latency_summary()).unwrap(),
                    );
                }
                val
            })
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
        "sympatch_redo" => {
            let args: UndoArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_redo: {e}"),
                data: None,
            })?;
            if args.list {
                history::list_redo_entries().map(|entries| json!({ "entries": entries }))
            } else {
                history::redo_transaction(args.id.as_deref(), args.force, args.dry_run)
                    .map(|r| serde_json::to_value(r).unwrap())
            }
        }
        "sympatch_recover" => {
            let args: RecoverArgs =
                serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                    code: -32602,
                    message: format!("invalid arguments for sympatch_recover: {e}"),
                    data: None,
                })?;
            history::recover_incomplete_transactions(args.dry_run)
                .map(|r| serde_json::to_value(r).unwrap())
        }
        "sympatch_refs" => {
            let args: RefsArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_refs: {e}"),
                data: None,
            })?;
            if args.semantic {
                let target_file = args.file.unwrap_or_else(|| args.path.clone());
                let root = if args.path.is_dir() {
                    args.path.clone()
                } else {
                    target_file
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."))
                };
                match (args.line, args.column) {
                    (Some(ln), Some(col)) => {
                        lsp::semantic_references(&root, &target_file, ln, col, args.timeout_ms)
                            .map(|r| r.page(args.offset, args.max_results))
                            .map(|r| serde_json::to_value(r).unwrap())
                    }
                    _ => Err(SympatchError::InvalidOperation {
                        message: "semantic=true requires 1-based 'line' and 'column'".into(),
                    }),
                }
            } else {
                match args.identifier {
                    Some(ident) => refs::find_references_paginated(
                        &args.path,
                        &ident,
                        args.max_results,
                        args.offset,
                        args.respect_gitignore,
                    )
                    .map(|r| serde_json::to_value(r).unwrap()),
                    None => Err(SympatchError::InvalidOperation {
                        message: "structural sympatch_refs requires 'identifier'".into(),
                    }),
                }
            }
        }
        "sympatch_rename_project" => {
            let args: RenameProjectArgs =
                serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                    code: -32602,
                    message: format!("invalid arguments for sympatch_rename_project: {e}"),
                    data: None,
                })?;
            if args.semantic {
                let target_file = args.file.unwrap_or_else(|| args.path.clone());
                let root = if args.path.is_dir() {
                    args.path.clone()
                } else {
                    target_file
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."))
                };
                match (args.line, args.column) {
                    (Some(ln), Some(col)) => {
                        let preview = lsp::semantic_rename_preview(
                            &root,
                            &target_file,
                            ln,
                            col,
                            &args.new_name,
                            args.timeout_ms,
                        );
                        preview
                            .and_then(|p| {
                                p.check_limit(args.max_files)?;
                                lsp::apply_semantic_rename_preview(
                                    &p,
                                    args.dry_run,
                                    args.allow_syntax_errors,
                                )
                            })
                            .map(|r| serde_json::to_value(r).unwrap())
                    }
                    _ => Err(SympatchError::InvalidOperation {
                        message: "semantic=true requires 1-based 'line' and 'column'".into(),
                    }),
                }
            } else {
                let ident = match args.identifier {
                    Some(i) => i,
                    None => {
                        return Ok(json!({
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string_pretty(&SympatchError::InvalidOperation {
                                    message: "structural sympatch_rename_project requires 'identifier'".into()
                                }.to_payload()).unwrap()
                            }],
                            "isError": true
                        }));
                    }
                };
                let res = refs::rename_project(&ProjectRenameRequest {
                    root: args.path,
                    identifier: ident,
                    new_name: args.new_name,
                    dry_run: args.dry_run,
                    allow_syntax_errors: args.allow_syntax_errors,
                    max_files: args.max_files,
                    respect_gitignore: args.respect_gitignore,
                });
                match &res {
                    Ok(r) => stats::record(|st| {
                        st.batch_calls += 1;
                        st.batch_files_modified += r.files_modified as u64;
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
        }
        "sympatch_diff" => {
            let args: DiffArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_diff: {e}"),
                data: None,
            })?;
            match (
                args.before_path,
                args.after_path,
                args.path,
                args.before_source,
                args.after_source,
            ) {
                (Some(bp), Some(ap), _, _, _) => {
                    diff::diff_files(&bp, &ap).map(|r| serde_json::to_value(r).unwrap())
                }
                (_, _, Some(p), Some(bs), Some(asrc)) => {
                    let lang =
                        Language::from_path(&p).ok_or_else(|| SympatchError::UnsupportedLanguage {
                            path: p.display().to_string(),
                        });
                    lang.and_then(|l| diff::diff_source(&bs, &asrc, l, &p.display().to_string()))
                        .map(|r| serde_json::to_value(r).unwrap())
                }
                _ => Err(SympatchError::InvalidOperation {
                    message:
                        "provide (before_path, after_path) or (path, before_source, after_source)"
                            .into(),
                }),
            }
        }
        "sympatch_impact" => {
            let args: ImpactArgs = serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                code: -32602,
                message: format!("invalid arguments for sympatch_impact: {e}"),
                data: None,
            })?;
            match args.mode.as_deref().unwrap_or("impact") {
                "context" => match (args.file, args.symbol) {
                    (Some(f), Some(s)) => impact::pack_context(
                        &args.path,
                        &f,
                        &s,
                        args.max_bytes,
                        args.max_estimated_tokens,
                    )
                    .map(|r| serde_json::to_value(r).unwrap()),
                    _ => Err(SympatchError::InvalidOperation {
                        message: "mode=context requires 'file' and 'symbol'".into(),
                    }),
                },
                _ => match args.identifier {
                    Some(ident) => impact::analyze_impact(&args.path, &ident, args.max_hits)
                        .map(|r| serde_json::to_value(r).unwrap()),
                    None => Err(SympatchError::InvalidOperation {
                        message: "mode=impact requires 'identifier'".into(),
                    }),
                },
            }
        }
        "sympatch_refactor" => {
            let args: RefactorArgs =
                serde_json::from_value(arguments).map_err(|e| JsonRpcError {
                    code: -32602,
                    message: format!("invalid arguments for sympatch_refactor: {e}"),
                    data: None,
                })?;
            match args.action.as_str() {
                "move_symbol" => match (args.from_path, args.to_path, args.symbol) {
                    (Some(from), Some(to), Some(sym)) => refactor::move_symbol(
                        &from,
                        &to,
                        &sym,
                        args.dry_run,
                        args.allow_syntax_errors,
                    )
                    .map(|r| serde_json::to_value(r).unwrap()),
                    _ => Err(SympatchError::InvalidOperation {
                        message: "action=move_symbol requires 'from_path', 'to_path', and 'symbol'"
                            .into(),
                    }),
                },
                "organize_imports" => match args.path {
                    Some(p) => patch_file(&FilePatchRequest {
                        path: p,
                        ops: vec![PatchOp::OrganizeImports],
                        dry_run: args.dry_run,
                        allow_syntax_errors: args.allow_syntax_errors,
                        ..Default::default()
                    })
                    .map(|r| serde_json::to_value(r).unwrap()),
                    None => Err(SympatchError::InvalidOperation {
                        message: "action=organize_imports requires 'path'".into(),
                    }),
                },
                "unused_imports" => match args.path {
                    Some(p) => refactor::detect_unused_imports(&p)
                        .map(|r| serde_json::to_value(r).unwrap()),
                    None => Err(SympatchError::InvalidOperation {
                        message: "action=unused_imports requires 'path'".into(),
                    }),
                },
                "compiler_check" => match args.path {
                    Some(p) => compiler::run_compiler_check(&p, args.timeout_ms)
                        .map(|r| serde_json::to_value(r).unwrap()),
                    None => Err(SympatchError::InvalidOperation {
                        message: "action=compiler_check requires 'path'".into(),
                    }),
                },
                other => Err(SympatchError::InvalidOperation {
                    message: format!(
                        "unknown sympatch_refactor action '{other}'; expected move_symbol, organize_imports, unused_imports, or compiler_check"
                    ),
                }),
            }
        }
        unknown => {
            return Err(JsonRpcError {
                code: -32601,
                message: format!("unknown tool: {unknown}"),
                data: None,
            });
        }
    };

    let elapsed_us = started.elapsed().as_micros() as u64;
    stats::record_latency_us(name, elapsed_us);
    stats::emit_structured_log(&json!({
        "event": "mcp_tool_call",
        "tool": name,
        "ok": outcome.is_ok(),
        "duration_ms": (elapsed_us as f64) / 1000.0
    }));

    match outcome {
        Ok(value) => Ok(json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string(&value).unwrap()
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
        assert_eq!(tools.len(), 13);

        let outline_text = responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let outline_json: Value = serde_json::from_str(outline_text).unwrap();
        assert_eq!(outline_json["symbols"].as_array().unwrap().len(), 2);

        assert_eq!(responses[3]["result"]["isError"], false);
        assert!(fs::read_to_string(&file).unwrap().contains("42"));
    }
}

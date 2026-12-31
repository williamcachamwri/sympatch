use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Result, SympatchError, diff_syntax_diagnostics};
use crate::hash;
use crate::history::{self, UndoFileSnapshot};
use crate::lang::{Language, check_syntax_errors, is_jsonc_path, is_yaml_template};
use crate::merge::{absolutize_path, atomic_write_file, with_path_locks};
use crate::patch::make_unified_diff;

pub const DEFAULT_LSP_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_LSP_IDLE_SECS: u64 = 120;
pub const MAX_POOLED_LSP_SESSIONS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspServerSpec {
    pub language: Language,
    pub command: String,
    pub args: Vec<String>,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticLocation {
    pub path: String,
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticRefsReport {
    pub resolution_mode: String,
    pub server: String,
    pub path: String,
    pub line: usize,
    pub column: usize,
    pub total_hits: usize,
    pub hits: Vec<SemanticLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticTextEdit {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub new_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticFileEdits {
    pub path: String,
    pub edits: Vec<SemanticTextEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticRenamePreview {
    pub resolution_mode: String,
    pub server: String,
    pub new_name: String,
    pub files: Vec<SemanticFileEdits>,
}

/// Discover whether an optional external Language Server binary is available for `lang`.
/// Supports explicit overrides via `SYMPATCH_LSP_CMD` (space-separated) or language-specific env vars.
pub fn discover_lsp_server(lang: Language) -> Option<LspServerSpec> {
    if let Ok(explicit) = std::env::var("SYMPATCH_LSP_CMD") {
        let parts: Vec<String> = explicit.split_whitespace().map(str::to_string).collect();
        if let Some((cmd, args)) = parts.split_first() {
            let resolved = find_in_path(cmd);
            return Some(LspServerSpec {
                language: lang,
                command: cmd.clone(),
                args: args.to_vec(),
                available: resolved.is_some(),
                resolved_path: resolved.map(|p| p.display().to_string()),
            });
        }
    }

    let (cmd, args): (&str, &[&str]) = match lang {
        Language::Rust => ("rust-analyzer", &[]),
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
            ("typescript-language-server", &["--stdio"])
        }
        Language::Python => ("pyright-langserver", &["--stdio"]),
        Language::Go => ("gopls", &[]),
        Language::C | Language::Cpp => ("clangd", &[]),
        _ => return None,
    };
    let resolved = find_in_path(cmd);
    Some(LspServerSpec {
        language: lang,
        command: cmd.into(),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        available: resolved.is_some(),
        resolved_path: resolved.map(|p| p.display().to_string()),
    })
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.is_file() {
        return Some(p.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path_var) {
        let direct = dir.join(program);
        if direct.is_file() {
            return Some(direct);
        }
        for ext in &exts {
            if !ext.is_empty() {
                let candidate = dir.join(format!("{program}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Convert a filesystem path to an RFC 8089 `file://` URI (handles Windows drive letters cleanly).
pub fn path_to_file_uri(path: &Path) -> String {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = canon.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let forward = stripped.replace('\\', "/");
    if forward.starts_with('/') {
        format!("file://{forward}")
    } else {
        format!("file:///{forward}")
    }
}

/// Convert a `file://` URI back into a local path string.
pub fn file_uri_to_path(uri: &str) -> String {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    let decoded = percent_decode(rest);
    if cfg!(windows) && decoded.starts_with('/') && decoded.as_bytes().get(2) == Some(&b':') {
        decoded[1..].replace('/', "\\")
    } else {
        decoded
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn lsp_language_id(lang: Language) -> &'static str {
    match lang {
        Language::Rust => "rust",
        Language::TypeScript => "typescript",
        Language::Tsx => "typescriptreact",
        Language::JavaScript => "javascript",
        Language::Jsx => "javascriptreact",
        Language::Python => "python",
        Language::Go => "go",
        Language::C => "c",
        Language::Cpp => "cpp",
        _ => lang.as_str(),
    }
}

/// Minimal, zero-dependency synchronous LSP stdio client with strict timeout,
/// document version tracking (`didOpen` / `didChange`), and orphan cleanup.
pub struct LspSession {
    child: Child,
    rx: mpsc::Receiver<Value>,
    next_id: i64,
    server_name: String,
    doc_versions: HashMap<String, i32>,
    last_used: Instant,
}

impl LspSession {
    pub fn spawn(cmd: &str, args: &[String], root: &Path, timeout_ms: u64) -> Result<Self> {
        let mut child = Command::new(cmd)
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| SympatchError::SemanticUnavailable {
                language: cmd.to_string(),
                reason: format!("failed to spawn LSP server '{cmd}': {e}"),
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SympatchError::SemanticUnavailable {
                language: cmd.to_string(),
                reason: "LSP stdout pipe unavailable".into(),
            })?;
        let (tx, rx) = mpsc::channel::<Value>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_lsp_frame(&mut reader) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });

        let mut session = Self {
            child,
            rx,
            next_id: 1,
            server_name: cmd.to_string(),
            doc_versions: HashMap::new(),
            last_used: Instant::now(),
        };

        let root_uri = path_to_file_uri(root);
        let _init = session.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "textDocument": {
                        "references": {},
                        "definition": {},
                        "rename": { "prepareSupport": false }
                    }
                }
            }),
            timeout_ms,
        )?;
        session.notify("initialized", json!({}))?;
        Ok(session)
    }

    fn send_json(&mut self, value: &Value) -> Result<()> {
        let body = serde_json::to_vec(value).map_err(|e| SympatchError::InvalidOperation {
            message: format!("failed to encode LSP message: {e}"),
        })?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let stdin = self.child.stdin.as_mut().ok_or_else(|| SympatchError::Io {
            path: self.server_name.clone(),
            source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "LSP stdin closed"),
        })?;
        stdin
            .write_all(header.as_bytes())
            .map_err(|source| SympatchError::Io {
                path: self.server_name.clone(),
                source,
            })?;
        stdin.write_all(&body).map_err(|source| SympatchError::Io {
            path: self.server_name.clone(),
            source,
        })?;
        stdin.flush().map_err(|source| SympatchError::Io {
            path: self.server_name.clone(),
            source,
        })
    }

    pub fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
    }

    pub fn request(&mut self, method: &str, params: Value, timeout_ms: u64) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(SympatchError::Timeout {
                    operation: format!("lsp:{method}"),
                    timeout_ms,
                });
            }
            let wait = deadline - now;
            match self.rx.recv_timeout(wait) {
                Ok(msg) => {
                    if msg.get("id").and_then(Value::as_i64) == Some(id) {
                        if let Some(err) = msg.get("error") {
                            return Err(SympatchError::InvalidOperation {
                                message: format!("LSP {method} error: {err}"),
                            });
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                    // Ignore server notifications / unrelated server->client requests while waiting.
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(SympatchError::Timeout {
                        operation: format!("lsp:{method}"),
                        timeout_ms,
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(SympatchError::SemanticUnavailable {
                        language: self.server_name.clone(),
                        reason: format!("LSP server closed stdout before answering '{method}'"),
                    });
                }
            }
        }
    }

    pub fn open_document(&mut self, path: &Path, lang: Language) -> Result<String> {
        let text = std::fs::read_to_string(path).map_err(|source| SympatchError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let uri = path_to_file_uri(path);
        self.last_used = Instant::now();
        if let Some(ver) = self.doc_versions.get_mut(&uri) {
            *ver += 1;
            let next_ver = *ver;
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "version": next_ver
                    },
                    "contentChanges": [{ "text": text }]
                }),
            )?;
        } else {
            self.doc_versions.insert(uri.clone(), 1);
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": lsp_language_id(lang),
                        "version": 1,
                        "text": text
                    }
                }),
            )?;
        }
        Ok(uri)
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn references(
        &mut self,
        file: &Path,
        lang: Language,
        line_1based: usize,
        col_1based: usize,
        timeout_ms: u64,
    ) -> Result<SemanticRefsReport> {
        let uri = self.open_document(file, lang)?;
        let res = self.request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": line_1based.saturating_sub(1),
                    "character": col_1based.saturating_sub(1)
                },
                "context": { "includeDeclaration": true }
            }),
            timeout_ms,
        )?;

        let mut hits = Vec::new();
        if let Some(arr) = res.as_array() {
            for loc in arr {
                if let (Some(u), Some(range)) =
                    (loc.get("uri").and_then(Value::as_str), loc.get("range"))
                {
                    let s = range.get("start");
                    let e = range.get("end");
                    hits.push(SemanticLocation {
                        path: file_uri_to_path(u),
                        line: s
                            .and_then(|v| v.get("line"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize
                            + 1,
                        column: s
                            .and_then(|v| v.get("character"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize
                            + 1,
                        end_line: e
                            .and_then(|v| v.get("line"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize
                            + 1,
                        end_column: e
                            .and_then(|v| v.get("character"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize
                            + 1,
                    });
                }
            }
        }
        hits.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.column.cmp(&b.column))
        });

        Ok(SemanticRefsReport {
            resolution_mode: "lsp_semantic".into(),
            server: self.server_name.clone(),
            path: file.display().to_string(),
            line: line_1based,
            column: col_1based,
            total_hits: hits.len(),
            hits,
        })
    }

    pub fn rename_preview(
        &mut self,
        file: &Path,
        lang: Language,
        line_1based: usize,
        col_1based: usize,
        new_name: &str,
        timeout_ms: u64,
    ) -> Result<SemanticRenamePreview> {
        let uri = self.open_document(file, lang)?;
        let res = self.request(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": line_1based.saturating_sub(1),
                    "character": col_1based.saturating_sub(1)
                },
                "newName": new_name
            }),
            timeout_ms,
        )?;

        let mut files = Vec::new();
        if let Some(changes) = res.get("changes").and_then(Value::as_object) {
            for (u, edit_arr) in changes {
                files.push(parse_file_edits(u, edit_arr));
            }
        } else if let Some(doc_changes) = res.get("documentChanges").and_then(Value::as_array) {
            for dc in doc_changes {
                if let (Some(u), Some(edits)) = (
                    dc.get("textDocument")
                        .and_then(|td| td.get("uri"))
                        .and_then(Value::as_str),
                    dc.get("edits"),
                ) {
                    files.push(parse_file_edits(u, edits));
                }
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));

        Ok(SemanticRenamePreview {
            resolution_mode: "lsp_semantic".into(),
            server: self.server_name.clone(),
            new_name: new_name.to_string(),
            files,
        })
    }
}

impl Drop for LspSession {
    fn drop(&mut self) {
        let _ = self.notify("exit", Value::Null);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_file_edits(uri: &str, edit_arr: &Value) -> SemanticFileEdits {
    let mut edits = Vec::new();
    if let Some(arr) = edit_arr.as_array() {
        for e in arr {
            let range = e.get("range");
            let s = range.and_then(|r| r.get("start"));
            let en = range.and_then(|r| r.get("end"));
            let new_text = e
                .get("newText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            edits.push(SemanticTextEdit {
                start_line: s
                    .and_then(|v| v.get("line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize
                    + 1,
                start_column: s
                    .and_then(|v| v.get("character"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize
                    + 1,
                end_line: en
                    .and_then(|v| v.get("line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize
                    + 1,
                end_column: en
                    .and_then(|v| v.get("character"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize
                    + 1,
                new_text,
            });
        }
    }
    SemanticFileEdits {
        path: file_uri_to_path(uri),
        edits,
    }
}

fn read_lsp_frame<R: BufRead>(reader: &mut R) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            content_length = rest.trim().parse::<usize>().ok();
        }
    }
    let len = content_length.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing Content-Length header",
        )
    })?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticRenameApplyResult {
    pub resolution_mode: String,
    pub server: String,
    pub new_name: String,
    pub dry_run: bool,
    pub files_modified: usize,
    pub total_edits: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_id: Option<String>,
    pub diffs: Vec<(String, String)>,
}

type LspPoolKey = (PathBuf, Language, String, Vec<String>);

fn lsp_pool() -> &'static Mutex<HashMap<LspPoolKey, LspSession>> {
    static POOL: OnceLock<Mutex<HashMap<LspPoolKey, LspSession>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn idle_timeout() -> Duration {
    let secs = std::env::var("SYMPATCH_LSP_IDLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_LSP_IDLE_SECS)
        .clamp(5, 3600);
    Duration::from_secs(secs)
}

/// Evict any idle or exited LSP sessions from the shared lazy pool.
pub fn evict_idle_sessions() -> usize {
    let ttl = idle_timeout();
    let now = Instant::now();
    let mut pool = lsp_pool().lock().unwrap_or_else(|e| e.into_inner());
    let before = pool.len();
    pool.retain(|_, sess| sess.is_alive() && now.duration_since(sess.last_used) < ttl);
    before.saturating_sub(pool.len())
}

/// Shut down all pooled LSP servers cleanly (called on MCP EOF to prevent orphan processes).
pub fn shutdown_all_sessions() {
    let mut pool = lsp_pool().lock().unwrap_or_else(|e| e.into_inner());
    pool.clear();
}

/// Execute `f` with a lazily initialized, reusable LSP session for `(root, lang)`.
pub fn with_pooled_session<T>(
    root: &Path,
    lang: Language,
    timeout_ms: u64,
    f: impl FnOnce(&mut LspSession) -> Result<T>,
) -> Result<T> {
    let spec = discover_lsp_server(lang).ok_or_else(|| SympatchError::SemanticUnavailable {
        language: lang.as_str().into(),
        reason: "no LSP server mapping defined for this language".into(),
    })?;
    if !spec.available {
        return Err(SympatchError::SemanticUnavailable {
            language: lang.as_str().into(),
            reason: format!("LSP binary '{}' not found on PATH", spec.command),
        });
    }
    let cmd_str = spec
        .resolved_path
        .as_deref()
        .unwrap_or(&spec.command)
        .to_string();
    let key: LspPoolKey = (
        absolutize_path(root),
        lang,
        cmd_str.clone(),
        spec.args.clone(),
    );
    let mut pool = lsp_pool().lock().unwrap_or_else(|e| e.into_inner());
    let ttl = idle_timeout();
    let now = Instant::now();
    pool.retain(|_, s| s.is_alive() && now.duration_since(s.last_used) < ttl);

    if !pool.contains_key(&key) {
        if pool.len() >= MAX_POOLED_LSP_SESSIONS
            && let Some(oldest_key) = pool
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone())
        {
            pool.remove(&oldest_key);
        }
        let session = LspSession::spawn(&cmd_str, &spec.args, root, timeout_ms)?;
        pool.insert(key.clone(), session);
    }

    let sess = pool.get_mut(&key).unwrap();
    sess.last_used = Instant::now();
    let res = f(sess);
    if res.is_err() && !sess.is_alive() {
        pool.remove(&key);
    }
    res
}

/// High-level semantic references helper backed by the shared lazy LSP pool.
/// Returns `SemanticUnavailable` if no backend is installed (never fakes semantic results).
pub fn semantic_references(
    root: &Path,
    file: &Path,
    line_1based: usize,
    col_1based: usize,
    timeout_ms: Option<u64>,
) -> Result<SemanticRefsReport> {
    let lang = Language::from_path(file).ok_or_else(|| SympatchError::UnsupportedLanguage {
        path: file.display().to_string(),
    })?;
    let timeout = timeout_ms.unwrap_or(DEFAULT_LSP_TIMEOUT_MS);
    with_pooled_session(root, lang, timeout, |sess| {
        sess.references(file, lang, line_1based, col_1based, timeout)
    })
}

/// High-level semantic rename preview backed by the shared lazy LSP pool.
pub fn semantic_rename_preview(
    root: &Path,
    file: &Path,
    line_1based: usize,
    col_1based: usize,
    new_name: &str,
    timeout_ms: Option<u64>,
) -> Result<SemanticRenamePreview> {
    let lang = Language::from_path(file).ok_or_else(|| SympatchError::UnsupportedLanguage {
        path: file.display().to_string(),
    })?;
    let timeout = timeout_ms.unwrap_or(DEFAULT_LSP_TIMEOUT_MS);
    with_pooled_session(root, lang, timeout, |sess| {
        sess.rename_preview(file, lang, line_1based, col_1based, new_name, timeout)
    })
}

/// Atomically apply an LSP `SemanticRenamePreview` WorkspaceEdit across disk with canonical
/// locking, differential syntax checks, durable WAL journaling, rollback, and one unified undo_id.
pub fn apply_semantic_rename_preview(
    preview: &SemanticRenamePreview,
    dry_run: bool,
    allow_syntax_errors: bool,
) -> Result<SemanticRenameApplyResult> {
    if preview.files.is_empty() {
        return Ok(SemanticRenameApplyResult {
            resolution_mode: preview.resolution_mode.clone(),
            server: preview.server.clone(),
            new_name: preview.new_name.clone(),
            dry_run,
            files_modified: 0,
            total_edits: 0,
            undo_id: None,
            diffs: Vec::new(),
        });
    }

    let paths: Vec<PathBuf> = preview
        .files
        .iter()
        .map(|f| PathBuf::from(&f.path))
        .collect();
    with_path_locks(&paths, || {
        struct Planned {
            path: PathBuf,
            original: String,
            patched: String,
            before_hash: String,
            after_hash: String,
            diff: String,
            edit_count: usize,
        }

        let mut plans = Vec::with_capacity(preview.files.len());
        for fe in &preview.files {
            let p = PathBuf::from(&fe.path);
            let original = std::fs::read_to_string(&p).map_err(|source| SympatchError::Io {
                path: fe.path.clone(),
                source,
            })?;
            let patched = apply_line_col_edits(&original, &fe.edits)?;
            if let Some(lang) = Language::from_path(&p) {
                let skip = (lang == Language::Json && is_jsonc_path(&fe.path))
                    || (lang == Language::Yaml && is_yaml_template(&patched));
                if !allow_syntax_errors && !skip {
                    let after_err = check_syntax_errors(&patched, lang, &fe.path)?;
                    if !after_err.is_empty() {
                        let before_err = check_syntax_errors(&original, lang, &fe.path)?;
                        let diff = diff_syntax_diagnostics(&before_err, &after_err);
                        if !diff.introduced.is_empty() {
                            return Err(SympatchError::SyntaxErrorIntroduced {
                                path: fe.path.clone(),
                                errors: diff.introduced,
                            });
                        }
                    }
                }
            }
            let before_hash = hash::file_hash(&original);
            let after_hash = hash::file_hash(&patched);
            let diff = make_unified_diff(&original, &patched, &fe.path);
            plans.push(Planned {
                path: p,
                original,
                patched,
                before_hash,
                after_hash,
                diff,
                edit_count: fe.edits.len(),
            });
        }

        let mut undo_id = None;
        if !dry_run {
            let snaps: Vec<UndoFileSnapshot> = plans
                .iter()
                .map(|pl| UndoFileSnapshot {
                    path: absolutize_path(&pl.path),
                    before_hash: pl.before_hash.clone(),
                    after_hash: pl.after_hash.clone(),
                    before_content: pl.original.clone(),
                    after_content: Some(pl.patched.clone()),
                    existed_before: true,
                })
                .collect();
            let wal_tx = history::begin_wal_transaction(snaps, None);
            let mut written: Vec<usize> = Vec::new();
            for (idx, pl) in plans.iter().enumerate() {
                if let Err(err) = atomic_write_file(&pl.path, &pl.patched) {
                    let mut rolled_back = Vec::new();
                    let mut failed_paths = Vec::new();
                    for &prev in written.iter().rev() {
                        match atomic_write_file(&plans[prev].path, &plans[prev].original) {
                            Ok(()) => rolled_back.push(plans[prev].path.display().to_string()),
                            Err(_) => failed_paths.push(plans[prev].path.display().to_string()),
                        }
                    }
                    let ok = failed_paths.is_empty();
                    let tx_label = wal_tx.clone().unwrap_or_else(|| "<no-wal>".into());
                    if let Some(ref tx_id) = wal_tx {
                        history::abort_wal_transaction(tx_id, ok);
                    }
                    if !ok {
                        return Err(SympatchError::RollbackFailed {
                            tx_id: tx_label,
                            rolled_back,
                            failed_paths,
                            reason: format!("semantic rename failed ({err}) and rollback failed"),
                        });
                    }
                    return Err(err);
                }
                written.push(idx);
            }
            undo_id = wal_tx.and_then(|tx| history::commit_wal_transaction(&tx));
        }

        let total_edits = plans.iter().map(|p| p.edit_count).sum();
        let files_modified = if dry_run { 0 } else { plans.len() };
        let diffs = plans
            .into_iter()
            .map(|p| (p.path.display().to_string(), p.diff))
            .collect();
        Ok(SemanticRenameApplyResult {
            resolution_mode: preview.resolution_mode.clone(),
            server: preview.server.clone(),
            new_name: preview.new_name.clone(),
            dry_run,
            files_modified,
            total_edits,
            undo_id,
            diffs,
        })
    })
}

fn line_col_to_byte(source: &str, line_1based: usize, col_1based: usize) -> usize {
    let target_line = line_1based.saturating_sub(1);
    let target_col = col_1based.saturating_sub(1);
    let mut cur_line = 0usize;
    let mut line_start = 0usize;
    for (idx, b) in source.bytes().enumerate() {
        if cur_line == target_line {
            line_start = idx;
            break;
        }
        if b == b'\n' {
            cur_line += 1;
            line_start = idx + 1;
        }
    }
    let rest = &source[line_start..];
    let mut off = 0usize;
    let mut utf16_seen = 0usize;
    for ch in rest.chars() {
        if utf16_seen >= target_col || ch == '\n' {
            break;
        }
        off += ch.len_utf8();
        utf16_seen += ch.len_utf16();
    }
    (line_start + off).min(source.len())
}

fn apply_line_col_edits(source: &str, edits: &[SemanticTextEdit]) -> Result<String> {
    let mut byte_edits: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let s = line_col_to_byte(source, e.start_line, e.start_column);
            let en = line_col_to_byte(source, e.end_line, e.end_column);
            (s, en.max(s), e.new_text.as_str())
        })
        .collect();
    byte_edits.sort_by_key(|(s, _, _)| std::cmp::Reverse(*s));
    let mut out = source.to_string();
    for (s, en, rep) in byte_edits {
        out.replace_range(s..en, rep);
    }
    Ok(out)
}

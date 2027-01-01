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
use crate::history::UndoFileSnapshot;
use crate::lang::{Language, check_syntax_errors, is_jsonc_path, is_yaml_template};
use crate::merge::{absolutize_path, with_path_locks};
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
    pub offset: usize,
    pub truncated: bool,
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
    pub before_hash: String,
    pub path: String,
    pub edits: Vec<SemanticTextEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticRenamePreview {
    pub root: PathBuf,
    pub original_name: String,
    pub document: PathBuf,
    pub document_hash: String,
    pub resolution_mode: String,
    pub server: String,
    pub new_name: String,
    pub files: Vec<SemanticFileEdits>,
}

impl SemanticRefsReport {
    pub fn page(mut self, offset: usize, limit: Option<usize>) -> Self {
        self.offset = offset;
        self.hits = self
            .hits
            .into_iter()
            .skip(offset)
            .take(limit.unwrap_or(200).max(1))
            .collect();
        self.truncated = offset.saturating_add(self.hits.len()) < self.total_hits;
        self
    }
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
    let canon = absolutize_path(path);
    let s = canon.to_string_lossy();
    let mut path = s.into_owned();
    if cfg!(windows) {
        path = path
            .strip_prefix(r"\\?\")
            .unwrap_or(&path)
            .replace('\\', "/");
    }
    let mut uri = if path.starts_with('/') {
        String::from("file://")
    } else {
        String::from("file:///")
    };
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/:-._~".contains(&b) {
            uri.push(b as char)
        } else {
            use std::fmt::Write;
            write!(uri, "%{b:02X}").unwrap();
        }
    }
    uri
}

pub fn file_uri_to_path(uri: &str) -> String {
    local_file(uri).unwrap_or_default()
}

fn local_file(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    if !rest.starts_with('/') || rest.starts_with("//") || rest.contains(['?', '#']) {
        return None;
    }
    let mut bytes = rest.as_bytes().iter().copied();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            let high = (bytes.next()? as char).to_digit(16)?;
            let low = (bytes.next()? as char).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            b
        });
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.contains('\0') {
        return None;
    }
    if cfg!(windows) {
        if decoded.as_bytes().get(2..4) != Some(b":/") {
            return None;
        }
        Some(decoded[1..].replace('/', "\\"))
    } else {
        Some(decoded)
    }
}

fn invalid_edit() -> SympatchError {
    SympatchError::InvalidOperation {
        message:
            "Unsupported, stale or malformed LSP workspace edit. Refresh the document and retry."
                .into(),
    }
}

fn validate_path(path: &Path, root: &Path) -> Result<PathBuf> {
    crate::merge::check_target(path)?;
    let key = crate::merge::path_key(path);
    if !key.starts_with(crate::merge::path_key(root)) || !path.is_file() {
        return Err(invalid_edit());
    }
    Ok(key)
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
    root: PathBuf,
    doc_hashes: HashMap<String, String>,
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
            root: absolutize_path(root),
            doc_hashes: HashMap::new(),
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
                    if msg.get("method").is_some() {
                        if let Some(server_id) = msg.get("id") {
                            self.send_json(&json!({"jsonrpc":"2.0","id":server_id,"error":{"code":-32601,"message":"Client method not supported"}}))?;
                        }
                        continue;
                    }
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
        self.send_document(path, lang).map(|(uri, _)| uri)
    }

    fn send_document(&mut self, path: &Path, lang: Language) -> Result<(String, String)> {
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
        self.doc_hashes.insert(uri.clone(), hash::file_hash(&text));
        Ok((uri, text))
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
            offset: 0,
            truncated: false,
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
        validate_path(file, &self.root)?;
        let (uri, text) = self.send_document(file, lang)?;
        let pos = line_col_to_byte(&text, line_1based, col_1based)?;
        let ident = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
        let start = text[..pos].trim_end_matches(ident).len();
        let name = &text[start..text.len() - text[pos..].trim_start_matches(ident).len()];
        if name.is_empty() || new_name.is_empty() {
            return Err(invalid_edit());
        }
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
        let mut seen = std::collections::HashSet::new();
        let mut add = |uri: &str, edits: &Value, version: &Value| -> Result<()> {
            let path = local_file(uri).ok_or_else(invalid_edit)?;
            let p = Path::new(&path);
            let key = validate_path(p, &self.root)?;
            if !seen.insert(key) {
                return Err(invalid_edit());
            }
            let canonical_uri = path_to_file_uri(p);
            if !version.is_null()
                && (version.as_i64().is_none()
                    || version.as_i64()
                        != self
                            .doc_versions
                            .get(&canonical_uri)
                            .copied()
                            .map(i64::from))
            {
                return Err(invalid_edit());
            }
            let source = std::fs::read_to_string(p).map_err(|_| invalid_edit())?;
            let before_hash = hash::file_hash(&source);
            if self
                .doc_hashes
                .get(&canonical_uri)
                .is_some_and(|h| h != &before_hash)
            {
                return Err(invalid_edit());
            }
            let edits = parse_file_edits(edits)?;
            apply_line_col_edits(&source, &edits, name)?;
            files.push(SemanticFileEdits {
                path,
                before_hash,
                edits,
            });
            Ok(())
        };
        match (res.get("changes"), res.get("documentChanges")) {
            (Some(Value::Object(changes)), None) => {
                for (uri, edits) in changes {
                    add(uri, edits, &Value::Null)?;
                }
            }
            (None, Some(Value::Array(changes))) => {
                for dc in changes {
                    let doc = &dc["textDocument"];
                    add(
                        doc["uri"].as_str().ok_or_else(invalid_edit)?,
                        &dc["edits"],
                        &doc["version"],
                    )?;
                }
            }
            (None, None) if res.is_null() || res == json!({}) => {}
            _ => return Err(invalid_edit()),
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(SemanticRenamePreview {
            root: self.root.clone(),
            document: absolutize_path(file),
            document_hash: hash::file_hash(&text),
            original_name: name.into(),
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

fn parse_file_edits(value: &Value) -> Result<Vec<SemanticTextEdit>> {
    let coord = |v: &Value| {
        v.as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|n| n.checked_add(1))
            .ok_or_else(invalid_edit)
    };
    value
        .as_array()
        .ok_or_else(invalid_edit)?
        .iter()
        .map(|e| {
            let start = &e["range"]["start"];
            let end = &e["range"]["end"];
            Ok(SemanticTextEdit {
                start_line: coord(&start["line"])?,
                start_column: coord(&start["character"])?,
                end_line: coord(&end["line"])?,
                end_column: coord(&end["character"])?,
                new_text: e["newText"].as_str().ok_or_else(invalid_edit)?.into(),
            })
        })
        .collect()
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

impl SemanticRenamePreview {
    pub fn check_limit(&self, max_files: Option<usize>) -> Result<()> {
        let limit = max_files.unwrap_or(200);
        if limit == 0 || self.files.len() > limit {
            return Err(SympatchError::InvalidOperation {
                message: format!("LSP rename exceeds max_files={limit}"),
            });
        }
        Ok(())
    }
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

    let mut paths: Vec<PathBuf> = preview
        .files
        .iter()
        .map(|f| PathBuf::from(&f.path))
        .collect();
    paths.push(preview.document.clone());
    with_path_locks(&paths, || {
        validate_path(&preview.document, &preview.root)?;
        if hash::file_hash(&std::fs::read_to_string(&preview.document).map_err(|_| invalid_edit())?)
            != preview.document_hash
        {
            return Err(invalid_edit());
        }
        let mut seen = std::collections::HashSet::new();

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
            if hash::file_hash(&original) != fe.before_hash
                || !seen.insert(validate_path(&p, &preview.root)?)
            {
                return Err(invalid_edit());
            }
            let patched = apply_line_col_edits(&original, &fe.edits, &preview.original_name)?;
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
            undo_id = crate::merge::commit_changes(snaps, None, false)?;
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

fn line_col_to_byte(source: &str, line: usize, column: usize) -> Result<usize> {
    let line = source
        .split('\n')
        .nth(line.checked_sub(1).ok_or_else(invalid_edit)?)
        .ok_or_else(invalid_edit)?
        .trim_end_matches('\r');
    let mut offset = line.as_ptr() as usize - source.as_ptr() as usize;
    let mut col = 1;
    for c in line.chars() {
        if col >= column {
            break;
        }
        col += c.len_utf16();
        offset += c.len_utf8();
    }
    (col == column).then_some(offset).ok_or_else(invalid_edit)
}

fn apply_line_col_edits(
    source: &str,
    edits: &[SemanticTextEdit],
    expected: &str,
) -> Result<String> {
    let mut spans = Vec::new();
    for edit in edits {
        let start = line_col_to_byte(source, edit.start_line, edit.start_column)?;
        let end = line_col_to_byte(source, edit.end_line, edit.end_column)?;
        if start >= end || source.get(start..end) != Some(expected) {
            return Err(invalid_edit());
        }
        spans.push((start, end, &edit.new_text));
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    for (start, end, text) in spans {
        if start < last {
            return Err(invalid_edit());
        }
        out.push_str(&source[last..start]);
        out.push_str(text);
        last = end;
    }
    out.push_str(&source[last..]);
    Ok(out)
}

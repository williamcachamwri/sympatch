use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Result, SympatchError};
use crate::lang::Language;

pub const DEFAULT_LSP_TIMEOUT_MS: u64 = 15_000;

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

/// Minimal, zero-dependency synchronous LSP stdio client with strict timeout & orphan cleanup.
pub struct LspSession {
    child: Child,
    rx: mpsc::Receiver<Value>,
    next_id: i64,
    server_name: String,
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
        Ok(uri)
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

/// High-level semantic references helper that lazily launches the configured LSP backend.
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
    let cmd = spec.resolved_path.as_deref().unwrap_or(&spec.command);
    let timeout = timeout_ms.unwrap_or(DEFAULT_LSP_TIMEOUT_MS);
    let mut session = LspSession::spawn(cmd, &spec.args, root, timeout)?;
    session.references(file, lang, line_1based, col_1based, timeout)
}

/// High-level semantic rename preview via optional LSP backend.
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
    let cmd = spec.resolved_path.as_deref().unwrap_or(&spec.command);
    let timeout = timeout_ms.unwrap_or(DEFAULT_LSP_TIMEOUT_MS);
    let mut session = LspSession::spawn(cmd, &spec.args, root, timeout)?;
    session.rename_preview(file, lang, line_1based, col_1based, new_name, timeout)
}

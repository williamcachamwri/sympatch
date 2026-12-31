use std::fs;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

use sympatch::diff::diff_source;
use sympatch::error::{SympatchError, SyntaxErrorInfo};
use sympatch::lang::Language;
use sympatch::lsp::{LspSession, file_uri_to_path, path_to_file_uri, semantic_references};

#[test]
fn lsp_uri_roundtrip_and_unavailable_backend_returns_explicit_error() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("sample.rs");
    fs::write(&file, "pub fn main() {}\n").unwrap();

    let uri = path_to_file_uri(&file);
    assert!(uri.starts_with("file://"));
    let back = file_uri_to_path(&uri);
    assert!(
        back.to_ascii_lowercase().ends_with("sample.rs"),
        "uri roundtrip mismatch: {uri} -> {back}"
    );

    // Markdown has no LSP server mapping -> MUST return SemanticUnavailable (never silently fake!).
    let md = dir.path().join("README.md");
    fs::write(&md, "# Hello\n").unwrap();
    let err = semantic_references(dir.path(), &md, 1, 1, Some(1000)).unwrap_err();
    assert!(matches!(err, SympatchError::SemanticUnavailable { .. }));
    let payload = err.to_payload();
    assert_eq!(payload.code, "SEMANTIC_UNAVAILABLE");
    assert!(!payload.retryable);
    assert!(payload.recovery_hint.is_some());
}

#[test]
fn lsp_stdio_protocol_session_handles_initialize_references_rename_and_cleanup() {
    // Only run if python is present on PATH (available on Windows dev box and GitHub Ubuntu/macOS/Windows runners).
    let py_cmd = if Command::new("python").arg("--version").output().is_ok() {
        "python"
    } else if Command::new("python3").arg("--version").output().is_ok() {
        "python3"
    } else {
        return;
    };

    let dir = TempDir::new().unwrap();
    let target_rs = dir.path().join("svc.rs");
    fs::write(
        &target_rs,
        "pub struct A;\nimpl A {\n    pub fn run(&self) {}\n}\npub struct B;\nimpl B {\n    pub fn run(&self) {}\n}\n",
    )
    .unwrap();

    // Real stdio LSP server script implementing JSON-RPC 2.0 Content-Length framing.
    let server_py = dir.path().join("mock_lsp.py");
    fs::write(
        &server_py,
        r#"import sys, json

def read_msg():
    content_len = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode('utf-8').strip()
        if s == '':
            break
        if s.lower().startswith('content-length:'):
            content_len = int(s.split(':', 1)[1].strip())
    if content_len is None:
        return None
    body = sys.stdin.buffer.read(content_len)
    return json.loads(body.decode('utf-8'))

def send_msg(obj):
    data = json.dumps(obj).encode('utf-8')
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode('ascii') + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get('method')
    req_id = msg.get('id')
    if method == 'initialize':
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"referencesProvider": True, "renameProvider": True}}})
    elif method == 'textDocument/references':
        uri = msg['params']['textDocument']['uri']
        # Returns ONLY A::run (line 2), distinguishing it from unrelated B::run (line 6)!
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": [
            {"uri": uri, "range": {"start": {"line": 2, "character": 11}, "end": {"line": 2, "character": 14}}}
        ]})
    elif method == 'textDocument/rename':
        uri = msg['params']['textDocument']['uri']
        new_name = msg['params']['newName']
        send_msg({"jsonrpc": "2.0", "id": req_id, "result": {
            "changes": {
                uri: [{"range": {"start": {"line": 2, "character": 11}, "end": {"line": 2, "character": 14}}, "newText": new_name}]
            }
        }})
    elif method == 'exit':
        break
"#,
    )
    .unwrap();

    let mut session = LspSession::spawn(
        py_cmd,
        &[server_py.to_string_lossy().to_string()],
        dir.path(),
        5000,
    )
    .unwrap();

    let refs = session
        .references(&target_rs, Language::Rust, 3, 12, 5000)
        .unwrap();
    assert_eq!(refs.resolution_mode, "lsp_semantic");
    assert_eq!(refs.total_hits, 1);
    assert_eq!(refs.hits[0].line, 3);
    assert_eq!(refs.hits[0].column, 12);

    let rename = session
        .rename_preview(&target_rs, Language::Rust, 3, 12, "execute", 5000)
        .unwrap();
    assert_eq!(rename.resolution_mode, "lsp_semantic");
    assert_eq!(rename.files.len(), 1);
    assert_eq!(rename.files[0].edits[0].new_text, "execute");
    assert_eq!(rename.files[0].edits[0].start_line, 3);
}

#[test]
fn golden_error_and_diff_json_contracts_are_stable() {
    let err = SympatchError::SyntaxErrorIntroduced {
        path: "src/app.rs".into(),
        errors: vec![SyntaxErrorInfo {
            line: 4,
            column: 12,
            kind: "MISSING ;".into(),
            snippet: "let x = 1".into(),
        }],
    };
    let payload: Value = serde_json::to_value(err.to_payload()).unwrap();
    assert_eq!(
        payload,
        json!({
            "code": "SYNTAX_ERROR_INTRODUCED",
            "message": "patch introduces 1 new syntax error(s) in src/app.rs",
            "retryable": false,
            "recovery_hint": "Fix the newly introduced syntax diagnostics in details.errors and retry; disk was not modified.",
            "details": {
                "path": "src/app.rs",
                "errors": [{
                    "line": 4,
                    "column": 12,
                    "kind": "MISSING ;",
                    "snippet": "let x = 1"
                }]
            }
        })
    );

    let diff = diff_source(
        "pub fn alpha() -> i32 { 1 }\n",
        "pub fn alpha() -> i32 { 2 }\n",
        Language::Rust,
        "golden.rs",
    )
    .unwrap();
    let d_json: Value = serde_json::to_value(&diff).unwrap();
    assert_eq!(d_json["diff_mode"], "structural_ast");
    assert_eq!(d_json["changed"], true);
    assert_eq!(d_json["symbols"][0]["change"], "modified");
    assert_eq!(d_json["symbols"][0]["signature_changed"], false);
    assert_eq!(d_json["symbols"][0]["body_changed"], true);
}

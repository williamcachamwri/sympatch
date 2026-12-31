use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolCandidate {
    pub qualified_name: String,
    pub disambiguated: String,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub symbol_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxErrorInfo {
    pub line: usize,
    pub column: usize,
    pub kind: String,
    pub snippet: String,
}

#[derive(Debug, Error)]
pub enum SympatchError {
    #[error("unsupported language for path: {path}")]
    UnsupportedLanguage { path: String },

    #[error("failed to parse source for path: {path}")]
    ParseFailed { path: String },

    #[error("symbol not found: '{symbol}' (available: {available:?})")]
    SymbolNotFound {
        symbol: String,
        available: Vec<String>,
    },

    #[error("ambiguous symbol '{symbol}': matches {} symbols", candidates.len())]
    AmbiguousSymbol {
        symbol: String,
        candidates: Vec<SymbolCandidate>,
    },

    #[error("patch introduces {} new syntax error(s) in {path}", errors.len())]
    SyntaxErrorIntroduced {
        path: String,
        errors: Vec<SyntaxErrorInfo>,
    },

    #[error(
        "concurrent symbol conflict on '{symbol}' in {path}: expected hash {expected_hash}, found {actual_hash}"
    )]
    SymbolConflict {
        path: String,
        symbol: String,
        expected_hash: String,
        actual_hash: String,
        current_start_line: usize,
        current_end_line: usize,
        current_source: String,
    },

    #[error(
        "file {path} changed on disk (expected file hash {expected_file_hash}, found {actual_file_hash}); {hint}"
    )]
    StaleFile {
        path: String,
        expected_file_hash: String,
        actual_file_hash: String,
        hint: String,
    },

    #[error("invalid operation: {message}")]
    InvalidOperation { message: String },

    #[error("I/O error on {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl SympatchError {
    pub fn to_payload(&self) -> ErrorPayload {
        match self {
            Self::UnsupportedLanguage { path } => ErrorPayload {
                code: "UNSUPPORTED_LANGUAGE".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({ "path": path })),
            },
            Self::ParseFailed { path } => ErrorPayload {
                code: "PARSE_FAILED".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({ "path": path })),
            },
            Self::SymbolNotFound { symbol, available } => ErrorPayload {
                code: "SYMBOL_NOT_FOUND".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({
                    "symbol": symbol,
                    "available": available,
                })),
            },
            Self::AmbiguousSymbol { symbol, candidates } => ErrorPayload {
                code: "AMBIGUOUS_SYMBOL".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({
                    "symbol": symbol,
                    "candidates": candidates,
                })),
            },
            Self::SyntaxErrorIntroduced { path, errors } => ErrorPayload {
                code: "SYNTAX_ERROR_INTRODUCED".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({
                    "path": path,
                    "errors": errors,
                })),
            },
            Self::SymbolConflict {
                path,
                symbol,
                expected_hash,
                actual_hash,
                current_start_line,
                current_end_line,
                current_source,
            } => ErrorPayload {
                code: "SYMBOL_CONFLICT".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({
                    "path": path,
                    "symbol": symbol,
                    "expected_hash": expected_hash,
                    "actual_hash": actual_hash,
                    "current_start_line": current_start_line,
                    "current_end_line": current_end_line,
                    "current_source": current_source,
                })),
            },
            Self::StaleFile {
                path,
                expected_file_hash,
                actual_file_hash,
                hint,
            } => ErrorPayload {
                code: "STALE_FILE".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({
                    "path": path,
                    "expected_file_hash": expected_file_hash,
                    "actual_file_hash": actual_file_hash,
                    "hint": hint,
                })),
            },
            Self::InvalidOperation { message } => ErrorPayload {
                code: "INVALID_OPERATION".into(),
                message: message.clone(),
                details: None,
            },
            Self::Io { path, .. } => ErrorPayload {
                code: "IO_ERROR".into(),
                message: self.to_string(),
                details: Some(serde_json::json!({ "path": path })),
            },
        }
    }
}

pub type Result<T> = std::result::Result<T, SympatchError>;

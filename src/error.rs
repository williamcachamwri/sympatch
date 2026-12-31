use std::collections::HashMap;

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticDiff {
    pub introduced: Vec<SyntaxErrorInfo>,
    pub resolved: Vec<SyntaxErrorInfo>,
    pub unchanged_count: usize,
}

fn diag_identity_key(e: &SyntaxErrorInfo) -> (String, String) {
    let norm_snippet = e.snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    (e.kind.trim().to_string(), norm_snippet)
}

/// Compare syntax diagnostics before and after an edit by structural identity `(kind, normalized_snippet)`
/// rather than raw count. Detects Error A replaced by Error B while tolerating pure line shifts.
pub fn diff_syntax_diagnostics(
    before: &[SyntaxErrorInfo],
    after: &[SyntaxErrorInfo],
) -> DiagnosticDiff {
    let mut remaining_before: HashMap<(String, String), Vec<&SyntaxErrorInfo>> = HashMap::new();
    for err in before {
        remaining_before
            .entry(diag_identity_key(err))
            .or_default()
            .push(err);
    }

    let mut introduced = Vec::new();
    let mut unchanged_count = 0usize;

    for err in after {
        let key = diag_identity_key(err);
        if let Some(bucket) = remaining_before.get_mut(&key)
            && !bucket.is_empty()
        {
            bucket.remove(0);
            unchanged_count += 1;
            continue;
        }
        introduced.push(err.clone());
    }

    let mut resolved = Vec::new();
    for bucket in remaining_before.into_values() {
        for err in bucket {
            resolved.push(err.clone());
        }
    }
    resolved.sort_by_key(|e| (e.line, e.column));

    DiagnosticDiff {
        introduced,
        resolved,
        unchanged_count,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolConflictDetails {
    pub path: String,
    pub symbol: String,
    pub expected_hash: String,
    pub actual_hash: String,
    pub current_start_line: usize,
    pub current_end_line: usize,
    pub current_source: String,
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
        "concurrent symbol conflict on '{}' in {}: expected hash {}, found {}",
        .0.symbol,
        .0.path,
        .0.expected_hash,
        .0.actual_hash
    )]
    SymbolConflict(Box<SymbolConflictDetails>),

    #[error(
        "file {path} changed on disk (expected file hash {expected_file_hash}, found {actual_file_hash}); {hint}"
    )]
    StaleFile {
        path: String,
        expected_file_hash: String,
        actual_file_hash: String,
        hint: String,
    },

    #[error("file {path} exceeds size budget ({size_bytes} bytes > limit {limit_bytes} bytes)")]
    FileTooLarge {
        path: String,
        size_bytes: u64,
        limit_bytes: u64,
    },

    #[error("rollback failed for transaction {tx_id}: {reason}")]
    RollbackFailed {
        tx_id: String,
        rolled_back: Vec<String>,
        failed_paths: Vec<String>,
        reason: String,
    },

    #[error("transaction {tx_id} is incomplete (state={state}): {details}")]
    TransactionIncomplete {
        tx_id: String,
        state: String,
        details: String,
    },

    #[error("validation unavailable for {path}: {reason}")]
    ValidationUnavailable { path: String, reason: String },

    #[error("semantic backend unavailable for {language}: {reason}")]
    SemanticUnavailable { language: String, reason: String },

    #[error("patch introduced {} new compiler/semantic diagnostic(s) and was rolled back", diagnostics.len())]
    SemanticRegression {
        tool: String,
        diagnostics: Vec<serde_json::Value>,
    },

    #[error("operation '{operation}' timed out after {timeout_ms} ms")]
    Timeout { operation: String, timeout_ms: u64 },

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
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl SympatchError {
    pub fn to_payload(&self) -> ErrorPayload {
        match self {
            Self::UnsupportedLanguage { path } => ErrorPayload {
                code: "UNSUPPORTED_LANGUAGE".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Use a text/binary tool for unsupported file extensions.".into()),
                details: Some(serde_json::json!({ "path": path })),
            },
            Self::ParseFailed { path } => ErrorPayload {
                code: "PARSE_FAILED".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Verify file encoding is valid UTF-8 and within parser timeout/size limits.".into()),
                details: Some(serde_json::json!({ "path": path })),
            },
            Self::SymbolNotFound { symbol, available } => ErrorPayload {
                code: "SYMBOL_NOT_FOUND".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Run sympatch_outline to inspect exact qualified symbol names.".into()),
                details: Some(serde_json::json!({
                    "symbol": symbol,
                    "available": available,
                })),
            },
            Self::AmbiguousSymbol { symbol, candidates } => ErrorPayload {
                code: "AMBIGUOUS_SYMBOL".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Retry using an exact qualified_name or disambiguated ordinal (name#0, name#1) from details.candidates.".into()),
                details: Some(serde_json::json!({
                    "symbol": symbol,
                    "candidates": candidates,
                })),
            },
            Self::SyntaxErrorIntroduced { path, errors } => ErrorPayload {
                code: "SYNTAX_ERROR_INTRODUCED".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Fix the newly introduced syntax diagnostics in details.errors and retry; disk was not modified.".into()),
                details: Some(serde_json::json!({
                    "path": path,
                    "errors": errors,
                })),
            },
            Self::SymbolConflict(details) => ErrorPayload {
                code: "SYMBOL_CONFLICT".into(),
                message: self.to_string(),
                retryable: true,
                recovery_hint: Some("Reconcile your change against details.current_source and retry with details.actual_hash.".into()),
                details: Some(serde_json::to_value(details.as_ref()).unwrap()),
            },
            Self::StaleFile {
                path,
                expected_file_hash,
                actual_file_hash,
                hint,
            } => ErrorPayload {
                code: "STALE_FILE".into(),
                message: self.to_string(),
                retryable: true,
                recovery_hint: Some(hint.clone()),
                details: Some(serde_json::json!({
                    "path": path,
                    "expected_file_hash": expected_file_hash,
                    "actual_file_hash": actual_file_hash,
                    "hint": hint,
                })),
            },
            Self::FileTooLarge {
                path,
                size_bytes,
                limit_bytes,
            } => ErrorPayload {
                code: "FILE_TOO_LARGE".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Increase SYMPATCH_MAX_FILE_BYTES or edit with bounded line ranges.".into()),
                details: Some(serde_json::json!({
                    "path": path,
                    "size_bytes": size_bytes,
                    "limit_bytes": limit_bytes,
                })),
            },
            Self::RollbackFailed {
                tx_id,
                rolled_back,
                failed_paths,
                reason,
            } => ErrorPayload {
                code: "ROLLBACK_FAILED".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Inspect details.failed_paths and run sympatch recover or restore from WAL/git.".into()),
                details: Some(serde_json::json!({
                    "tx_id": tx_id,
                    "rolled_back": rolled_back,
                    "failed_paths": failed_paths,
                    "reason": reason,
                })),
            },
            Self::TransactionIncomplete {
                tx_id,
                state,
                details,
            } => ErrorPayload {
                code: "TRANSACTION_INCOMPLETE".into(),
                message: self.to_string(),
                retryable: true,
                recovery_hint: Some("Run sympatch recover to roll back or reconcile incomplete WAL transactions.".into()),
                details: Some(serde_json::json!({
                    "tx_id": tx_id,
                    "state": state,
                    "details": details,
                })),
            },
            Self::ValidationUnavailable { path, reason } => ErrorPayload {
                code: "VALIDATION_UNAVAILABLE".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Switch SYMPATCH_HOOK_POLICY from strict to balanced/permissive if unvalidated writes are intended.".into()),
                details: Some(serde_json::json!({
                    "path": path,
                    "reason": reason,
                })),
            },
            Self::SemanticUnavailable { language, reason } => ErrorPayload {
                code: "SEMANTIC_UNAVAILABLE".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Install/configure the language server or explicitly opt into structural_ast fallback (semantic=false).".into()),
                details: Some(serde_json::json!({
                    "language": language,
                    "reason": reason,
                })),
            },
            Self::SemanticRegression { tool, diagnostics } => ErrorPayload {
                code: "SEMANTIC_REGRESSION".into(),
                message: self.to_string(),
                retryable: false,
                recovery_hint: Some("Fix the newly introduced compiler/type errors in details.diagnostics (including signature or caller mismatches); disk changes were rolled back.".into()),
                details: Some(serde_json::json!({
                    "tool": tool,
                    "diagnostics": diagnostics,
                })),
            },
            Self::Timeout {
                operation,
                timeout_ms,
            } => ErrorPayload {
                code: "TIMEOUT".into(),
                message: self.to_string(),
                retryable: true,
                recovery_hint: Some("Retry with a narrower scope or higher timeout budget.".into()),
                details: Some(serde_json::json!({
                    "operation": operation,
                    "timeout_ms": timeout_ms,
                })),
            },
            Self::InvalidOperation { message } => ErrorPayload {
                code: "INVALID_OPERATION".into(),
                message: message.clone(),
                retryable: false,
                recovery_hint: None,
                details: None,
            },
            Self::Io { path, .. } => ErrorPayload {
                code: "IO_ERROR".into(),
                message: self.to_string(),
                retryable: true,
                recovery_hint: Some("Check file path existence, permissions, and disk space.".into()),
                details: Some(serde_json::json!({ "path": path })),
            },
        }
    }
}

pub type Result<T> = std::result::Result<T, SympatchError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differential_diagnostics_catches_error_replacement_and_ignores_line_shift() {
        let err_a = SyntaxErrorInfo {
            line: 5,
            column: 10,
            kind: "MISSING ;".into(),
            snippet: "let a = 1".into(),
        };
        let err_a_shifted = SyntaxErrorInfo {
            line: 12,
            column: 10,
            kind: "MISSING ;".into(),
            snippet: "let  a = 1".into(),
        };
        let err_b = SyntaxErrorInfo {
            line: 20,
            column: 14,
            kind: "MISSING )".into(),
            snippet: "let b = (foo".into(),
        };

        // Pure line shift of existing error -> 0 newly introduced!
        let shifted = diff_syntax_diagnostics(std::slice::from_ref(&err_a), &[err_a_shifted]);
        assert!(shifted.introduced.is_empty());
        assert_eq!(shifted.unchanged_count, 1);

        // Fixing Error A while introducing Error B (same total count = 1) MUST catch Error B!
        let replaced = diff_syntax_diagnostics(&[err_a], std::slice::from_ref(&err_b));
        assert_eq!(replaced.introduced, vec![err_b]);
        assert_eq!(replaced.resolved.len(), 1);
        assert_eq!(replaced.unchanged_count, 0);
    }
}

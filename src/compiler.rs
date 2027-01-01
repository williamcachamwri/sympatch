use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, SympatchError};

pub const DEFAULT_COMPILER_TIMEOUT_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerDiagnostic {
    pub tool: String,
    pub severity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_hash: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompilerDiagnosticDiff {
    pub tool: String,
    pub introduced_errors: Vec<CompilerDiagnostic>,
    pub resolved_errors: Vec<CompilerDiagnostic>,
    pub unchanged_error_count: usize,
    pub baseline_error_count: usize,
    pub after_error_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompilerCheckReport {
    pub root: String,
    pub tool: String,
    pub success: bool,
    pub duration_ms: u64,
    pub error_count: usize,
    pub warning_count: usize,
    pub diagnostics: Vec<CompilerDiagnostic>,
}

fn diag_key(d: &CompilerDiagnostic) -> (String, String, String, String) {
    let norm_msg = d.message.split_whitespace().collect::<Vec<_>>().join(" ");
    let norm_file = d.file.replace('\\', "/");
    (
        d.severity.clone(),
        d.code.clone().unwrap_or_default(),
        norm_file,
        format!("{norm_msg}|{}", d.span_hash.as_deref().unwrap_or("")),
    )
}

/// Compare compiler error diagnostics before vs after an edit by identity
/// `(severity, code, file, normalized_message)`, tolerating pure line shifts while catching
/// Error A replaced by Error B or cross-symbol semantic/type regressions.
pub fn diff_compiler_diagnostics(
    tool: &str,
    before: &[CompilerDiagnostic],
    after: &[CompilerDiagnostic],
) -> CompilerDiagnosticDiff {
    let before_errs: Vec<&CompilerDiagnostic> =
        before.iter().filter(|d| d.severity == "error").collect();
    let after_errs: Vec<&CompilerDiagnostic> =
        after.iter().filter(|d| d.severity == "error").collect();

    let mut remaining: HashMap<(String, String, String, String), Vec<&CompilerDiagnostic>> =
        HashMap::new();
    for d in &before_errs {
        remaining.entry(diag_key(d)).or_default().push(d);
    }

    let mut introduced_errors = Vec::new();
    let mut unchanged_error_count = 0usize;
    for d in &after_errs {
        let key = diag_key(d);
        if let Some(bucket) = remaining.get_mut(&key)
            && !bucket.is_empty()
        {
            bucket.pop();
            unchanged_error_count += 1;
            continue;
        }
        introduced_errors.push((*d).clone());
    }

    let mut resolved_errors: Vec<CompilerDiagnostic> =
        remaining.into_values().flatten().cloned().collect();
    resolved_errors.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.line.cmp(&b.line)));

    CompilerDiagnosticDiff {
        tool: tool.to_string(),
        introduced_errors,
        resolved_errors,
        unchanged_error_count,
        baseline_error_count: before_errs.len(),
        after_error_count: after_errs.len(),
    }
}

/// Detect the nearest project root marker (`Cargo.toml`, `tsconfig.json`, `go.mod`) walking upward.
pub fn detect_project_root(start: &Path) -> Option<(std::path::PathBuf, &'static str)> {
    let absolute = crate::merge::absolutize_path(start);
    let mut cur = if absolute.is_dir() {
        absolute.as_path()
    } else {
        absolute.parent()?
    };
    loop {
        if cur.join("Cargo.toml").is_file() {
            return Some((cur.to_path_buf(), "cargo"));
        }
        if cur.join("tsconfig.json").is_file() {
            return Some((cur.to_path_buf(), "tsc"));
        }
        if cur.join("go.mod").is_file() {
            return Some((cur.to_path_buf(), "go"));
        }
        cur = cur.parent()?;
    }
}

pub fn check_root(path: &Path) -> Result<std::path::PathBuf> {
    if let Some((root, _)) = detect_project_root(path) {
        return Ok(root);
    }
    if std::env::var("SYMPATCH_COMPILER_CMD").is_ok_and(|s| !s.trim().is_empty()) {
        let abs = crate::merge::absolutize_path(path);
        if let Some(dir) = abs.ancestors().find(|d| d.is_dir()) {
            return Ok(dir.to_owned());
        }
    }
    Err(SympatchError::ValidationUnavailable {
        path: path.display().to_string(),
        reason: "no Cargo.toml, tsconfig.json, or go.mod found in path ancestry".into(),
    })
}

pub(crate) fn verified_check(path: &Path) -> Result<CompilerCheckReport> {
    let r = run_compiler_check(path, None)?;
    if !r.success && r.error_count == 0 {
        return Err(SympatchError::ValidationUnavailable {
            path: r.root,
            reason: format!("{} failed without usable diagnostics", r.tool),
        });
    }
    Ok(r)
}

/// Run the detected (or `SYMPATCH_COMPILER_CMD`-overridden) compiler check and parse diagnostics.
pub fn run_compiler_check(root: &Path, timeout_ms: Option<u64>) -> Result<CompilerCheckReport> {
    let timeout = timeout_ms.unwrap_or(DEFAULT_COMPILER_TIMEOUT_MS);
    let started = std::time::Instant::now();

    if let Ok(custom) = std::env::var("SYMPATCH_COMPILER_CMD") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let dir = check_root(root)?;
            let root = dir.as_path();
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let (cmd, args) = parts.split_first().unwrap();
            let (ok, stdout, stderr) = run_command_with_timeout(cmd, args, root, timeout)?;
            let mut diags = parse_cargo_json_diagnostics(&stdout);
            if diags.is_empty() {
                diags = parse_generic_line_diagnostics("custom", &stdout, &stderr);
            }
            return Ok(build_report(root, "custom", ok, started, diags));
        }
    }

    let (proj_root, kind) =
        detect_project_root(root).ok_or_else(|| SympatchError::ValidationUnavailable {
            path: root.display().to_string(),
            reason: "no Cargo.toml, tsconfig.json, or go.mod found in path ancestry".into(),
        })?;

    match kind {
        "cargo" => {
            let (ok, stdout, _stderr) = run_command_with_timeout(
                "cargo",
                &["check", "--message-format=json", "--quiet"],
                &proj_root,
                timeout,
            )?;
            let diags = parse_cargo_json_diagnostics(&stdout);
            Ok(build_report(&proj_root, "cargo-check", ok, started, diags))
        }
        "tsc" => {
            let cmd = if cfg!(windows) { "npx.cmd" } else { "npx" };
            let (ok, stdout, stderr) = run_command_with_timeout(
                cmd,
                &["--no-install", "tsc", "--noEmit", "--pretty", "false"],
                &proj_root,
                timeout,
            )?;
            let diags = parse_tsc_diagnostics(&stdout, &stderr);
            Ok(build_report(&proj_root, "tsc", ok, started, diags))
        }
        "go" => {
            let (ok, stdout, stderr) =
                run_command_with_timeout("go", &["vet", "./..."], &proj_root, timeout)?;
            let diags = parse_generic_line_diagnostics("go-vet", &stdout, &stderr);
            Ok(build_report(&proj_root, "go-vet", ok, started, diags))
        }
        _ => Err(SympatchError::ValidationUnavailable {
            path: root.display().to_string(),
            reason: format!("unsupported compiler backend '{kind}'"),
        }),
    }
}

fn build_report(
    root: &Path,
    tool: &str,
    success: bool,
    started: std::time::Instant,
    diagnostics: Vec<CompilerDiagnostic>,
) -> CompilerCheckReport {
    let error_count = diagnostics.iter().filter(|d| d.severity == "error").count();
    let warning_count = diagnostics
        .iter()
        .filter(|d| d.severity == "warning")
        .count();
    CompilerCheckReport {
        root: root.display().to_string(),
        tool: tool.to_string(),
        success: success && error_count == 0,
        duration_ms: started.elapsed().as_millis() as u64,
        error_count,
        warning_count,
        diagnostics,
    }
}

fn run_command_with_timeout(
    cmd: &str,
    args: &[&str],
    cwd: &Path,
    timeout_ms: u64,
) -> Result<(bool, String, String)> {
    let mut child = Command::new(cmd)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| SympatchError::ValidationUnavailable {
            path: cwd.display().to_string(),
            reason: format!("failed to launch compiler '{cmd}': {e}"),
        })?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut r) = out_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });
    let err_handle = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut r) = err_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });

    let start = Instant::now();
    let err = |source| SympatchError::Io {
        path: cmd.into(),
        source,
    };
    loop {
        if let Some(status) = child.try_wait().map_err(err)? {
            while !out_handle.is_finished() || !err_handle.is_finished() {
                if start.elapsed() >= Duration::from_millis(timeout_ms) {
                    return Err(SympatchError::Timeout {
                        operation: format!("compiler:{cmd}"),
                        timeout_ms,
                    });
                }
                thread::sleep(Duration::from_millis(2));
            }
            return Ok((
                status.success(),
                out_handle.join().unwrap_or_default(),
                err_handle.join().unwrap_or_default(),
            ));
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SympatchError::Timeout {
                operation: format!("compiler:{cmd}"),
                timeout_ms,
            });
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub fn parse_cargo_json_diagnostics(stdout: &str) -> Vec<CompilerDiagnostic> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = val.get("message") else {
            continue;
        };
        let level = msg
            .get("level")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if level != "error" && level != "warning" {
            continue;
        }
        let message_text = msg
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if message_text.starts_with("aborting due to")
            || message_text.starts_with("could not compile")
        {
            continue;
        }
        let code = msg
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let primary_span = msg.get("spans").and_then(Value::as_array).and_then(|arr| {
            arr.iter()
                .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
                .or_else(|| arr.first())
        });
        let file = primary_span
            .and_then(|s| s.get("file_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let line_num = primary_span
            .and_then(|s| s.get("line_start"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let col_num = primary_span
            .and_then(|s| s.get("column_start"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        out.push(CompilerDiagnostic {
            tool: "cargo-check".into(),
            severity: level.to_string(),
            code,
            file,
            line: line_num,
            column: col_num,
            message: message_text,
            span_hash: primary_span
                .and_then(|s| s["text"].as_array())
                .map(|parts| {
                    let text = parts
                        .iter()
                        .filter_map(|v| v["text"].as_str())
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("\n");
                    crate::hash::symbol_hash(&text)
                }),
        });
    }
    out
}

pub fn parse_tsc_diagnostics(stdout: &str, stderr: &str) -> Vec<CompilerDiagnostic> {
    let mut out = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        // Format: path/to/file.ts(12,5): error TS2345: Argument of type...
        let Some((lhs, rhs)) = line.split_once("): ") else {
            continue;
        };
        let Some((file, coords)) = lhs.rsplit_once('(') else {
            continue;
        };
        let mut parts = coords.split(',');
        let line_num = parts
            .next()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let col_num = parts
            .next()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let (severity, rest) = if let Some(r) = rhs.strip_prefix("error ") {
            ("error", r)
        } else if let Some(r) = rhs.strip_prefix("warning ") {
            ("warning", r)
        } else {
            continue;
        };
        let (code, msg) = match rest.split_once(": ") {
            Some((c, m)) => (Some(c.trim().to_string()), m.trim().to_string()),
            None => (None, rest.trim().to_string()),
        };
        out.push(CompilerDiagnostic {
            tool: "tsc".into(),
            severity: severity.into(),
            code,
            file: file.trim().to_string(),
            line: line_num,
            column: col_num,
            span_hash: None,
            message: msg,
        });
    }
    out
}

fn parse_generic_line_diagnostics(
    tool: &str,
    stdout: &str,
    stderr: &str,
) -> Vec<CompilerDiagnostic> {
    let mut out = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Match `file.go:12:5: message`
        let parts: Vec<&str> = trimmed.splitn(4, ':').collect();
        if parts.len() == 4
            && let (Ok(ln), Ok(col)) = (
                parts[1].trim().parse::<usize>(),
                parts[2].trim().parse::<usize>(),
            )
        {
            out.push(CompilerDiagnostic {
                tool: tool.into(),
                severity: "error".into(),
                code: None,
                file: parts[0].trim().to_string(),
                line: ln,
                column: col,
                span_hash: None,
                message: parts[3].trim().to_string(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_and_tsc_diagnostics_and_diffs_by_identity() {
        let cargo_line = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0061"},"message":"this function takes 2 arguments but 1 argument was supplied","spans":[{"file_name":"src/main.rs","line_start":10,"column_start":5,"is_primary":true}]}}"#;
        let parsed = parse_cargo_json_diagnostics(cargo_line);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].code.as_deref(), Some("E0061"));
        assert_eq!(parsed[0].line, 10);

        let tsc_line = "src/app.ts(14,9): error TS2554: Expected 2 arguments, but got 1.";
        let tsc = parse_tsc_diagnostics(tsc_line, "");
        assert_eq!(tsc.len(), 1);
        assert_eq!(tsc[0].code.as_deref(), Some("TS2554"));
        assert_eq!(tsc[0].line, 14);

        // Diff catches new error while tolerating line shift of existing error!
        let mut shifted = parsed[0].clone();
        shifted.line = 25;
        let d_shift = diff_compiler_diagnostics("cargo-check", &parsed, &[shifted]);
        assert!(d_shift.introduced_errors.is_empty());
        assert_eq!(d_shift.unchanged_error_count, 1);

        let d_new = diff_compiler_diagnostics("cargo-check", &[], &parsed);
        assert_eq!(d_new.introduced_errors.len(), 1);
    }
}

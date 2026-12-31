use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::indent::{Eol, detect_eol, normalize_eol, reindent_block};
use crate::lang::{Language, find_syntax_errors, parse_source};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreToolUseInput {
    pub tool_call: Option<HookToolCall>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookToolCall {
    pub name: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreToolUseOutput {
    pub decision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overwrite: Option<Map<String, Value>>,
}

impl PreToolUseOutput {
    pub fn allow() -> Self {
        Self {
            decision: "allow".into(),
            reason: None,
            overwrite: None,
        }
    }

    pub fn allow_with_overwrite(overwrite: Map<String, Value>) -> Self {
        Self {
            decision: "allow".into(),
            reason: None,
            overwrite: Some(overwrite),
        }
    }

    pub fn deny(reason: String) -> Self {
        Self {
            decision: "deny".into(),
            reason: Some(reason),
            overwrite: None,
        }
    }
}

/// Read a PreToolUse JSON payload from stdin and emit a protojson-compatible decision on stdout.
pub fn run_pre_tool_use_stdio() -> io::Result<()> {
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf)?;
    let output = evaluate_pre_tool_use_json(&buf);
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &output)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

/// Parse raw PreToolUse JSON and evaluate sympatch auto-healing + Tree-sitter syntax guard.
/// Always fails open (`allow`) on unrecognized/malformed payloads so unrelated tools never break.
pub fn evaluate_pre_tool_use_json(raw_json: &str) -> PreToolUseOutput {
    let Ok(input) = serde_json::from_str::<PreToolUseInput>(raw_json) else {
        return PreToolUseOutput::allow();
    };
    let Some(tool_call) = input.tool_call else {
        return PreToolUseOutput::allow();
    };
    evaluate_tool_call(&tool_call)
}

pub fn evaluate_tool_call(tool_call: &HookToolCall) -> PreToolUseOutput {
    let name = tool_call.name.to_ascii_lowercase();
    if name.contains("run_command")
        || name.contains("read_file")
        || name.contains("view_file")
        || name.contains("mcp")
        || name.starts_with("sympatch")
    {
        return PreToolUseOutput::allow();
    }

    let args = &tool_call.args;
    let has_edit_args = get_key(args, &["Edits", "edits"]).is_some()
        || (get_key(args, &["Target", "target"]).is_some()
            && get_key(args, &["Replacement", "replacement"]).is_some());
    let has_write_args =
        get_key(args, &["Content", "content", "CodeContent", "codeContent"]).is_some();

    if has_edit_args
        || matches!(
            name.as_str(),
            "edit_file" | "replace_file_content" | "multi_replace_file_content"
        )
    {
        return evaluate_edit_file(args);
    }

    if has_write_args || matches!(name.as_str(), "write_file" | "write_to_file") {
        return evaluate_write_file(args);
    }

    PreToolUseOutput::allow()
}

fn get_key<'a>(args: &'a Value, candidates: &[&'static str]) -> Option<(&'static str, &'a Value)> {
    for &k in candidates {
        if let Some(v) = args.get(k) {
            return Some((k, v));
        }
    }
    None
}

fn extract_path(args: &Value) -> Option<&str> {
    get_key(args, &["Path", "path", "TargetFile", "targetFile"]).and_then(|(_, v)| v.as_str())
}

fn evaluate_write_file(args: &Value) -> PreToolUseOutput {
    let Some(path_str) = extract_path(args) else {
        return PreToolUseOutput::allow();
    };
    let path = Path::new(path_str);
    let Some(lang) = Language::from_path(path) else {
        return PreToolUseOutput::allow();
    };

    if get_key(args, &["Append", "append"])
        .and_then(|(_, v)| v.as_bool())
        .unwrap_or(false)
    {
        return PreToolUseOutput::allow();
    }

    let Some((content_key, content_val)) =
        get_key(args, &["Content", "content", "CodeContent", "codeContent"])
    else {
        return PreToolUseOutput::allow();
    };
    let Some(content) = content_val.as_str() else {
        return PreToolUseOutput::allow();
    };

    let mut final_content = content.to_string();
    let mut overwritten = false;
    if path.exists()
        && let Ok(existing) = fs::read_to_string(path)
    {
        let eol = detect_eol(&existing);
        if eol == Eol::Crlf && detect_eol(content) != Eol::Crlf && content.contains('\n') {
            final_content = normalize_eol(content, Eol::Crlf);
            overwritten = true;
        }
    }

    if let Ok(tree) = parse_source(&final_content, lang, path_str) {
        let errors = find_syntax_errors(&tree, &final_content);
        if !errors.is_empty() {
            return PreToolUseOutput::deny(format_syntax_deny(path_str, &errors));
        }
    }

    if overwritten {
        let mut map = Map::new();
        map.insert(content_key.to_string(), Value::String(final_content));
        return PreToolUseOutput::allow_with_overwrite(map);
    }

    PreToolUseOutput::allow()
}

fn evaluate_edit_file(args: &Value) -> PreToolUseOutput {
    let Some(path_str) = extract_path(args) else {
        return PreToolUseOutput::allow();
    };
    let path = Path::new(path_str);
    let Some(lang) = Language::from_path(path) else {
        return PreToolUseOutput::allow();
    };
    let Ok(disk_source) = fs::read_to_string(path) else {
        return PreToolUseOutput::allow();
    };
    let eol = detect_eol(&disk_source);

    let edits_field =
        get_key(args, &["Edits", "edits"]).and_then(|(k, v)| Some((k, v.as_array()?)));
    let (batch_key, target_key, rep_key, pairs): (
        Option<&'static str>,
        &'static str,
        &'static str,
        Vec<(String, String)>,
    ) = if let Some((ek, arr)) = edits_field {
        let mut v = Vec::with_capacity(arr.len());
        let mut tk = "Target";
        let mut rk = "Replacement";
        for item in arr {
            let Some((k1, tv)) = get_key(item, &["Target", "target"]) else {
                return PreToolUseOutput::allow();
            };
            let Some((k2, rv)) = get_key(item, &["Replacement", "replacement"]) else {
                return PreToolUseOutput::allow();
            };
            let (Some(t), Some(r)) = (tv.as_str(), rv.as_str()) else {
                return PreToolUseOutput::allow();
            };
            tk = k1;
            rk = k2;
            v.push((t.to_string(), r.to_string()));
        }
        (Some(ek), tk, rk, v)
    } else if let (Some((tk, tv)), Some((rk, rv))) = (
        get_key(args, &["Target", "target"]),
        get_key(args, &["Replacement", "replacement"]),
    ) {
        let (Some(t), Some(r)) = (tv.as_str(), rv.as_str()) else {
            return PreToolUseOutput::allow();
        };
        (None, tk, rk, vec![(t.to_string(), r.to_string())])
    } else {
        return PreToolUseOutput::allow();
    };

    if pairs.is_empty() {
        return PreToolUseOutput::allow();
    }

    let mut healed_pairs: Vec<(String, String)> = Vec::with_capacity(pairs.len());
    let mut any_healed = false;
    let mut all_matched = true;

    for (target, replacement) in &pairs {
        if let Some((ht, hr, changed)) = heal_edit_pair(&disk_source, target, replacement, eol) {
            if changed {
                any_healed = true;
            }
            healed_pairs.push((ht, hr));
        } else {
            all_matched = false;
            healed_pairs.push((target.clone(), replacement.clone()));
        }
    }

    if all_matched
        && let Some(simulated) = simulate_edit_file(&disk_source, &healed_pairs)
        && let (Ok(before_tree), Ok(after_tree)) = (
            parse_source(&disk_source, lang, path_str),
            parse_source(&simulated, lang, path_str),
        )
    {
        let before_err_count = find_syntax_errors(&before_tree, &disk_source).len();
        let after_errors = find_syntax_errors(&after_tree, &simulated);
        if after_errors.len() > before_err_count {
            return PreToolUseOutput::deny(format_syntax_deny(path_str, &after_errors));
        }
    }

    if any_healed {
        let mut overwrite = Map::new();
        if let Some(ek) = batch_key {
            let edits_val: Vec<Value> = healed_pairs
                .into_iter()
                .map(|(t, r)| {
                    let mut m = Map::new();
                    m.insert(target_key.to_string(), Value::String(t));
                    m.insert(rep_key.to_string(), Value::String(r));
                    Value::Object(m)
                })
                .collect();
            overwrite.insert(ek.to_string(), Value::Array(edits_val));
        } else {
            let (t, r) = healed_pairs.into_iter().next().unwrap();
            overwrite.insert(target_key.to_string(), Value::String(t));
            overwrite.insert(rep_key.to_string(), Value::String(r));
        }
        return PreToolUseOutput::allow_with_overwrite(overwrite);
    }

    PreToolUseOutput::allow()
}

/// Attempt to match `(target, replacement)` against `disk_source`:
/// 1. Exact substring match (still normalizes replacement EOL if file is CRLF).
/// 2. EOL-normalized match (`\r\n` vs `\n` mismatch).
/// 3. Unambiguous indentation-drift line-window match (re-indents replacement to match disk).
fn heal_edit_pair(
    disk_source: &str,
    target: &str,
    replacement: &str,
    eol: Eol,
) -> Option<(String, String, bool)> {
    if target.is_empty() {
        return None;
    }

    // 1. Exact match
    if disk_source.contains(target) {
        let norm_rep = normalize_eol(replacement, eol);
        let changed = norm_rep != replacement;
        return Some((target.to_string(), norm_rep, changed));
    }

    // 2. EOL-only mismatch
    let norm_target = normalize_eol(target, eol);
    if norm_target != target && disk_source.contains(&norm_target) {
        let norm_rep = normalize_eol(replacement, eol);
        return Some((norm_target, norm_rep, true));
    }

    // 3. Unambiguous trimmed-line window match (indentation drift healing)
    let matched_slice = find_unique_indentation_drifted_slice(disk_source, target)?;
    let first_non_empty_indent = matched_slice
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| {
            let len = l.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
            &l[..len]
        })
        .unwrap_or("");

    let healed_rep = if replacement.is_empty() {
        String::new()
    } else {
        let reindented = reindent_block(replacement, first_non_empty_indent);
        let mut normalized = normalize_eol(&reindented, eol);
        // Preserve trailing newline parity with the matched disk slice.
        let slice_has_trailing_nl = matched_slice.ends_with('\n');
        let rep_has_trailing_nl = normalized.ends_with('\n');
        if slice_has_trailing_nl && !rep_has_trailing_nl {
            normalized.push_str(eol.as_str());
        } else if !slice_has_trailing_nl && rep_has_trailing_nl {
            if let Some(s) = normalized.strip_suffix("\r\n") {
                normalized = s.to_string();
            } else if let Some(s) = normalized.strip_suffix('\n') {
                normalized = s.to_string();
            }
        }
        normalized
    };

    Some((matched_slice.to_string(), healed_rep, true))
}

/// Find a unique contiguous line slice in `disk_source` whose trimmed lines match `target`.
fn find_unique_indentation_drifted_slice<'a>(
    disk_source: &'a str,
    target: &str,
) -> Option<&'a str> {
    let target_lf = target.replace("\r\n", "\n").replace('\r', "\n");
    let target_has_trailing_nl = target_lf.ends_with('\n');
    let target_lines: Vec<&str> = target_lf
        .strip_suffix('\n')
        .unwrap_or(&target_lf)
        .split('\n')
        .collect();

    // Require at least one non-empty line to avoid ambiguous blank-line matches.
    if target_lines.is_empty() || target_lines.iter().all(|l| l.trim().is_empty()) {
        return None;
    }

    // Build byte-offset spans for every line in `disk_source`.
    let mut line_spans: Vec<(usize, usize, usize)> = Vec::new(); // (start, end_without_eol, end_with_eol)
    let bytes = disk_source.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end_no_eol = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            line_spans.push((start, end_no_eol, i + 1));
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        line_spans.push((start, bytes.len(), bytes.len()));
    }

    let win = target_lines.len();
    if win > line_spans.len() {
        return None;
    }

    let mut found: Option<(usize, usize)> = None;
    for w_start in 0..=(line_spans.len() - win) {
        let mut all_eq = true;
        for offset in 0..win {
            let (ls, le, _) = line_spans[w_start + offset];
            if disk_source[ls..le].trim() != target_lines[offset].trim() {
                all_eq = false;
                break;
            }
        }
        if all_eq {
            if found.is_some() {
                // Ambiguous match (>1 occurrence) — refuse to guess.
                return None;
            }
            let slice_start = line_spans[w_start].0;
            let last = line_spans[w_start + win - 1];
            let slice_end = if target_has_trailing_nl {
                last.2
            } else {
                last.1
            };
            found = Some((slice_start, slice_end));
        }
    }

    found.map(|(s, e)| &disk_source[s..e])
}

/// Simulate `edit_file` non-overlapping multi-edit semantics on `disk_source`.
fn simulate_edit_file(disk_source: &str, pairs: &[(String, String)]) -> Option<String> {
    let mut ranges: Vec<(usize, usize, &str)> = Vec::new();
    for (target, replacement) in pairs {
        if target.is_empty() {
            return None;
        }
        let mut matched_any = false;
        let mut search_from = 0usize;
        while let Some(rel) = disk_source[search_from..].find(target.as_str()) {
            let start = search_from + rel;
            let end = start + target.len();
            ranges.push((start, end, replacement.as_str()));
            search_from = end;
            matched_any = true;
        }
        if !matched_any {
            return None;
        }
    }

    ranges.sort_by_key(|&(s, _, _)| s);
    // Reject overlapping targets cleanly.
    for pair in ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return None;
        }
    }

    let mut out = String::with_capacity(disk_source.len());
    let mut cursor = 0usize;
    for (start, end, rep) in ranges {
        out.push_str(&disk_source[cursor..start]);
        out.push_str(rep);
        cursor = end;
    }
    out.push_str(&disk_source[cursor..]);
    Some(out)
}

fn format_syntax_deny(path: &str, errors: &[crate::error::SyntaxErrorInfo]) -> String {
    let summary: Vec<String> = errors
        .iter()
        .take(3)
        .map(|e| format!("L{}:C{} {} (`{}`)", e.line, e.column, e.kind, e.snippet))
        .collect();
    format!(
        "Blocked by sympatch PreToolUse syntax guard: edit introduces {} new syntax error(s) in {}: {}",
        errors.len(),
        path,
        summary.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn denies_edit_file_introducing_syntax_error() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("demo.rs");
        fs::write(&file, "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();

        let input = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": file.to_str().unwrap(),
                    "Target": "    a + b",
                    "Replacement": "    let broken = (;"
                }
            }
        });
        let out = evaluate_pre_tool_use_json(&input.to_string());
        assert_eq!(out.decision, "deny");
        assert!(out.reason.unwrap().contains("syntax guard"));
    }

    #[test]
    fn heals_indentation_and_crlf_drift_via_overwrite() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("win.rs");
        fs::write(
            &file,
            "impl Foo {\r\n    pub fn run(&self) -> i32 {\r\n        1\r\n    }\r\n}\r\n",
        )
        .unwrap();

        // Agent passes 0-space LF target instead of 4-space CRLF!
        let input = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": file.to_str().unwrap(),
                    "Target": "pub fn run(&self) -> i32 {\n    1\n}",
                    "Replacement": "pub fn run(&self) -> i32 {\n    42\n}"
                }
            }
        });

        let out = evaluate_pre_tool_use_json(&input.to_string());
        assert_eq!(out.decision, "allow");
        let ov = out.overwrite.expect("expected overwrite healing");
        assert_eq!(
            ov["Target"].as_str().unwrap(),
            "    pub fn run(&self) -> i32 {\r\n        1\r\n    }"
        );
        assert_eq!(
            ov["Replacement"].as_str().unwrap(),
            "    pub fn run(&self) -> i32 {\r\n        42\r\n    }"
        );
    }

    #[test]
    fn allows_unsupported_files_and_valid_edits() {
        let dir = TempDir::new().unwrap();
        let md = dir.path().join("notes.md");
        fs::write(&md, "# Hello\n").unwrap();

        let input = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": md.to_str().unwrap(),
                    "Target": "# Hello",
                    "Replacement": "# World ("
                }
            }
        });
        let out = evaluate_pre_tool_use_json(&input.to_string());
        assert_eq!(out.decision, "allow");
        assert!(out.overwrite.is_none());
    }

    #[test]
    fn denies_write_file_with_syntax_error_and_heals_crlf() {
        let dir = TempDir::new().unwrap();
        let ts = dir.path().join("app.ts");
        fs::write(
            &ts,
            "export function ok(): number {\r\n  return 1;\r\n}\r\n",
        )
        .unwrap();

        // Broken write_file -> deny
        let bad = json!({
            "toolCall": {
                "name": "write_file",
                "args": {
                    "Path": ts.to_str().unwrap(),
                    "Content": "export function ok( { return 1; }",
                    "Overwrite": true
                }
            }
        });
        assert_eq!(
            evaluate_pre_tool_use_json(&bad.to_string()).decision,
            "deny"
        );

        // Valid LF write_file over existing CRLF file -> allow + CRLF overwrite
        let good = json!({
            "toolCall": {
                "name": "write_file",
                "args": {
                    "Path": ts.to_str().unwrap(),
                    "Content": "export function ok(): number {\n  return 2;\n}\n",
                    "Overwrite": true
                }
            }
        });
        let out = evaluate_pre_tool_use_json(&good.to_string());
        assert_eq!(out.decision, "allow");
        let ov = out.overwrite.expect("expected CRLF preservation");
        assert!(ov["Content"].as_str().unwrap().contains("\r\n"));
    }
}

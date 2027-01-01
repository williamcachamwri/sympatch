use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::diff_syntax_diagnostics;
use crate::hash;
use crate::history::{self, UndoFileSnapshot};
use crate::indent::{
    Eol, UTF8_BOM, detect_eol, line_start_offset, normalize_eol, reindent_block, strip_utf8_bom,
};
use crate::lang::{Language, check_syntax_errors, is_jsonc_path, is_yaml_template};
use crate::stats;

/// Default size budget for hook AST parsing (512 KiB). Configurable via `SYMPATCH_MAX_FILE_BYTES`.
pub const MAX_HOOK_FILE_BYTES: u64 = 512 * 1024;
/// Skip hook AST parsing on minified bundles (any single line > 8 KiB).
pub const MAX_SINGLE_LINE_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HookPolicy {
    /// Fail open on unverified edits (oversized/minified/unsupported).
    Permissive,
    /// Block syntax regressions on supported files; fail open on oversized/minified/unsupported (default).
    #[default]
    Balanced,
    /// Deny edits to supported-language files that cannot be validated (oversized/minified/unreadable).
    Strict,
}

impl HookPolicy {
    pub fn from_env() -> Self {
        match std::env::var("SYMPATCH_HOOK_POLICY")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "permissive" => Self::Permissive,
            "strict" => Self::Strict,
            _ => Self::Balanced,
        }
    }
}

/// Effective file-size budget in bytes (override with `SYMPATCH_MAX_FILE_BYTES`, clamped to 4 KiB..64 MiB).
pub fn max_file_size_bytes() -> u64 {
    std::env::var("SYMPATCH_MAX_FILE_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|n| n.clamp(4 * 1024, 64 * 1024 * 1024))
        .unwrap_or(MAX_HOOK_FILE_BYTES)
}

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookMetrics {
    pub syntax_blocked: bool,
    pub healed_eol: u64,
    pub healed_indent: u64,
    pub healed_tokens: u64,
    pub skipped_large: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealKind {
    None,
    Eol,
    Indent,
    TokenStream,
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

const PATH_KEYS: &[&str] = &[
    "Path",
    "path",
    "TargetFile",
    "targetFile",
    "target_file",
    "FilePath",
    "filePath",
    "file_path",
    "AbsolutePath",
    "absolutePath",
    "absolute_path",
];
const CONTENT_KEYS: &[&str] = &[
    "Content",
    "content",
    "CodeContent",
    "codeContent",
    "code_content",
];
const EDIT_KEYS: &[&str] = &[
    "Edits",
    "edits",
    "ReplacementChunks",
    "replacementChunks",
    "replacement_chunks",
];
const TARGET_KEYS: &[&str] = &[
    "Target",
    "target",
    "TargetContent",
    "targetContent",
    "target_content",
    "old_string",
];
const REPLACEMENT_KEYS: &[&str] = &[
    "Replacement",
    "replacement",
    "ReplacementContent",
    "replacementContent",
    "replacement_content",
    "new_string",
];

fn parse_call(payload: &Value) -> Option<HookToolCall> {
    let mut call: HookToolCall = serde_json::from_value(payload.get("toolCall")?.clone()).ok()?;
    if let Some(cwd) = payload["cwd"].as_str()
        && let Some((key, path)) = get_key(&call.args, PATH_KEYS)
        && let Some(path) = path.as_str().filter(|p| Path::new(p).is_relative())
    {
        call.args[key] = Value::String(Path::new(cwd).join(path).to_string_lossy().into_owned());
    }
    Some(call)
}

pub fn route_antigravity(input: &Value, invocation: bool) -> Value {
    use serde_json::json;
    if invocation {
        if input["invocationNum"].as_u64().unwrap_or_default() != 0 {
            return json!({});
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| "sympatch".into());
        let message = format!(
            "Use SymPatch for all supported project files. Inspect with sympatch_outline / sympatch_read, edit with sympatch_patch / sympatch_batch using current hashes. Use absolute paths. If MCP is unavailable use the SymPatch CLI at {}. Never bypass via shell writes.",
            exe.display()
        );
        return json!({"injectSteps":[{"systemMessage":{"systemMessage":message}}]});
    }
    let Some(call) = parse_call(input) else {
        return json!({});
    };
    let action = match call.name.to_ascii_lowercase().as_str() {
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "read_file_range" => {
            "sympatch_outline or sympatch_read (use line ranges for plain text)"
        }
        "edit_file"
        | "write_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "write_to_file"
        | "create_file"
        | "append_file" => {
            "sympatch_patch or sympatch_batch with fresh hashes (create_file for new files)"
        }
        _ => return json!({}),
    };
    if let Some(path) = extract_path(&call.args)
        && Language::from_path(Path::new(path)).is_none()
    {
        return json!({});
    }
    json!({"decision":"deny","reason":format!("Use {action} with the absolute path. If MCP is unavailable, use the SymPatch CLI.")})
}

pub fn run_routing_hook(invocation: bool) -> io::Result<()> {
    let payload = serde_json::from_reader(io::stdin().lock())?;
    println!("{}", route_antigravity(&payload, invocation));
    Ok(())
}

// Keep prospective native edits separate from undo and WAL until the host confirms them.
fn pending_path(payload: &Value) -> Option<std::path::PathBuf> {
    if history::history_disabled() {
        return None;
    }
    let id = payload["toolCall"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())?;
    let key = serde_json::to_string(&(&payload["conversationId"], id)).ok()?;
    Some(
        history::default_history_dir()?
            .join("pending")
            .join(blake3::hash(key.as_bytes()).to_hex().as_str()),
    )
}

pub fn run_post_tool_use_stdio() -> io::Result<()> {
    let payload: Value = serde_json::from_reader(io::stdin().lock())?;
    if let Some(path) = pending_path(&payload)
        && let Ok(data) = fs::read(&path)
        && fs::remove_file(&path).is_ok()
        && (payload["error"].is_null() || payload["error"] == "")
        && let Ok(snap) = serde_json::from_slice::<UndoFileSnapshot>(&data)
        && let Some(call) = parse_call(&payload)
        && extract_path(&call.args)
            .is_some_and(|p| crate::merge::absolutize_path(Path::new(p)) == snap.path)
        && fs::read_to_string(&snap.path).is_ok_and(|s| hash::file_hash(&s) == snap.after_hash)
    {
        history::record_transaction(vec![snap]);
    }
    // Preserve the host result and its native edit card.
    println!("{{}}");
    Ok(())
}

/// Read a PreToolUse JSON payload from stdin, record telemetry, and emit a protojson decision.
pub fn run_pre_tool_use_stdio() -> io::Result<()> {
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf)?;
    let payload: Value = serde_json::from_str(&buf).unwrap_or_default();
    let parsed_tool = parse_call(&payload);
    let (output, metrics, undo_snapshot) = match &parsed_tool {
        Some(tc) => evaluate_tool_call_full(tc),
        None => (PreToolUseOutput::allow(), HookMetrics::default(), None),
    };

    if let Some(path) = pending_path(&payload) {
        let _ = fs::remove_file(&path);
        if output.decision == "allow"
            && let Some(snap) = undo_snapshot
            && let Some(dir) = path.parent()
            && fs::create_dir_all(dir).is_ok()
        {
            let _ = crate::merge::atomic_write_file(&path, &serde_json::to_string(&snap)?);
        }
    }

    let should_record = metrics.syntax_blocked
        || metrics.healed_eol > 0
        || metrics.healed_indent > 0
        || metrics.healed_tokens > 0
        || metrics.skipped_large
        || parsed_tool.as_ref().is_some_and(is_guarded_file_tool);

    if should_record {
        let recorded_name = parsed_tool.map(|tc| tc.name);
        stats::record(|s| {
            s.hook_calls += 1;
            if metrics.syntax_blocked {
                s.hook_syntax_blocked += 1;
            }
            if metrics.skipped_large {
                s.hook_skipped_large += 1;
            }
            s.hook_healed_eol += metrics.healed_eol;
            s.hook_healed_indent += metrics.healed_indent;
            s.hook_healed_tokens += metrics.healed_tokens;
            if let Some(name) = recorded_name {
                s.hook_tool_names.insert(name);
            }
        });
    }

    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &output)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

/// Parse raw PreToolUse JSON and evaluate sympatch auto-healing + Tree-sitter syntax guard.
/// Always fails open (`allow`) on unrecognized/malformed payloads so unrelated tools never break.
pub fn evaluate_pre_tool_use_json(raw_json: &str) -> PreToolUseOutput {
    evaluate_pre_tool_use_json_with_metrics(raw_json).0
}

pub fn evaluate_pre_tool_use_json_with_metrics(raw_json: &str) -> (PreToolUseOutput, HookMetrics) {
    let Ok(input) = serde_json::from_str::<Value>(raw_json) else {
        return (PreToolUseOutput::allow(), HookMetrics::default());
    };
    let Some(tool_call) = parse_call(&input) else {
        return (PreToolUseOutput::allow(), HookMetrics::default());
    };
    evaluate_tool_call_with_metrics(&tool_call)
}

pub fn evaluate_tool_call(tool_call: &HookToolCall) -> PreToolUseOutput {
    evaluate_tool_call_with_metrics(tool_call).0
}

fn is_guarded_file_tool(tool_call: &HookToolCall) -> bool {
    let name = tool_call.name.to_ascii_lowercase();
    if name.contains("run_command")
        || name.contains("read_file")
        || name.contains("view_file")
        || name.contains("mcp")
        || name.starts_with("sympatch")
    {
        return false;
    }
    extract_path(&tool_call.args)
        .and_then(|p| Language::from_path(Path::new(p)))
        .is_some()
}

pub fn evaluate_tool_call_with_metrics(
    tool_call: &HookToolCall,
) -> (PreToolUseOutput, HookMetrics) {
    let (out, metrics, _) = evaluate_tool_call_full(tool_call);
    (out, metrics)
}

pub fn evaluate_tool_call_full(
    tool_call: &HookToolCall,
) -> (PreToolUseOutput, HookMetrics, Option<UndoFileSnapshot>) {
    evaluate_tool_call_with_policy(tool_call, HookPolicy::from_env(), max_file_size_bytes())
}

pub fn evaluate_tool_call_with_policy(
    tool_call: &HookToolCall,
    policy: HookPolicy,
    max_file_bytes: u64,
) -> (PreToolUseOutput, HookMetrics, Option<UndoFileSnapshot>) {
    let name = tool_call.name.to_ascii_lowercase();
    if name.contains("run_command")
        || name.contains("read_file")
        || name.contains("view_file")
        || name.contains("mcp")
        || name.starts_with("sympatch")
    {
        return (PreToolUseOutput::allow(), HookMetrics::default(), None);
    }

    let args = &tool_call.args;
    let has_edit_args = get_key(args, EDIT_KEYS).is_some()
        || (get_key(args, TARGET_KEYS).is_some() && get_key(args, REPLACEMENT_KEYS).is_some());
    let has_write_args = get_key(args, CONTENT_KEYS).is_some();

    if has_edit_args
        || matches!(
            name.as_str(),
            "edit_file" | "replace_file_content" | "multi_replace_file_content"
        )
    {
        return evaluate_edit_file(args, policy, max_file_bytes);
    }

    if has_write_args
        || matches!(
            name.as_str(),
            "write_file" | "write_to_file" | "create_file" | "append_file"
        )
    {
        return evaluate_write_file(&name, args, policy, max_file_bytes);
    }

    (PreToolUseOutput::allow(), HookMetrics::default(), None)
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
    get_key(args, PATH_KEYS).and_then(|(_, v)| v.as_str())
}

/// Returns true if `source` exceeds the default size cap or looks like a minified single-line bundle.
pub fn is_too_large_or_minified(source: &str) -> bool {
    is_too_large_or_minified_with_limit(source, MAX_HOOK_FILE_BYTES)
}

pub fn is_too_large_or_minified_with_limit(source: &str, max_file_bytes: u64) -> bool {
    if source.len() as u64 > max_file_bytes {
        return true;
    }
    let bytes = source.as_bytes();
    let mut line_start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i - line_start > MAX_SINGLE_LINE_BYTES {
                return true;
            }
            line_start = i + 1;
        }
    }
    bytes.len() - line_start > MAX_SINGLE_LINE_BYTES
}

type GuardResult = (PreToolUseOutput, HookMetrics, Option<UndoFileSnapshot>);

fn unavailable(policy: HookPolicy, metrics: HookMetrics) -> GuardResult {
    let decision = if policy == HookPolicy::Strict {
        PreToolUseOutput::deny("VALIDATION_UNAVAILABLE: cannot safely simulate this file operation. Use SymPatch with a fresh file hash.".into())
    } else {
        PreToolUseOutput::allow()
    };
    (decision, metrics, None)
}

fn validate_change(
    before: &str,
    after: &str,
    path: &str,
    lang: Language,
    policy: HookPolicy,
    limit: u64,
    mut metrics: HookMetrics,
) -> Option<GuardResult> {
    if is_too_large_or_minified_with_limit(after, limit) {
        metrics.skipped_large = true;
        return Some(unavailable(policy, metrics));
    }
    if policy == HookPolicy::Permissive {
        return None;
    }
    if (lang == Language::Json && is_jsonc_path(path))
        || (lang == Language::Yaml && is_yaml_template(after))
        || lang == Language::Markdown
    {
        return (policy == HookPolicy::Strict).then(|| unavailable(policy, metrics));
    }
    let Ok(errors) = check_syntax_errors(after, lang, path) else {
        return Some(unavailable(policy, metrics));
    };
    if !errors.is_empty() {
        let baseline = check_syntax_errors(before, lang, path).unwrap_or_default();
        let diff = diff_syntax_diagnostics(&baseline, &errors);
        if !diff.introduced.is_empty() {
            metrics.syntax_blocked = true;
            return Some((
                PreToolUseOutput::deny(format_syntax_deny(path, &diff.introduced)),
                metrics,
                None,
            ));
        }
    }
    None
}

fn evaluate_write_file(
    tool_name: &str,
    args: &Value,
    policy: HookPolicy,
    max_file_bytes: u64,
) -> (PreToolUseOutput, HookMetrics, Option<UndoFileSnapshot>) {
    let mut metrics = HookMetrics::default();
    let Some(path_str) = extract_path(args) else {
        return unavailable(policy, metrics);
    };
    let path = Path::new(path_str);
    let Some(lang) = Language::from_path(path) else {
        return (PreToolUseOutput::allow(), metrics, None);
    };

    let append = tool_name == "append_file"
        || get_key(args, &["Append", "append"])
            .and_then(|(_, v)| v.as_bool())
            .unwrap_or(false);

    let Some((content_key, content_val)) = get_key(args, CONTENT_KEYS) else {
        return unavailable(policy, metrics);
    };
    let Some(content) = content_val.as_str() else {
        return unavailable(policy, metrics);
    };

    if is_too_large_or_minified_with_limit(content, max_file_bytes) {
        metrics.skipped_large = true;
        if policy == HookPolicy::Strict {
            return (
                PreToolUseOutput::deny(format!(
                    "Blocked by sympatch PreToolUse strict policy (FILE_TOO_LARGE / VALIDATION_UNAVAILABLE): {path_str} exceeds {} B or minified line limit ({} B)",
                    max_file_bytes, MAX_SINGLE_LINE_BYTES
                )),
                metrics,
                None,
            );
        }
        return unavailable(policy, metrics);
    }

    let mut final_content = content.to_string();
    let mut overwritten = false;
    let Ok(existed_before) = path.try_exists() else {
        return unavailable(policy, metrics);
    };
    let mut existing_content: Option<String> = None;
    if existed_before
        && fs::metadata(path).is_ok_and(|m| m.len() <= max_file_bytes)
        && let Ok(existing) = fs::read_to_string(path)
    {
        let eol = detect_eol(&existing);
        if eol == Eol::Crlf && detect_eol(content) != Eol::Crlf && content.contains('\n') {
            final_content = normalize_eol(content, Eol::Crlf);
            overwritten = true;
            metrics.healed_eol += 1;
        }
        // Preserve leading UTF-8 BOM when overwriting an existing BOM file.
        if !append && existing.starts_with(UTF8_BOM) && !final_content.starts_with(UTF8_BOM) {
            final_content = format!("{UTF8_BOM}{final_content}");
            overwritten = true;
        }
        existing_content = Some(existing);
    }

    if existed_before && existing_content.is_none() {
        return unavailable(policy, metrics);
    }
    let write_arg = final_content.clone();
    if append && let Some(prev) = &existing_content {
        final_content.insert_str(0, prev);
    }
    if let Some(result) = validate_change(
        existing_content.as_deref().unwrap_or(""),
        &final_content,
        path_str,
        lang,
        policy,
        max_file_bytes,
        metrics,
    ) {
        return result;
    }

    // Build CAS undo snapshot for valid native writes (overwrites or brand-new file creations).
    // The host decides whether an overwrite is permitted. PostToolUse confirms
    // the actual result before this candidate becomes an undo entry.
    let undo_snapshot = if existed_before {
        if let Some(prev) = existing_content
            && prev != final_content
        {
            Some(UndoFileSnapshot {
                path: crate::merge::absolutize_path(path),
                before_hash: hash::file_hash(&prev),
                after_hash: hash::file_hash(&final_content),
                before_content: prev,
                after_content: Some(final_content.clone()),
                existed_before: true,
            })
        } else {
            None
        }
    } else {
        Some(UndoFileSnapshot {
            path: crate::merge::absolutize_path(path),
            before_hash: hash::file_hash(""),
            after_hash: hash::file_hash(&final_content),
            before_content: String::new(),
            after_content: Some(final_content.clone()),
            existed_before: false,
        })
    };

    if overwritten {
        let mut map = Map::new();
        map.insert(content_key.to_string(), Value::String(write_arg));
        return (
            PreToolUseOutput::allow_with_overwrite(map),
            metrics,
            undo_snapshot,
        );
    }

    (PreToolUseOutput::allow(), metrics, undo_snapshot)
}

fn evaluate_edit_file(
    args: &Value,
    policy: HookPolicy,
    max_file_bytes: u64,
) -> (PreToolUseOutput, HookMetrics, Option<UndoFileSnapshot>) {
    let mut metrics = HookMetrics::default();
    let Some(path_str) = extract_path(args) else {
        return unavailable(policy, metrics);
    };
    let path = Path::new(path_str);
    let Some(lang) = Language::from_path(path) else {
        return (PreToolUseOutput::allow(), metrics, None);
    };

    // Fast metadata size guard before reading file into memory.
    if fs::metadata(path).is_ok_and(|m| m.len() > max_file_bytes) {
        metrics.skipped_large = true;
        if policy == HookPolicy::Strict {
            return (
                PreToolUseOutput::deny(format!(
                    "Blocked by sympatch PreToolUse strict policy (FILE_TOO_LARGE): {path_str} exceeds {max_file_bytes} B"
                )),
                metrics,
                None,
            );
        }
        return unavailable(policy, metrics);
    }

    let Ok(disk_source) = fs::read_to_string(path) else {
        return unavailable(policy, metrics);
    };
    if is_too_large_or_minified_with_limit(&disk_source, max_file_bytes) {
        metrics.skipped_large = true;
        if policy == HookPolicy::Strict {
            return (
                PreToolUseOutput::deny(format!(
                    "Blocked by sympatch PreToolUse strict policy (VALIDATION_UNAVAILABLE): {path_str} appears minified (> {} B/line)",
                    MAX_SINGLE_LINE_BYTES
                )),
                metrics,
                None,
            );
        }
        return unavailable(policy, metrics);
    }
    let eol = detect_eol(&disk_source);

    struct EditItem {
        original: Map<String, Value>,
        target_key: &'static str,
        rep_key: &'static str,
        target: String,
        replacement: String,
    }

    let edits_field = get_key(args, EDIT_KEYS).and_then(|(k, v)| Some((k, v.as_array()?)));
    let (batch_key, items): (Option<&'static str>, Vec<EditItem>) =
        if let Some((ek, arr)) = edits_field {
            let mut v = Vec::with_capacity(arr.len());
            for item in arr {
                let Some((k1, tv)) = get_key(item, TARGET_KEYS) else {
                    return unavailable(policy, metrics);
                };
                let Some((k2, rv)) = get_key(item, REPLACEMENT_KEYS) else {
                    return unavailable(policy, metrics);
                };
                let (Some(t), Some(r)) = (tv.as_str(), rv.as_str()) else {
                    return unavailable(policy, metrics);
                };
                v.push(EditItem {
                    original: item.as_object().cloned().unwrap_or_default(),
                    target_key: k1,
                    rep_key: k2,
                    target: t.to_string(),
                    replacement: r.to_string(),
                });
            }
            (Some(ek), v)
        } else if let (Some((tk, tv)), Some((rk, rv))) =
            (get_key(args, TARGET_KEYS), get_key(args, REPLACEMENT_KEYS))
        {
            let (Some(t), Some(r)) = (tv.as_str(), rv.as_str()) else {
                return unavailable(policy, metrics);
            };
            (
                None,
                vec![EditItem {
                    original: Map::new(),
                    target_key: tk,
                    rep_key: rk,
                    target: t.to_string(),
                    replacement: r.to_string(),
                }],
            )
        } else {
            return unavailable(policy, metrics);
        };

    if items.is_empty() {
        return unavailable(policy, metrics);
    }

    // Reuse parsed line spans and tokens across all edits in a single `edit_file` call.
    let mut cache = DiskEditCache::new(&disk_source);
    let mut healed_pairs: Vec<(String, String)> = Vec::with_capacity(items.len());
    let mut any_healed = false;
    let mut all_matched = true;

    for item in &items {
        if let Some((ht, hr, kind)) =
            heal_edit_pair(&mut cache, &item.target, &item.replacement, eol, lang)
        {
            match kind {
                HealKind::None => {}
                HealKind::Eol => {
                    any_healed = true;
                    metrics.healed_eol += 1;
                }
                HealKind::Indent => {
                    any_healed = true;
                    metrics.healed_indent += 1;
                }
                HealKind::TokenStream => {
                    any_healed = true;
                    metrics.healed_tokens += 1;
                }
            }
            healed_pairs.push((ht, hr));
        } else {
            all_matched = false;
            healed_pairs.push((item.target.clone(), item.replacement.clone()));
        }
    }

    // If any edit in a multi-edit batch failed to match or overlapped, do not emit partial overwrites.
    if !all_matched {
        return unavailable(policy, HookMetrics::default());
    }
    let Some(simulated) = simulate_edit_file(&disk_source, &healed_pairs) else {
        return unavailable(policy, HookMetrics::default());
    };

    if let Some(result) = validate_change(
        &disk_source,
        &simulated,
        path_str,
        lang,
        policy,
        max_file_bytes,
        metrics,
    ) {
        return result;
    }

    let undo_snapshot = if simulated != disk_source {
        Some(UndoFileSnapshot {
            path: crate::merge::absolutize_path(path),
            before_hash: hash::file_hash(&disk_source),
            after_hash: hash::file_hash(&simulated),
            before_content: disk_source,
            after_content: Some(simulated),
            existed_before: true,
        })
    } else {
        None
    };

    if any_healed {
        let mut overwrite = Map::new();
        if let Some(ek) = batch_key {
            let edits_val: Vec<Value> = items
                .iter()
                .zip(healed_pairs)
                .map(|(item, (t, r))| {
                    let mut m = item.original.clone();
                    m.insert(item.target_key.to_string(), Value::String(t));
                    m.insert(item.rep_key.to_string(), Value::String(r));
                    Value::Object(m)
                })
                .collect();
            overwrite.insert(ek.to_string(), Value::Array(edits_val));
        } else {
            let (t, r) = healed_pairs.into_iter().next().unwrap();
            overwrite.insert(items[0].target_key.to_string(), Value::String(t));
            overwrite.insert(items[0].rep_key.to_string(), Value::String(r));
        }
        return (
            PreToolUseOutput::allow_with_overwrite(overwrite),
            metrics,
            undo_snapshot,
        );
    }

    (PreToolUseOutput::allow(), metrics, undo_snapshot)
}

/// Lazily caches disk line spans and token spans across all edits in a single `edit_file` call.
struct DiskEditCache<'a> {
    disk_source: &'a str,
    line_spans: Option<Vec<(usize, usize, usize)>>,
    tokens: Option<Vec<TokenSpan>>,
}

impl<'a> DiskEditCache<'a> {
    fn new(disk_source: &'a str) -> Self {
        Self {
            disk_source,
            line_spans: None,
            tokens: None,
        }
    }

    fn line_spans(&mut self) -> &[(usize, usize, usize)] {
        let src = self.disk_source;
        self.line_spans.get_or_insert_with(|| build_line_spans(src))
    }

    fn tokens(&mut self, lang: Language) -> &[TokenSpan] {
        let src = self.disk_source;
        self.tokens.get_or_insert_with(|| {
            let (has_bom, clean) = strip_utf8_bom(src);
            let mut toks = tokenize_with_spans(clean, lang);
            if has_bom {
                let shift = UTF8_BOM.len();
                for t in &mut toks {
                    t.start += shift;
                    t.end += shift;
                }
            }
            toks
        })
    }
}

fn build_line_spans(disk_source: &str) -> Vec<(usize, usize, usize)> {
    let mut line_spans = Vec::new();
    let bytes = disk_source.as_bytes();
    let mut start = if disk_source.starts_with(UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    };
    let mut i = start;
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
    line_spans
}

/// Attempt to match `(target, replacement)` against `disk_source`:
/// 1. Exact substring match (still normalizes replacement EOL if file is CRLF).
/// 2. EOL-only mismatch (`\r\n` vs `\n`).
/// 3. Unambiguous trimmed line-window match (indentation drift healing).
/// 4. Unambiguous token-stream match (formatter line-wrap / whitespace drift healing).
fn heal_edit_pair(
    cache: &mut DiskEditCache<'_>,
    target: &str,
    replacement: &str,
    eol: Eol,
    lang: Language,
) -> Option<(String, String, HealKind)> {
    if target.is_empty() {
        return None;
    }
    let disk_source = cache.disk_source;

    // 1. Exact match
    if disk_source.contains(target) {
        let norm_rep = normalize_eol(replacement, eol);
        let kind = if norm_rep != replacement {
            HealKind::Eol
        } else {
            HealKind::None
        };
        return Some((target.to_string(), norm_rep, kind));
    }

    // 2. EOL-only mismatch
    let norm_target = normalize_eol(target, eol);
    if norm_target != target && disk_source.contains(&norm_target) {
        let norm_rep = normalize_eol(replacement, eol);
        return Some((norm_target, norm_rep, HealKind::Eol));
    }

    // 3. Unambiguous trimmed-line window match (indentation drift healing)
    if let Some(matched_slice) = find_unique_indentation_drifted_slice(cache, target) {
        if matches!(lang, Language::Python | Language::Yaml | Language::Markdown) {
            let mut delta = None;
            for (a, b) in target.lines().zip(matched_slice.lines()) {
                if a.trim().is_empty() {
                    continue;
                }
                let ia = &a[..a.len() - a.trim_start().len()];
                let ib = &b[..b.len() - b.trim_start().len()];
                let d = ia.len() as isize - ib.len() as isize;
                if ia.contains('\t')
                    || ib.contains('\t')
                    || delta.replace(d).is_some_and(|prev| prev != d)
                {
                    return None;
                }
            }
            if lang == Language::Python
                && [target, replacement].iter().any(|s| {
                    s.contains('\n') && (s.contains("\"\"\"") || s.contains("\x27\x27\x27"))
                })
            {
                return None;
            }
        }
        let indent = first_non_empty_line_indent(matched_slice);
        let healed_rep =
            format_replacement_for_slice(matched_slice, replacement, Some(indent), eol);
        return Some((matched_slice.to_string(), healed_rep, HealKind::Indent));
    }

    // 4. Unambiguous token-stream match (only for languages where inter-token newlines are insignificant)
    if !lang.supports_token_stream_healing() {
        return None;
    }
    let token_match = find_unique_token_stream_slice(cache, target, lang)?;
    if lang == Language::Python {
        // A formatter may wrap an expression inside parentheses. Never join statements.
        for text in [token_match.slice, target] {
            let mut depth = 0i32;
            let mut end = 0;
            for token in tokenize_with_spans(text, lang) {
                if depth <= 0 && text[end..token.start].contains('\n') {
                    return None;
                }
                match &text[token.start..token.end] {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth -= 1,
                    _ => {}
                }
                end = token.end;
            }
        }
    }
    let healed_rep = format_replacement_for_slice(
        token_match.slice,
        replacement,
        token_match.align_indent,
        eol,
    );
    Some((
        token_match.slice.to_string(),
        healed_rep,
        HealKind::TokenStream,
    ))
}

fn first_non_empty_line_indent(slice: &str) -> &str {
    slice
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| {
            let len = l.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
            &l[..len]
        })
        .unwrap_or("")
}

fn format_replacement_for_slice(
    matched_slice: &str,
    replacement: &str,
    align_indent: Option<&str>,
    eol: Eol,
) -> String {
    if replacement.is_empty() {
        return String::new();
    }
    let body = match align_indent {
        Some(indent) => reindent_block(replacement, indent),
        None => replacement.to_string(),
    };
    let mut normalized = normalize_eol(&body, eol);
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
}

#[derive(Debug, Clone, Copy)]
struct TokenSpan {
    start: usize,
    end: usize,
}

struct TokenMatch<'a> {
    slice: &'a str,
    align_indent: Option<&'a str>,
}

/// Tokenize source code into exact byte spans while preserving whitespace significance inside
/// string literals and comments, and skipping insignificant inter-token whitespace/newlines.
fn tokenize_with_spans(src: &str, lang: Language) -> Vec<TokenSpan> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];

        // Skip insignificant horizontal/vertical whitespace.
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
            continue;
        }

        // Comments according to exact language rules (avoid treating `#` in Rust/C/C++/C#/CSS as comments).
        let hash_comment_lang = matches!(
            lang,
            Language::Python
                | Language::Toml
                | Language::Yaml
                | Language::Bash
                | Language::Ruby
                | Language::Php
        );
        let slash_line_comment_lang = matches!(
            lang,
            Language::Rust
                | Language::TypeScript
                | Language::Tsx
                | Language::JavaScript
                | Language::Jsx
                | Language::Go
                | Language::C
                | Language::Cpp
                | Language::Java
                | Language::CSharp
                | Language::Php
                | Language::Json
        );
        let c_block_comment_lang = slash_line_comment_lang || lang == Language::Css;

        // HTML comments `<!-- ... -->`.
        if lang == Language::Html && b == b'<' && i + 3 < len && &bytes[i..i + 4] == b"<!--" {
            let start = i;
            i += 4;
            while i + 2 < len && &bytes[i..i + 3] != b"-->" {
                i += 1;
            }
            i = if i + 2 < len { i + 3 } else { len };
            tokens.push(TokenSpan { start, end: i });
            continue;
        }

        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' && slash_line_comment_lang {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            let end = trim_trailing_horiz_ws(bytes, start, i);
            tokens.push(TokenSpan { start, end });
            continue;
        }
        if b == b'#' && hash_comment_lang {
            let start = i;
            i += 1;
            while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            let end = trim_trailing_horiz_ws(bytes, start, i);
            tokens.push(TokenSpan { start, end });
            continue;
        }

        // Block comments `/* ... */`.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' && c_block_comment_lang {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = if i + 1 < len { i + 2 } else { len };
            tokens.push(TokenSpan { start, end: i });
            continue;
        }

        // Python / TOML triple-quoted strings `"""..."""` or `'''...'''`.
        if matches!(lang, Language::Python | Language::Toml)
            && (b == b'"' || b == b'\'')
            && i + 2 < len
            && bytes[i + 1] == b
            && bytes[i + 2] == b
        {
            let start = i;
            let quote = b;
            i += 3;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if i + 2 < len
                    && bytes[i] == quote
                    && bytes[i + 1] == quote
                    && bytes[i + 2] == quote
                {
                    i += 3;
                    break;
                }
                i += 1;
            }
            tokens.push(TokenSpan { start, end: i });
            continue;
        }

        // Double-quoted or backtick string literal (preserves internal whitespace verbatim).
        if b == b'"' || b == b'`' {
            let start = i;
            let quote = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && quote != b'`' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if quote == b'`' && bytes[i] == b'\\' && lang != Language::Go && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(TokenSpan { start, end: i });
            continue;
        }

        // Single-quoted literal: handle Rust lifetimes (`'a`, `'_`, `'static`) vs char/string literals.
        if b == b'\'' {
            if lang == Language::Rust {
                if let Some(end) = scan_rust_char_literal(src, i) {
                    tokens.push(TokenSpan { start: i, end });
                    i = end;
                    continue;
                }
                // Lifetime tick `'` — emit as single punctuation token.
                tokens.push(TokenSpan {
                    start: i,
                    end: i + 1,
                });
                i += 1;
                continue;
            } else {
                let start = i;
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                tokens.push(TokenSpan { start, end: i });
                continue;
            }
        }

        // UTF-8 safe identifier / keyword / number or single punctuation char.
        let ch = src[i..].chars().next().unwrap();
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let next = src[i..].chars().next().unwrap();
                if next.is_alphanumeric() || next == '_' || next == '$' {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(TokenSpan { start, end: i });
        } else {
            let start = i;
            i += ch.len_utf8();
            tokens.push(TokenSpan { start, end: i });
        }
    }

    tokens
}

fn trim_trailing_horiz_ws(bytes: &[u8], start: usize, mut end: usize) -> usize {
    while end > start && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
        end -= 1;
    }
    end
}

/// If `src[start..]` starts with a valid Rust character literal (`'a'`, `'\n'`, `'\u{1F600}'`),
/// return its exclusive end byte offset; otherwise `None` (indicating a lifetime like `'a`).
fn scan_rust_char_literal(src: &str, start: usize) -> Option<usize> {
    let rest = &src[start + 1..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '\n' || first == '\r' || first == '\'' {
        return None;
    }
    if first == '\\' {
        // Escape sequence inside char literal: scan up to 16 chars on the same line for closing `'`.
        for (idx, c) in chars.take(16) {
            if c == '\n' || c == '\r' {
                return None;
            }
            if c == '\'' {
                return Some(start + 1 + idx + 1);
            }
        }
        None
    } else {
        let (idx, second) = chars.next()?;
        if second == '\'' {
            Some(start + 1 + idx + 1)
        } else {
            None
        }
    }
}

/// Find a unique contiguous token sequence in `disk_source` matching `target`'s token sequence.
/// Refuses targets with fewer than 3 tokens and refuses ambiguous matches (> 1 occurrence).
fn find_unique_token_stream_slice<'a>(
    cache: &mut DiskEditCache<'a>,
    target: &str,
    lang: Language,
) -> Option<TokenMatch<'a>> {
    let (_, clean_target) = strip_utf8_bom(target);
    let t_tokens = tokenize_with_spans(clean_target, lang);
    if t_tokens.len() < 3 {
        return None;
    }
    let disk_source = cache.disk_source;
    let d_tokens = cache.tokens(lang);
    let win = t_tokens.len();
    if win > d_tokens.len() {
        return None;
    }

    let mut matched_span: Option<(usize, usize)> = None;
    for start_idx in 0..=(d_tokens.len() - win) {
        let mut all_eq = true;
        for offset in 0..win {
            let dt = d_tokens[start_idx + offset];
            let tt = t_tokens[offset];
            if disk_source[dt.start..dt.end] != clean_target[tt.start..tt.end] {
                all_eq = false;
                break;
            }
        }
        if all_eq {
            if matched_span.is_some() {
                return None;
            }
            matched_span = Some((d_tokens[start_idx].start, d_tokens[start_idx + win - 1].end));
        }
    }

    let (raw_start, raw_end) = matched_span?;
    let line_start = line_start_offset(disk_source, raw_start);
    let starts_at_line_indent = disk_source[line_start..raw_start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t');

    let (slice_start, align_indent) = if starts_at_line_indent {
        (line_start, Some(&disk_source[line_start..raw_start]))
    } else {
        (raw_start, None)
    };

    let target_has_trailing_nl = target.ends_with('\n');
    let mut slice_end = raw_end;
    if target_has_trailing_nl && starts_at_line_indent {
        let rest = &disk_source[slice_end..];
        let ws_len = rest
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let after_ws = &rest[ws_len..];
        if after_ws.starts_with("\r\n") {
            slice_end += ws_len + 2;
        } else if after_ws.starts_with('\n') {
            slice_end += ws_len + 1;
        }
    }

    Some(TokenMatch {
        slice: &disk_source[slice_start..slice_end],
        align_indent,
    })
}

/// Find a unique contiguous line slice in `disk_source` whose trimmed lines match `target`.
fn find_unique_indentation_drifted_slice<'a>(
    cache: &mut DiskEditCache<'a>,
    target: &str,
) -> Option<&'a str> {
    let (_, clean_target) = strip_utf8_bom(target);
    let target_lf = clean_target.replace("\r\n", "\n").replace('\r', "\n");
    let target_has_trailing_nl = target_lf.ends_with('\n');
    let target_lines: Vec<&str> = target_lf
        .strip_suffix('\n')
        .unwrap_or(&target_lf)
        .split('\n')
        .collect();

    if target_lines.is_empty() || target_lines.iter().all(|l| l.trim().is_empty()) {
        return None;
    }

    let disk_source = cache.disk_source;
    let line_spans = cache.line_spans();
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
        let (out, metrics) = evaluate_pre_tool_use_json_with_metrics(&input.to_string());
        assert_eq!(out.decision, "deny");
        assert!(metrics.syntax_blocked);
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

        let (out, metrics) = evaluate_pre_tool_use_json_with_metrics(&input.to_string());
        assert_eq!(out.decision, "allow");
        assert_eq!(metrics.healed_indent, 1);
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
    fn token_stream_heals_formatter_line_wrapped_rust_block() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("fmt_wrap.rs");
        // Disk file formatted by rustfmt across multiple lines with lifetimes
        fs::write(
            &file,
            "pub fn pick<'a>(a: &'a str, b: &'a str) -> &'a str {\n    let res =\n        if a.len() >= b.len() {\n            a\n        } else {\n            b\n        };\n    res\n}\n",
        )
        .unwrap();

        // Agent passes single-line unwrapped Target!
        let input = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": file.to_str().unwrap(),
                    "Target": "let res = if a.len() >= b.len() { a } else { b };",
                    "Replacement": "let res = if a.len() > b.len() { a } else { b };"
                }
            }
        });

        let (out, metrics) = evaluate_pre_tool_use_json_with_metrics(&input.to_string());
        assert_eq!(out.decision, "allow");
        assert_eq!(metrics.healed_tokens, 1);
        let ov = out.overwrite.expect("expected token-stream overwrite");
        assert_eq!(
            ov["Target"].as_str().unwrap(),
            "    let res =\n        if a.len() >= b.len() {\n            a\n        } else {\n            b\n        };"
        );
        assert_eq!(
            ov["Replacement"].as_str().unwrap(),
            "    let res = if a.len() > b.len() { a } else { b };"
        );
    }

    #[test]
    fn token_stream_preserves_string_whitespace_and_rejects_ambiguity() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("strings.rs");
        fs::write(
            &file,
            "pub fn f() -> (&'static str, i32, i32) {\n    let msg = \"hello  world\";\n    let a = calc(1, 2);\n    let b = calc(1, 2);\n    (msg, a, b)\n}\n",
        )
        .unwrap();

        // 1. Different whitespace INSIDE string literal must NOT match!
        let str_mismatch = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": file.to_str().unwrap(),
                    "Target": "let msg = \"hello world\";",
                    "Replacement": "let msg = \"changed\";"
                }
            }
        });
        let (out, metrics) = evaluate_pre_tool_use_json_with_metrics(&str_mismatch.to_string());
        assert_eq!(out.decision, "allow");
        assert!(out.overwrite.is_none());
        assert_eq!(metrics.healed_tokens, 0);

        // 2. Ambiguous token sequence (calc(1, 2) appears twice) must NOT guess!
        let ambig = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": file.to_str().unwrap(),
                    "Target": "calc(\n 1,\n 2\n)",
                    "Replacement": "calc(3, 4)"
                }
            }
        });
        let (out2, metrics2) = evaluate_pre_tool_use_json_with_metrics(&ambig.to_string());
        assert_eq!(out2.decision, "allow");
        assert!(out2.overwrite.is_none());
        assert_eq!(metrics2.healed_tokens, 0);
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
        let (out, metrics) = evaluate_pre_tool_use_json_with_metrics(&good.to_string());
        assert_eq!(out.decision, "allow");
        assert_eq!(metrics.healed_eol, 1);
        let ov = out.overwrite.expect("expected CRLF preservation");
        assert!(ov["Content"].as_str().unwrap().contains("\r\n"));
    }
}

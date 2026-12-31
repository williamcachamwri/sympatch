use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SympatchError, diff_syntax_diagnostics};
use crate::hash;
use crate::history::{self, UndoFileSnapshot};
use crate::indent::{UTF8_BOM, detect_eol, normalize_eol, strip_utf8_bom};
use crate::lang::{
    ByteSpan, Language, check_syntax_errors, is_jsonc_path, is_yaml_template, parse_source,
};
use crate::merge::{absolutize_path, atomic_write_file, with_path_locks};
use crate::patch::{PatchOp, PatchOptions, apply_ops_in_memory, make_unified_diff, read_symbol};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveSymbolResult {
    pub symbol: String,
    pub from_path: String,
    pub to_path: String,
    pub to_created: bool,
    pub dry_run: bool,
    pub syntax_valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_id: Option<String>,
    pub from_diff: String,
    pub to_diff: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnusedImportFinding {
    pub binding: String,
    pub line: usize,
    pub statement: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnusedImportsReport {
    pub path: String,
    pub language: Language,
    pub resolution_mode: String,
    pub unused: Vec<UnusedImportFinding>,
    pub limitations: String,
}

/// Atomically move a symbol (with contiguous leading docs/attributes/decorators) from `from_path`
/// to `to_path` (creating `to_path` if absent), verifying differential syntax on both files under
/// canonical sorted advisory locks and durable WAL journaling.
pub fn move_symbol(
    from_path: &Path,
    to_path: &Path,
    symbol_query: &str,
    dry_run: bool,
    allow_syntax_errors: bool,
) -> Result<MoveSymbolResult> {
    if absolutize_path(from_path) == absolutize_path(to_path) {
        return Err(SympatchError::InvalidOperation {
            message: "from_path and to_path must be different files".into(),
        });
    }
    let from_lang =
        Language::from_path(from_path).ok_or_else(|| SympatchError::UnsupportedLanguage {
            path: from_path.display().to_string(),
        })?;
    let to_lang =
        Language::from_path(to_path).ok_or_else(|| SympatchError::UnsupportedLanguage {
            path: to_path.display().to_string(),
        })?;

    let lock_paths = vec![from_path.to_path_buf(), to_path.to_path_buf()];
    with_path_locks(&lock_paths, || {
        let from_label = from_path.display().to_string();
        let to_label = to_path.display().to_string();

        let from_orig = fs::read_to_string(from_path).map_err(|source| SympatchError::Io {
            path: from_label.clone(),
            source,
        })?;
        let sym_read = read_symbol(&from_orig, from_lang, &from_label, symbol_query, true)?;

        let deleted = apply_ops_in_memory(
            &from_orig,
            from_lang,
            &from_label,
            &[PatchOp::DeleteSymbol {
                symbol: sym_read.qualified_name.clone(),
                expected_symbol_hash: Some(sym_read.symbol_hash.clone()),
            }],
            &PatchOptions {
                allow_syntax_errors,
            },
        )?;

        let to_existed = to_path.exists();
        let to_orig = if to_existed {
            fs::read_to_string(to_path).map_err(|source| SympatchError::Io {
                path: to_label.clone(),
                source,
            })?
        } else {
            String::new()
        };

        let to_eol = if to_orig.is_empty() {
            detect_eol(&from_orig)
        } else {
            detect_eol(&to_orig)
        };
        let snippet_norm = normalize_eol(sym_read.source.trim_end_matches(['\r', '\n']), to_eol);
        let e = to_eol.as_str();
        let to_after = if to_orig.trim().is_empty() {
            format!("{snippet_norm}{e}")
        } else {
            let trimmed_end = to_orig.trim_end_matches(['\r', '\n']);
            format!("{trimmed_end}{e}{e}{snippet_norm}{e}")
        };

        // Differential syntax check on destination file before writing anything.
        let skip_to_syntax = (to_lang == Language::Json && is_jsonc_path(&to_label))
            || (to_lang == Language::Yaml && is_yaml_template(&to_after));
        let mut to_syntax_valid = true;
        if !skip_to_syntax {
            let after_errs = check_syntax_errors(&to_after, to_lang, &to_label)?;
            to_syntax_valid = after_errs.is_empty();
            if !allow_syntax_errors && !after_errs.is_empty() {
                let before_errs = if to_orig.is_empty() {
                    Vec::new()
                } else {
                    check_syntax_errors(&to_orig, to_lang, &to_label)?
                };
                let d = diff_syntax_diagnostics(&before_errs, &after_errs);
                if !d.introduced.is_empty() {
                    return Err(SympatchError::SyntaxErrorIntroduced {
                        path: to_label,
                        errors: d.introduced,
                    });
                }
            }
        }

        let from_after = deleted.patched_source;
        let from_diff = make_unified_diff(&from_orig, &from_after, &from_label);
        let to_diff = make_unified_diff(&to_orig, &to_after, &to_label);

        let mut undo_id = None;
        if !dry_run {
            let snaps = vec![
                UndoFileSnapshot {
                    path: absolutize_path(from_path),
                    before_hash: hash::file_hash(&from_orig),
                    after_hash: hash::file_hash(&from_after),
                    before_content: from_orig.clone(),
                    after_content: Some(from_after.clone()),
                    existed_before: true,
                },
                UndoFileSnapshot {
                    path: absolutize_path(to_path),
                    before_hash: hash::file_hash(&to_orig),
                    after_hash: hash::file_hash(&to_after),
                    before_content: to_orig.clone(),
                    after_content: Some(to_after.clone()),
                    existed_before: to_existed,
                },
            ];
            let wal_tx = history::begin_wal_transaction(snaps, None);
            if let Err(err) = atomic_write_file(from_path, &from_after) {
                if let Some(ref tx) = wal_tx {
                    history::abort_wal_transaction(tx, true);
                }
                return Err(err);
            }
            if let Err(err) = atomic_write_file(to_path, &to_after) {
                let rb = atomic_write_file(from_path, &from_orig);
                let tx_label = wal_tx.clone().unwrap_or_else(|| "<no-wal>".into());
                if let Some(ref tx) = wal_tx {
                    history::abort_wal_transaction(tx, rb.is_ok());
                }
                if rb.is_err() {
                    return Err(SympatchError::RollbackFailed {
                        tx_id: tx_label,
                        rolled_back: Vec::new(),
                        failed_paths: vec![from_label],
                        reason: format!(
                            "move_symbol write to '{to_label}' failed ({err}) and rollback failed"
                        ),
                    });
                }
                return Err(err);
            }
            undo_id = wal_tx.and_then(|tx| history::commit_wal_transaction(&tx));
        }

        Ok(MoveSymbolResult {
            symbol: sym_read.qualified_name,
            from_path: from_label,
            to_path: to_label,
            to_created: !to_existed,
            dry_run,
            syntax_valid: deleted.syntax_valid && to_syntax_valid,
            undo_id,
            from_diff,
            to_diff,
        })
    })
}

/// Deduplicate and sort contiguous top-level import blocks (preserving UTF-8 BOM, EOL,
/// language headers, and blank-line group boundaries).
pub fn organize_imports_in_source(source: &str, lang: Language) -> Result<String> {
    if matches!(
        lang,
        Language::Json
            | Language::Toml
            | Language::Yaml
            | Language::Markdown
            | Language::Html
            | Language::Css
    ) {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "organize_imports is not supported for {} files",
                lang.as_str()
            ),
        });
    }

    let eol = detect_eol(source);
    let e = eol.as_str();
    let (has_bom, clean) = strip_utf8_bom(source);
    let trailing_nl = clean.ends_with('\n');

    if lang == Language::Go {
        return Ok(organize_go_imports(clean, has_bom, e, trailing_nl));
    }

    let lines: Vec<&str> = clean.lines().collect();
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        if is_single_line_sortable_import(lines[i], lang) {
            let mut block: Vec<String> = Vec::new();
            while i < lines.len() && is_single_line_sortable_import(lines[i], lang) {
                block.push(lines[i].to_string());
                i += 1;
            }
            let mut seen = BTreeSet::new();
            let mut deduped: Vec<String> = Vec::with_capacity(block.len());
            for stmt in block {
                let norm: String = stmt.split_whitespace().collect::<Vec<_>>().join(" ");
                if seen.insert(norm) {
                    deduped.push(stmt);
                }
            }
            deduped.sort_by_key(|s| s.trim().to_ascii_lowercase());
            out_lines.extend(deduped);
        } else {
            out_lines.push(lines[i].to_string());
            i += 1;
        }
    }

    let mut rebuilt = String::with_capacity(source.len());
    if has_bom {
        rebuilt.push_str(UTF8_BOM);
    }
    rebuilt.push_str(&out_lines.join(e));
    if trailing_nl && !rebuilt.ends_with('\n') {
        rebuilt.push_str(e);
    }
    Ok(rebuilt)
}

fn organize_go_imports(clean: &str, has_bom: bool, e: &str, trailing_nl: bool) -> String {
    let lines: Vec<&str> = clean.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.starts_with("import (") || t == "import(" {
            out.push(lines[i].to_string());
            i += 1;
            let mut group: Vec<String> = Vec::new();
            while i < lines.len() && lines[i].trim() != ")" {
                let inner = lines[i].trim();
                if inner.is_empty() {
                    flush_go_group(&mut group, &mut out);
                    out.push(String::new());
                } else if inner.starts_with("//") {
                    flush_go_group(&mut group, &mut out);
                    out.push(lines[i].to_string());
                } else {
                    group.push(lines[i].to_string());
                }
                i += 1;
            }
            flush_go_group(&mut group, &mut out);
            if i < lines.len() {
                out.push(lines[i].to_string());
                i += 1;
            }
        } else {
            out.push(lines[i].to_string());
            i += 1;
        }
    }
    let mut rebuilt = String::with_capacity(clean.len() + 4);
    if has_bom {
        rebuilt.push_str(UTF8_BOM);
    }
    rebuilt.push_str(&out.join(e));
    if trailing_nl && !rebuilt.ends_with('\n') {
        rebuilt.push_str(e);
    }
    rebuilt
}

fn flush_go_group(group: &mut Vec<String>, out: &mut Vec<String>) {
    if group.is_empty() {
        return;
    }
    let mut seen = BTreeSet::new();
    let mut deduped = Vec::new();
    for g in group.drain(..) {
        let norm: String = g.split_whitespace().collect::<Vec<_>>().join(" ");
        if seen.insert(norm) {
            deduped.push(g);
        }
    }
    deduped.sort_by_key(|s| s.trim().to_ascii_lowercase());
    out.extend(deduped);
}

fn is_single_line_sortable_import(line: &str, lang: Language) -> bool {
    if line.starts_with([' ', '\t']) {
        return false;
    }
    let t = line.trim();
    match lang {
        Language::Rust => {
            (t.starts_with("use ") || t.starts_with("pub use ") || t.starts_with("pub(crate) use "))
                && t.ends_with(';')
        }
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
            t.starts_with("import ") && !t.contains('{')
                || (t.starts_with("import ") && t.contains('}'))
        }
        Language::Python => {
            (t.starts_with("import ") || t.starts_with("from ")) && !t.contains('(')
        }
        Language::C | Language::Cpp => t.starts_with("#include"),
        Language::Java => t.starts_with("import ") && t.ends_with(';'),
        Language::CSharp => {
            t.starts_with("using ")
                && !t.starts_with("using (")
                && !t.starts_with("using(")
                && t.ends_with(';')
        }
        Language::Php => t.starts_with("use ") && t.ends_with(';'),
        Language::Ruby => t.starts_with("require ") || t.starts_with("require_relative "),
        _ => false,
    }
}

/// Detect likely unused imported bindings via structural Tree-sitter AST identifier scanning.
/// Explicitly skips re-exports (`pub use`), wildcards (`*`), side-effect imports, and `_`.
pub fn detect_unused_imports(path: &Path) -> Result<UnusedImportsReport> {
    let lang = Language::from_path(path).ok_or_else(|| SympatchError::UnsupportedLanguage {
        path: path.display().to_string(),
    })?;
    if lang.ts_language().is_none() {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "detect_unused_imports requires a Tree-sitter code language, got {}",
                lang.as_str()
            ),
        });
    }
    let label = path.display().to_string();
    let source = fs::read_to_string(path).map_err(|source| SympatchError::Io {
        path: label.clone(),
        source,
    })?;
    detect_unused_imports_in_source(&source, lang, &label)
}

pub fn detect_unused_imports_in_source(
    source: &str,
    lang: Language,
    path_label: &str,
) -> Result<UnusedImportsReport> {
    let (_, clean) = strip_utf8_bom(source);
    let tree = parse_source(clean, lang, path_label)?;

    // 1. Collect imported bindings along with their import-statement byte spans.
    let mut bindings: Vec<(String, usize, String, ByteSpan)> = Vec::new();
    let mut byte_pos = 0usize;
    for (idx, raw_line) in clean.split_inclusive('\n').enumerate() {
        let line_no = idx + 1;
        let line_span = ByteSpan {
            start: byte_pos,
            end: byte_pos + raw_line.len(),
        };
        byte_pos += raw_line.len();

        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.starts_with([' ', '\t']) && lang != Language::Go {
            continue;
        }
        for name in extract_imported_bindings(line, lang) {
            bindings.push((name, line_no, line.trim().to_string(), line_span));
        }
    }

    if bindings.is_empty() {
        return Ok(UnusedImportsReport {
            path: path_label.to_string(),
            language: lang,
            resolution_mode: "structural_ast".into(),
            unused: Vec::new(),
            limitations: "Structural AST identifier check; may flag trait imports used via method syntax or macro-generated references.".into(),
        });
    }

    // 2. Collect all AST identifier occurrences outside the import spans.
    let mut used_outside: BTreeSet<String> = BTreeSet::new();
    let import_spans: Vec<ByteSpan> = bindings.iter().map(|(_, _, _, sp)| *sp).collect();

    let mut cursor = tree.walk();
    let mut visited_children = false;
    loop {
        let node = cursor.node();
        if !visited_children && is_ident_kind(node.kind()) {
            let s = node.start_byte();
            let en = node.end_byte();
            let inside_import = import_spans.iter().any(|sp| s >= sp.start && en <= sp.end);
            if !inside_import {
                used_outside.insert(clean[s..en].to_string());
            }
        }
        if !visited_children && cursor.goto_first_child() {
            visited_children = false;
            continue;
        }
        if cursor.goto_next_sibling() {
            visited_children = false;
            continue;
        }
        if !cursor.goto_parent() {
            break;
        }
        visited_children = true;
    }

    let mut unused = Vec::new();
    for (name, line_no, stmt, _) in bindings {
        if !used_outside.contains(&name) {
            unused.push(UnusedImportFinding {
                binding: name,
                line: line_no,
                statement: stmt,
            });
        }
    }

    Ok(UnusedImportsReport {
        path: path_label.to_string(),
        language: lang,
        resolution_mode: "structural_ast".into(),
        unused,
        limitations: "Structural AST identifier check; may flag trait imports used via method syntax or macro-generated references.".into(),
    })
}

fn is_ident_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "namespace_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "constant"
            | "name"
    )
}

fn extract_imported_bindings(line: &str, lang: Language) -> Vec<String> {
    let t = line.trim();
    let mut out = Vec::new();
    match lang {
        Language::Rust => {
            if !t.starts_with("use ") || !t.ends_with(';') {
                return out;
            }
            let body = t["use ".len()..t.len() - 1].trim();
            if body.contains('*') {
                return out;
            }
            if let Some(open) = body.find('{')
                && let Some(close) = body.rfind('}')
            {
                for item in body[open + 1..close].split(',') {
                    let it = item.trim();
                    if it.is_empty() || it == "self" {
                        continue;
                    }
                    let name = it.split(" as ").last().unwrap_or(it).trim();
                    if is_simple_ident(name) && name != "_" {
                        out.push(name.to_string());
                    }
                }
            } else {
                let last = body
                    .split(" as ")
                    .last()
                    .unwrap_or(body)
                    .rsplit("::")
                    .next()
                    .unwrap_or("")
                    .trim();
                if is_simple_ident(last) && last != "_" && last != "self" {
                    out.push(last.to_string());
                }
            }
        }
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
            if !t.starts_with("import ") || !t.contains(" from ") {
                return out;
            }
            let lhs = t.split(" from ").next().unwrap_or("");
            let spec = lhs
                .trim_start_matches("import")
                .trim()
                .trim_start_matches("type ")
                .trim();
            if spec.starts_with('*') {
                if let Some(alias) = spec.split(" as ").nth(1)
                    && is_simple_ident(alias.trim())
                {
                    out.push(alias.trim().to_string());
                }
                return out;
            }
            if let Some(open) = spec.find('{')
                && let Some(close) = spec.rfind('}')
            {
                let before = spec[..open].trim().trim_end_matches(',').trim();
                if is_simple_ident(before) {
                    out.push(before.to_string());
                }
                for item in spec[open + 1..close].split(',') {
                    let it = item.trim().trim_start_matches("type ").trim();
                    let name = it.split(" as ").last().unwrap_or(it).trim();
                    if is_simple_ident(name) {
                        out.push(name.to_string());
                    }
                }
            } else if is_simple_ident(spec) {
                out.push(spec.to_string());
            }
        }
        Language::Python => {
            if let Some(rest) = t.strip_prefix("import ") {
                for item in rest.split(',') {
                    let it = item.trim();
                    let name = if let Some(alias) = it.split(" as ").nth(1) {
                        alias.trim()
                    } else {
                        it.split('.').next().unwrap_or("").trim()
                    };
                    if is_simple_ident(name) {
                        out.push(name.to_string());
                    }
                }
            } else if t.starts_with("from ")
                && let Some(rest) = t.split(" import ").nth(1)
                && !rest.contains('*')
            {
                let cleaned = rest.trim().trim_matches(|c| c == '(' || c == ')');
                for item in cleaned.split(',') {
                    let it = item.trim();
                    let name = it.split(" as ").last().unwrap_or(it).trim();
                    if is_simple_ident(name) {
                        out.push(name.to_string());
                    }
                }
            }
        }
        Language::Go => {
            let trimmed = t.strip_prefix("import ").unwrap_or(t).trim();
            if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() > 2 {
                let inner = &trimmed[1..trimmed.len() - 1];
                let pkg = inner.rsplit('/').next().unwrap_or("");
                if is_simple_ident(pkg) {
                    out.push(pkg.to_string());
                }
            } else if let Some((alias, path_part)) = trimmed.split_once(' ')
                && path_part.trim().starts_with('"')
                && is_simple_ident(alias.trim())
                && alias.trim() != "_"
            {
                out.push(alias.trim().to_string());
            }
        }
        Language::Java if t.starts_with("import ") && t.ends_with(';') && !t.contains('*') => {
            let body = t["import ".len()..t.len() - 1]
                .trim()
                .trim_start_matches("static ")
                .trim();
            let last = body.rsplit('.').next().unwrap_or("").trim();
            if is_simple_ident(last) {
                out.push(last.to_string());
            }
        }
        _ => {}
    }
    out
}

fn is_simple_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn organize_imports_deduplicates_and_sorts_preserving_bom_and_go_groups() {
        let rs = format!(
            "{UTF8_BOM}use std::sync::Arc;\nuse std::fmt;\nuse std::sync::Arc;\n\npub fn ok() {{}}\n"
        );
        let sorted = organize_imports_in_source(&rs, Language::Rust).unwrap();
        assert!(sorted.starts_with(UTF8_BOM));
        assert!(sorted.contains("use std::fmt;\nuse std::sync::Arc;\n\npub fn ok()"));

        let go = "package main\n\nimport (\n\t\"strings\"\n\t\"fmt\"\n\t\"strings\"\n)\n\nfunc main() {}\n";
        let sorted_go = organize_imports_in_source(go, Language::Go).unwrap();
        assert!(sorted_go.contains("import (\n\t\"fmt\"\n\t\"strings\"\n)"));
    }

    #[test]
    fn detect_unused_imports_finds_unused_and_keeps_used_and_pub_reexports() {
        let rs = "use std::fmt;\nuse std::path::PathBuf;\npub use std::sync::Arc;\n\npub fn make() -> PathBuf {\n    PathBuf::new()\n}\n";
        let report = detect_unused_imports_in_source(rs, Language::Rust, "u.rs").unwrap();
        assert_eq!(report.resolution_mode, "structural_ast");
        assert_eq!(report.unused.len(), 1);
        assert_eq!(report.unused[0].binding, "fmt");
    }
}

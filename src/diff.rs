use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::error::{DiagnosticDiff, Result, SympatchError, diff_syntax_diagnostics};
use crate::hash;
use crate::indent::strip_utf8_bom;
use crate::lang::{Language, Symbol, SymbolKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolChangeKind {
    Added,
    Removed,
    Modified,
    Renamed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolDiffEntry {
    pub change: SymbolChangeKind,
    pub kind: SymbolKind,
    pub qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_lines: Option<(usize, usize)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_lines: Option<(usize, usize)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_signature: Option<String>,
    pub signature_changed: bool,
    pub body_changed: bool,
    pub moved_lines: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructuralDiffReport {
    pub path: String,
    pub language: Language,
    /// Explicitly declares structural AST diff (not compiler/type-checked semantic diff).
    pub diff_mode: String,
    pub before_file_hash: String,
    pub after_file_hash: String,
    pub changed: bool,
    pub moved_unchanged_count: usize,
    pub imports: ImportDiff,
    pub diagnostics: DiagnosticDiff,
    pub symbols: Vec<SymbolDiffEntry>,
}

/// Compute a structural AST symbol + import + diagnostic diff between two versions of a file.
pub fn diff_source(
    before: &str,
    after: &str,
    lang: Language,
    path_label: &str,
) -> Result<StructuralDiffReport> {
    let before_out = cache::index_source_cached(before, lang, path_label)?;
    let after_out = cache::index_source_cached(after, lang, path_label)?;

    let before_map: HashMap<(String, usize), &Symbol> = before_out
        .symbols
        .iter()
        .map(|s| ((s.qualified_name.clone(), s.occurrence), s))
        .collect();
    let after_map: HashMap<(String, usize), &Symbol> = after_out
        .symbols
        .iter()
        .map(|s| ((s.qualified_name.clone(), s.occurrence), s))
        .collect();

    let mut entries = Vec::new();
    let mut removed_unmatched: Vec<&Symbol> = Vec::new();
    let mut added_unmatched: Vec<&Symbol> = Vec::new();
    let mut moved_unchanged_count = 0usize;

    for sym_a in &after_out.symbols {
        let key = (sym_a.qualified_name.clone(), sym_a.occurrence);
        if let Some(&sym_b) = before_map.get(&key) {
            if sym_b.symbol_hash == sym_a.symbol_hash {
                if sym_b.start_line != sym_a.start_line {
                    moved_unchanged_count += 1;
                }
            } else {
                let sig_changed = sym_b.signature != sym_a.signature;
                let body_changed =
                    normalized_body_hash(before, sym_b) != normalized_body_hash(after, sym_a);
                entries.push(SymbolDiffEntry {
                    change: SymbolChangeKind::Modified,
                    kind: sym_a.kind,
                    qualified_name: sym_a.qualified_name.clone(),
                    previous_name: None,
                    before_lines: Some((sym_b.start_line, sym_b.end_line)),
                    after_lines: Some((sym_a.start_line, sym_a.end_line)),
                    before_signature: Some(sym_b.signature.clone()),
                    after_signature: Some(sym_a.signature.clone()),
                    signature_changed: sig_changed,
                    body_changed,
                    moved_lines: sym_b.start_line != sym_a.start_line,
                });
            }
        } else {
            added_unmatched.push(sym_a);
        }
    }

    for sym_b in &before_out.symbols {
        let key = (sym_b.qualified_name.clone(), sym_b.occurrence);
        if !after_map.contains_key(&key) {
            removed_unmatched.push(sym_b);
        }
    }

    // Match structural renames: same SymbolKind and identical non-empty body hash.
    let mut matched_removed = vec![false; removed_unmatched.len()];
    let mut matched_added = vec![false; added_unmatched.len()];
    for (ai, sym_a) in added_unmatched.iter().enumerate() {
        let Some(body_a) = normalized_body_hash(after, sym_a) else {
            continue;
        };
        for (ri, sym_b) in removed_unmatched.iter().enumerate() {
            if matched_removed[ri] || sym_b.kind != sym_a.kind {
                continue;
            }
            if normalized_body_hash(before, sym_b).as_deref() == Some(body_a.as_str()) {
                matched_removed[ri] = true;
                matched_added[ai] = true;
                entries.push(SymbolDiffEntry {
                    change: SymbolChangeKind::Renamed,
                    kind: sym_a.kind,
                    qualified_name: sym_a.qualified_name.clone(),
                    previous_name: Some(sym_b.qualified_name.clone()),
                    before_lines: Some((sym_b.start_line, sym_b.end_line)),
                    after_lines: Some((sym_a.start_line, sym_a.end_line)),
                    before_signature: Some(sym_b.signature.clone()),
                    after_signature: Some(sym_a.signature.clone()),
                    signature_changed: sym_b.signature != sym_a.signature,
                    body_changed: false,
                    moved_lines: sym_b.start_line != sym_a.start_line,
                });
                break;
            }
        }
    }

    for (ri, sym_b) in removed_unmatched.iter().enumerate() {
        if !matched_removed[ri] {
            entries.push(SymbolDiffEntry {
                change: SymbolChangeKind::Removed,
                kind: sym_b.kind,
                qualified_name: sym_b.qualified_name.clone(),
                previous_name: None,
                before_lines: Some((sym_b.start_line, sym_b.end_line)),
                after_lines: None,
                before_signature: Some(sym_b.signature.clone()),
                after_signature: None,
                signature_changed: false,
                body_changed: false,
                moved_lines: false,
            });
        }
    }
    for (ai, sym_a) in added_unmatched.iter().enumerate() {
        if !matched_added[ai] {
            entries.push(SymbolDiffEntry {
                change: SymbolChangeKind::Added,
                kind: sym_a.kind,
                qualified_name: sym_a.qualified_name.clone(),
                previous_name: None,
                before_lines: None,
                after_lines: Some((sym_a.start_line, sym_a.end_line)),
                before_signature: None,
                after_signature: Some(sym_a.signature.clone()),
                signature_changed: false,
                body_changed: false,
                moved_lines: false,
            });
        }
    }

    let imports = diff_imports(before, after, lang);
    let diagnostics = diff_syntax_diagnostics(&before_out.syntax_errors, &after_out.syntax_errors);

    Ok(StructuralDiffReport {
        path: path_label.to_string(),
        language: lang,
        diff_mode: "structural_ast".into(),
        before_file_hash: before_out.file_hash.clone(),
        after_file_hash: after_out.file_hash.clone(),
        changed: before_out.file_hash != after_out.file_hash,
        moved_unchanged_count,
        imports,
        diagnostics,
        symbols: entries,
    })
}

/// Diff two files on disk (inferring language from `after_path`).
pub fn diff_files(before_path: &Path, after_path: &Path) -> Result<StructuralDiffReport> {
    let lang = Language::from_path(after_path)
        .or_else(|| Language::from_path(before_path))
        .ok_or_else(|| SympatchError::UnsupportedLanguage {
            path: after_path.display().to_string(),
        })?;
    let before = fs::read_to_string(before_path).map_err(|source| SympatchError::Io {
        path: before_path.display().to_string(),
        source,
    })?;
    let after = fs::read_to_string(after_path).map_err(|source| SympatchError::Io {
        path: after_path.display().to_string(),
        source,
    })?;
    diff_source(&before, &after, lang, &after_path.display().to_string())
}

fn normalized_body_hash(source: &str, sym: &Symbol) -> Option<String> {
    let span = sym.body_span?;
    if span.end <= span.start || span.end > source.len() {
        return None;
    }
    let body = source[span.start..span.end].trim();
    if body.is_empty() {
        return None;
    }
    Some(hash::symbol_hash(body))
}

pub(crate) fn extract_import_lines(source: &str, lang: Language) -> Vec<String> {
    let (_, clean) = strip_utf8_bom(source);
    let mut out = Vec::new();
    for line in clean.lines() {
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let t = line.trim();
        let is_imp = match lang {
            Language::Rust => {
                t.starts_with("use ")
                    || t.starts_with("pub use ")
                    || t.starts_with("pub(crate) use ")
            }
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
                t.starts_with("import ") || t.starts_with("export ") && t.contains(" from ")
            }
            Language::Python => t.starts_with("import ") || t.starts_with("from "),
            Language::Go => t.starts_with("import "),
            Language::C | Language::Cpp => t.starts_with("#include"),
            Language::Java => t.starts_with("import "),
            Language::CSharp => {
                t.starts_with("using ") && !t.starts_with("using (") && !t.starts_with("using(")
            }
            Language::Php => t.starts_with("use "),
            Language::Ruby => t.starts_with("require ") || t.starts_with("require_relative "),
            Language::Bash => t.starts_with("source ") || t.starts_with(". "),
            _ => false,
        };
        if is_imp {
            out.push(t.to_string());
        }
    }
    out
}

fn diff_imports(before: &str, after: &str, lang: Language) -> ImportDiff {
    let b: BTreeSet<String> = extract_import_lines(before, lang).into_iter().collect();
    let a: BTreeSet<String> = extract_import_lines(after, lang).into_iter().collect();
    ImportDiff {
        added: a.difference(&b).cloned().collect(),
        removed: b.difference(&a).cloned().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_diff_distinguishes_added_removed_modified_renamed_and_imports() {
        let before = "use std::io;\n\npub fn keep(x: i32) -> i32 {\n    x + 1\n}\n\npub fn old_name(a: i32) -> i32 {\n    let doubled = a * 2;\n    doubled + 1\n}\n\npub fn drop_me() {}\n";
        let after = "use std::io;\nuse std::fmt;\n\npub fn keep(x: i64) -> i64 {\n    x + 1\n}\n\npub fn new_name(a: i32) -> i32 {\n    let doubled = a * 2;\n    doubled + 1\n}\n\npub fn brand_new() -> bool {\n    true\n}\n";

        let report = diff_source(before, after, Language::Rust, "lib.rs").unwrap();
        assert_eq!(report.diff_mode, "structural_ast");
        assert!(report.changed);
        assert_eq!(report.imports.added, vec!["use std::fmt;"]);
        assert!(report.imports.removed.is_empty());

        let keep = report
            .symbols
            .iter()
            .find(|s| s.qualified_name == "keep")
            .unwrap();
        assert_eq!(keep.change, SymbolChangeKind::Modified);
        assert!(keep.signature_changed);
        assert!(!keep.body_changed);

        let renamed = report
            .symbols
            .iter()
            .find(|s| s.qualified_name == "new_name")
            .unwrap();
        assert_eq!(renamed.change, SymbolChangeKind::Renamed);
        assert_eq!(renamed.previous_name.as_deref(), Some("old_name"));

        assert!(
            report
                .symbols
                .iter()
                .any(|s| s.qualified_name == "drop_me" && s.change == SymbolChangeKind::Removed)
        );
        assert!(
            report
                .symbols
                .iter()
                .any(|s| s.qualified_name == "brand_new" && s.change == SymbolChangeKind::Added)
        );
    }
}

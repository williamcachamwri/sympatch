use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, SympatchError};
use crate::hash;
use crate::hook::MAX_HOOK_FILE_BYTES;
use crate::indent::{UTF8_BOM, strip_utf8_bom};
use crate::lang::{Language, Symbol, index_source, parse_source};

const DEFAULT_MAX_RESULTS: usize = 200;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    "__pycache__",
    "vendor",
    ".idea",
    ".vscode",
    "obj",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferenceHit {
    pub path: String,
    pub language: Language,
    pub file_hash: String,
    pub line: usize,
    pub column: usize,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing_symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing_symbol_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefsReport {
    pub root: String,
    pub identifier: String,
    pub files_scanned: usize,
    pub files_parsed: usize,
    pub total_hits: usize,
    pub truncated: bool,
    pub hits: Vec<ReferenceHit>,
}

/// Find exact AST identifier references across a file or directory tree.
///
/// Uses a fast byte-substring pre-filter before Tree-sitter parsing, skips comments and string
/// literals, and annotates every hit with its enclosing symbol and hashes for direct patching.
pub fn find_references(
    root: &Path,
    identifier: &str,
    max_results: Option<usize>,
) -> Result<RefsReport> {
    let ident = identifier.trim();
    if ident.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "identifier must not be empty".into(),
        });
    }
    if !root.exists() {
        return Err(SympatchError::Io {
            path: root.display().to_string(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "path not found"),
        });
    }

    let limit = max_results.unwrap_or(DEFAULT_MAX_RESULTS).max(1);
    let mut files = Vec::new();
    collect_candidate_files(root, &mut files);
    files.sort();

    let mut files_scanned = 0usize;
    let mut files_parsed = 0usize;
    let mut hits = Vec::new();
    let mut truncated = false;

    'outer: for file_path in files {
        let Some(lang) = Language::from_path(&file_path) else {
            continue;
        };
        if lang.ts_language().is_none() {
            continue;
        }
        if fs::metadata(&file_path).is_ok_and(|m| m.len() > MAX_HOOK_FILE_BYTES) {
            continue;
        }
        let Ok(source) = fs::read_to_string(&file_path) else {
            continue;
        };
        files_scanned += 1;

        // Fast SIMD substring pre-filter skips files that do not contain `ident` at all.
        if !source.contains(ident) {
            continue;
        }
        files_parsed += 1;

        let path_label = file_path.display().to_string();
        let (has_bom, clean) = strip_utf8_bom(&source);
        let bom_shift = if has_bom { UTF8_BOM.len() } else { 0 };

        let Ok(tree) = parse_source(clean, lang, &path_label) else {
            continue;
        };
        let mut outline_symbols: Option<Vec<Symbol>> = None;
        let mut file_hash_str: Option<String> = None;

        let mut cursor = tree.walk();
        let mut visited_children = false;
        loop {
            let node = cursor.node();
            if !visited_children
                && is_ref_identifier_kind(node.kind())
                && &clean[node.start_byte()..node.end_byte()] == ident
            {
                if hits.len() >= limit {
                    truncated = true;
                    break 'outer;
                }
                let symbols = outline_symbols.get_or_insert_with(|| {
                    index_source(&source, lang, &path_label)
                        .map(|o| o.symbols)
                        .unwrap_or_default()
                });
                let fh = file_hash_str.get_or_insert_with(|| hash::file_hash(&source));
                let pos = node.start_position();
                let abs_byte = node.start_byte() + bom_shift;
                let enclosing = find_innermost_enclosing(symbols, abs_byte);
                let snippet = clean
                    .lines()
                    .nth(pos.row)
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(140)
                    .collect();
                hits.push(ReferenceHit {
                    path: path_label.clone(),
                    language: lang,
                    file_hash: fh.clone(),
                    line: pos.row + 1,
                    column: pos.column + 1,
                    snippet,
                    enclosing_symbol: enclosing.map(|s| s.qualified_name.clone()),
                    enclosing_symbol_hash: enclosing.map(|s| s.symbol_hash.clone()),
                });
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
    }

    Ok(RefsReport {
        root: root.display().to_string(),
        identifier: ident.to_string(),
        files_scanned,
        files_parsed,
        total_hits: hits.len(),
        truncated,
        hits,
    })
}

fn collect_candidate_files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        out.push(path.to_path_buf());
        return;
    }
    let Ok(rd) = fs::read_dir(path) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(name) = p.file_name().and_then(|n| n.to_str())
                && IGNORED_DIRS.iter().any(|&ig| ig.eq_ignore_ascii_case(name))
            {
                continue;
            }
            collect_candidate_files(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

fn find_innermost_enclosing(symbols: &[Symbol], abs_byte: usize) -> Option<&Symbol> {
    symbols
        .iter()
        .filter(|s| abs_byte >= s.full_span.start && abs_byte < s.full_span.end)
        .min_by_key(|s| s.full_span.end - s.full_span.start)
}

fn is_ref_identifier_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "namespace_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "shorthand_field_identifier"
            | "constant"
            | "name"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn refs_finds_only_ast_identifiers_and_skips_comments_strings_and_ignored_dirs() {
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        let target_dir = dir.path().join("target");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        fs::write(
            src_dir.join("a.rs"),
            "// compute_tax in comment\npub fn compute_tax(x: i32) -> i32 {\n    let s = \"compute_tax\";\n    let compute_tax_extra = x;\n    let _ = (s, compute_tax_extra);\n    x * 2\n}\n",
        )
        .unwrap();
        fs::write(
            src_dir.join("b.rs"),
            "pub fn total(v: i32) -> i32 {\n    crate::a::compute_tax(v)\n}\n",
        )
        .unwrap();
        // Should be skipped because it's inside `target/`
        fs::write(target_dir.join("gen.rs"), "fn compute_tax() {}\n").unwrap();

        let report = find_references(dir.path(), "compute_tax", None).unwrap();
        assert_eq!(report.files_scanned, 2);
        assert_eq!(report.total_hits, 2);
        assert_eq!(
            report.hits[0].enclosing_symbol.as_deref(),
            Some("compute_tax")
        );
        assert_eq!(report.hits[1].enclosing_symbol.as_deref(), Some("total"));
    }
}

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SympatchError};
use crate::hash;
use crate::history::{self, UndoFileSnapshot};
use crate::hook::MAX_HOOK_FILE_BYTES;
use crate::indent::{UTF8_BOM, strip_utf8_bom};
use crate::lang::{
    ByteSpan, Language, Symbol, check_syntax_errors, index_source, is_jsonc_path, is_yaml_template,
    parse_source,
};
use crate::merge::{absolutize_path, atomic_write_file, with_path_locks};
use crate::patch::make_unified_diff;

const DEFAULT_MAX_RESULTS: usize = 200;
const DEFAULT_MAX_RENAME_FILES: usize = 200;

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

fn default_true() -> bool {
    true
}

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRenameRequest {
    pub root: PathBuf,
    pub identifier: String,
    pub new_name: String,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub allow_syntax_errors: bool,
    #[serde(default)]
    pub max_files: Option<usize>,
    #[serde(default = "default_true")]
    pub respect_gitignore: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRenameFileResult {
    pub path: String,
    pub language: Language,
    pub occurrences_renamed: usize,
    pub before_file_hash: String,
    pub after_file_hash: String,
    pub diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRenameResult {
    pub root: String,
    pub identifier: String,
    pub new_name: String,
    pub dry_run: bool,
    pub files_scanned: usize,
    pub files_modified: usize,
    pub total_occurrences_renamed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_id: Option<String>,
    pub results: Vec<ProjectRenameFileResult>,
}

/// Find exact AST identifier references across a file or directory tree (respecting `.gitignore`).
pub fn find_references(
    root: &Path,
    identifier: &str,
    max_results: Option<usize>,
) -> Result<RefsReport> {
    find_references_with_options(root, identifier, max_results, true)
}

/// Find exact AST identifier references across a file or directory tree in parallel.
///
/// Respects `.gitignore` (when `respect_gitignore == true`) plus common build directories,
/// uses a fast substring pre-filter before Tree-sitter parsing, skips comments and string
/// literals, and annotates every hit with its enclosing symbol and hashes for direct patching.
pub fn find_references_with_options(
    root: &Path,
    identifier: &str,
    max_results: Option<usize>,
    respect_gitignore: bool,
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
    let mut files = collect_candidate_files(root, respect_gitignore);
    files.sort();

    let (files_scanned, files_parsed, mut hits) = scan_files_parallel(&files, ident);

    // Deterministic ordering independent of thread completion timing.
    hits.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.column.cmp(&b.column))
    });

    let truncated = hits.len() > limit;
    if truncated {
        hits.truncate(limit);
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

/// Atomically rename an exact Tree-sitter AST identifier across all matching files under `root`.
///
/// Skips comments, string literals, `.gitignore`d files, and build directories; locks all affected
/// files in canonical order, validates syntax in memory across every file before writing, rolls
/// back on mid-commit I/O errors, and records one unified CAS undo entry.
pub fn rename_project(req: &ProjectRenameRequest) -> Result<ProjectRenameResult> {
    let old_ident = req.identifier.trim();
    let new_ident = req.new_name.trim();
    if old_ident.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "identifier must not be empty".into(),
        });
    }
    if !is_valid_identifier(new_ident) {
        return Err(SympatchError::InvalidOperation {
            message: format!("invalid identifier for rename: '{new_ident}'"),
        });
    }
    if old_ident == new_ident {
        return Err(SympatchError::InvalidOperation {
            message: format!("identifier and new_name are identical ('{old_ident}')"),
        });
    }
    if !req.root.exists() {
        return Err(SympatchError::Io {
            path: req.root.display().to_string(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "path not found"),
        });
    }

    let max_files = req.max_files.unwrap_or(DEFAULT_MAX_RENAME_FILES).max(1);
    let mut candidate_files = collect_candidate_files(&req.root, req.respect_gitignore);
    candidate_files.sort();

    // Phase 0: Parallel pre-scan to identify affected files (without holding locks yet).
    let (files_scanned, affected_paths) = find_affected_files_parallel(&candidate_files, old_ident);
    if affected_paths.len() > max_files {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "rename_project matched {} files (exceeds max_files={max_files}); narrow root or increase max_files",
                affected_paths.len()
            ),
        });
    }

    if affected_paths.is_empty() {
        return Ok(ProjectRenameResult {
            root: req.root.display().to_string(),
            identifier: old_ident.to_string(),
            new_name: new_ident.to_string(),
            dry_run: req.dry_run,
            files_scanned,
            files_modified: 0,
            total_occurrences_renamed: 0,
            undo_id: None,
            results: Vec::new(),
        });
    }

    // Phase 1 & 2: Acquire canonical OS advisory locks across ALL affected files, re-read & verify
    // syntax in memory (zero TOCTOU race), then commit atomically with rollback + unified undo.
    with_path_locks(&affected_paths, || {
        struct PlannedRename {
            path: PathBuf,
            lang: Language,
            original: String,
            patched: String,
            before_hash: String,
            after_hash: String,
            occurrences: usize,
            diff: String,
        }

        let mut plans: Vec<PlannedRename> = Vec::with_capacity(affected_paths.len());
        for path in &affected_paths {
            let Some(lang) = Language::from_path(path) else {
                continue;
            };
            if lang.ts_language().is_none() {
                continue;
            }
            let path_label = path.display().to_string();
            let original = fs::read_to_string(path).map_err(|source| SympatchError::Io {
                path: path_label.clone(),
                source,
            })?;
            let spans = collect_identifier_spans(&original, lang, &path_label, old_ident);
            if spans.is_empty() {
                continue;
            }

            let mut patched = original.clone();
            let mut sorted_spans = spans;
            sorted_spans.sort_by_key(|s| std::cmp::Reverse(s.start));
            let occurrences = sorted_spans.len();
            for span in sorted_spans {
                patched.replace_range(span.start..span.end, new_ident);
            }

            // Syntax verification before touching any file on disk.
            let skip_syntax = (lang == Language::Json && is_jsonc_path(&path_label))
                || (lang == Language::Yaml && is_yaml_template(&patched));
            if !req.allow_syntax_errors && !skip_syntax {
                let after_errors = check_syntax_errors(&patched, lang, &path_label)?;
                if !after_errors.is_empty() {
                    let before_errors = check_syntax_errors(&original, lang, &path_label)?.len();
                    if after_errors.len() > before_errors {
                        return Err(SympatchError::SyntaxErrorIntroduced {
                            path: path_label,
                            errors: after_errors,
                        });
                    }
                }
            }

            let before_hash = hash::file_hash(&original);
            let after_hash = hash::file_hash(&patched);
            let diff = make_unified_diff(&original, &patched, &path_label);
            plans.push(PlannedRename {
                path: path.clone(),
                lang,
                original,
                patched,
                before_hash,
                after_hash,
                occurrences,
                diff,
            });
        }

        let mut undo_id = None;
        if !req.dry_run && !plans.is_empty() {
            let mut written: Vec<usize> = Vec::with_capacity(plans.len());
            for (idx, plan) in plans.iter().enumerate() {
                if let Err(err) = atomic_write_file(&plan.path, &plan.patched) {
                    for &prev in written.iter().rev() {
                        let _ = atomic_write_file(&plans[prev].path, &plans[prev].original);
                    }
                    return Err(err);
                }
                written.push(idx);
            }

            let snapshots: Vec<UndoFileSnapshot> = plans
                .iter()
                .map(|p| UndoFileSnapshot {
                    path: absolutize_path(&p.path),
                    before_hash: p.before_hash.clone(),
                    after_hash: p.after_hash.clone(),
                    before_content: p.original.clone(),
                    existed_before: true,
                })
                .collect();
            undo_id = history::record_transaction(snapshots);
        }

        let total_occurrences_renamed: usize = plans.iter().map(|p| p.occurrences).sum();
        let files_modified = if req.dry_run { 0 } else { plans.len() };
        let results: Vec<ProjectRenameFileResult> = plans
            .into_iter()
            .map(|p| ProjectRenameFileResult {
                path: p.path.display().to_string(),
                language: p.lang,
                occurrences_renamed: p.occurrences,
                before_file_hash: p.before_hash,
                after_file_hash: p.after_hash,
                diff: p.diff,
            })
            .collect();

        Ok(ProjectRenameResult {
            root: req.root.display().to_string(),
            identifier: old_ident.to_string(),
            new_name: new_ident.to_string(),
            dry_run: req.dry_run,
            files_scanned,
            files_modified,
            total_occurrences_renamed,
            undo_id,
            results,
        })
    })
}

fn scan_files_parallel(files: &[PathBuf], ident: &str) -> (usize, usize, Vec<ReferenceHit>) {
    let workers = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    if files.len() < 4 || workers == 1 {
        return scan_chunk(files, ident);
    }

    let chunk_size = files.len().div_ceil(workers);
    thread::scope(|s| {
        let handles: Vec<_> = files
            .chunks(chunk_size)
            .map(|chunk| s.spawn(move || scan_chunk(chunk, ident)))
            .collect();

        let mut total_scanned = 0usize;
        let mut total_parsed = 0usize;
        let mut all_hits = Vec::new();
        for h in handles {
            if let Ok((sc, pa, hits)) = h.join() {
                total_scanned += sc;
                total_parsed += pa;
                all_hits.extend(hits);
            }
        }
        (total_scanned, total_parsed, all_hits)
    })
}

fn scan_chunk(files: &[PathBuf], ident: &str) -> (usize, usize, Vec<ReferenceHit>) {
    let mut files_scanned = 0usize;
    let mut files_parsed = 0usize;
    let mut hits = Vec::new();

    for file_path in files {
        let Some(lang) = Language::from_path(file_path) else {
            continue;
        };
        if lang.ts_language().is_none() {
            continue;
        }
        if fs::metadata(file_path).is_ok_and(|m| m.len() > MAX_HOOK_FILE_BYTES) {
            continue;
        }
        let Ok(source) = fs::read_to_string(file_path) else {
            continue;
        };
        files_scanned += 1;

        // Fast substring pre-filter skips files that do not contain `ident` at all.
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

    (files_scanned, files_parsed, hits)
}

fn find_affected_files_parallel(files: &[PathBuf], ident: &str) -> (usize, Vec<PathBuf>) {
    let workers = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    if files.len() < 4 || workers == 1 {
        return find_affected_chunk(files, ident);
    }

    let chunk_size = files.len().div_ceil(workers);
    thread::scope(|s| {
        let handles: Vec<_> = files
            .chunks(chunk_size)
            .map(|chunk| s.spawn(move || find_affected_chunk(chunk, ident)))
            .collect();

        let mut total_scanned = 0usize;
        let mut affected = Vec::new();
        for h in handles {
            if let Ok((sc, paths)) = h.join() {
                total_scanned += sc;
                affected.extend(paths);
            }
        }
        affected.sort();
        (total_scanned, affected)
    })
}

fn find_affected_chunk(files: &[PathBuf], ident: &str) -> (usize, Vec<PathBuf>) {
    let mut scanned = 0usize;
    let mut affected = Vec::new();
    for file_path in files {
        let Some(lang) = Language::from_path(file_path) else {
            continue;
        };
        if lang.ts_language().is_none() {
            continue;
        }
        if fs::metadata(file_path).is_ok_and(|m| m.len() > MAX_HOOK_FILE_BYTES) {
            continue;
        }
        let Ok(source) = fs::read_to_string(file_path) else {
            continue;
        };
        scanned += 1;
        if !source.contains(ident) {
            continue;
        }
        let label = file_path.display().to_string();
        if !collect_identifier_spans(&source, lang, &label, ident).is_empty() {
            affected.push(file_path.clone());
        }
    }
    (scanned, affected)
}

fn collect_identifier_spans(
    source: &str,
    lang: Language,
    path_label: &str,
    ident: &str,
) -> Vec<ByteSpan> {
    let (has_bom, clean) = strip_utf8_bom(source);
    let bom_shift = if has_bom { UTF8_BOM.len() } else { 0 };
    let Ok(tree) = parse_source(clean, lang, path_label) else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    let mut cursor = tree.walk();
    let mut visited_children = false;
    loop {
        let node = cursor.node();
        if !visited_children
            && is_ref_identifier_kind(node.kind())
            && &clean[node.start_byte()..node.end_byte()] == ident
        {
            spans.push(ByteSpan {
                start: node.start_byte() + bom_shift,
                end: node.end_byte() + bom_shift,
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
    spans
}

fn collect_candidate_files(root: &Path, respect_gitignore: bool) -> Vec<PathBuf> {
    if root.is_file() {
        return vec![root.to_path_buf()];
    }
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .ignore(false)
        .git_global(false)
        .git_ignore(respect_gitignore)
        .git_exclude(respect_gitignore)
        .parents(respect_gitignore)
        .require_git(false)
        .filter_entry(|entry| {
            if entry.depth() > 0
                && entry.file_type().is_some_and(|ft| ft.is_dir())
                && let Some(name) = entry.file_name().to_str()
                && IGNORED_DIRS.iter().any(|&ig| ig.eq_ignore_ascii_case(name))
            {
                return false;
            }
            true
        });

    let mut out = Vec::new();
    for entry in builder.build().flatten() {
        if entry.file_type().is_some_and(|ft| ft.is_file()) {
            out.push(entry.into_path());
        }
    }
    out
}

fn find_innermost_enclosing(symbols: &[Symbol], abs_byte: usize) -> Option<&Symbol> {
    symbols
        .iter()
        .filter(|s| abs_byte >= s.full_span.start && abs_byte < s.full_span.end)
        .min_by_key(|s| s.full_span.end - s.full_span.start)
}

fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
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

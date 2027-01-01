use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::diff::extract_import_lines;
use crate::error::{Result, SympatchError};
use crate::lang::{Language, resolve_symbol};
use crate::patch::read_symbol;
use crate::refs::find_references_paginated;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactLocation {
    pub path: String,
    pub line: usize,
    pub column: usize,
    pub file_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing_symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing_symbol_hash: Option<String>,
    pub snippet: String,
    pub confidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactReport {
    pub completeness: crate::refs::SearchCompleteness,
    pub files_failed: usize,
    pub root: String,
    pub identifier: String,
    /// Explicitly declares structural AST resolution (dynamic dispatch/reflection/overloads are potential).
    pub resolution_mode: String,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub total_references: usize,
    pub definitions: Vec<ImpactLocation>,
    pub callers: Vec<ImpactLocation>,
    pub affected_test_files: Vec<String>,
    pub limitations: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelatedContextItem {
    pub path: String,
    pub qualified_name: String,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
    pub file_hash: String,
    pub symbol_hash: String,
    pub relation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBundle {
    pub completeness: crate::refs::SearchCompleteness,
    pub omitted_imports: usize,
    pub path: String,
    pub language: Language,
    pub file_hash: String,
    pub target_symbol: String,
    pub target_symbol_hash: String,
    pub target_lines: (usize, usize),
    pub imports: Vec<String>,
    pub target_source: String,
    pub related_callers: Vec<RelatedContextItem>,
    pub omitted_callers: usize,
    pub total_bytes: usize,
    /// Clearly labeled approximate char/4 heuristic (NOT a model-specific BPE tokenizer count).
    pub estimated_tokens_heuristic: usize,
    pub max_bytes: usize,
    pub resolution_mode: String,
}

fn is_test_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("/__tests__/")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.py")
        || lower.contains(".test.")
        || lower.contains(".spec.")
}

/// Analyze structural reverse dependencies (definitions, enclosing callers, affected test files)
/// for an identifier under `root`.
pub fn analyze_impact(
    root: &Path,
    identifier: &str,
    max_hits: Option<usize>,
) -> Result<ImpactReport> {
    let limit = max_hits.unwrap_or(500).max(1);
    let refs = find_references_paginated(root, identifier, Some(limit), 0, true)?;

    let mut definitions = Vec::new();
    let mut callers = Vec::new();
    let mut test_files: BTreeSet<String> = BTreeSet::new();

    for hit in &refs.hits {
        if is_test_path(&hit.path) {
            test_files.insert(hit.path.clone());
        }
        let is_def = hit.is_definition;
        let loc = ImpactLocation {
            path: hit.path.clone(),
            line: hit.line,
            column: hit.column,
            file_hash: hit.file_hash.clone(),
            enclosing_symbol: hit.enclosing_symbol.clone(),
            enclosing_symbol_hash: hit.enclosing_symbol_hash.clone(),
            snippet: hit.snippet.clone(),
            confidence: if is_def {
                "structural_definition".into()
            } else {
                "structural_potential_caller".into()
            },
        };
        if is_def {
            definitions.push(loc);
        } else {
            callers.push(loc);
        }
    }

    Ok(ImpactReport {
        completeness:refs.completeness,files_failed:refs.files_failed,
        root: root.display().to_string(),
        identifier: identifier.trim().to_string(),
        resolution_mode: "structural_ast".into(),
        files_scanned: refs.files_scanned,
        files_skipped: refs.files_skipped,
        total_references: refs.total_hits,
        definitions,
        callers,
        affected_test_files: test_files.into_iter().collect(),
        limitations: "Structural AST identifier analysis; does not resolve dynamic dispatch, reflection, or type-disambiguated same-name methods across unrelated types without an LSP backend.".into(),
    })
}

/// Pack a budget-bounded dependency-aware context bundle: target symbol source + file imports +
/// deduplicated signatures of direct callers up to `max_bytes` (or approximate `max_tokens`).
pub fn pack_context(
    root: &Path,
    file_path: &Path,
    symbol_query: &str,
    max_bytes: Option<usize>,
    max_estimated_tokens: Option<usize>,
) -> Result<ContextBundle> {
    let lang =
        Language::from_path(file_path).ok_or_else(|| SympatchError::UnsupportedLanguage {
            path: file_path.display().to_string(),
        })?;
    let source = fs::read_to_string(file_path).map_err(|source| SympatchError::Io {
        path: file_path.display().to_string(),
        source,
    })?;
    let label = file_path.display().to_string();
    let target = read_symbol(&source, lang, &label, symbol_query, true)?;
    let mut imports = extract_import_lines(&source, lang);

    // Derive byte budget from either explicit max_bytes or max_estimated_tokens (~4 bytes/token).
    let byte_budget = match (max_bytes, max_estimated_tokens) {
        (Some(b), Some(t)) => b.min(t.saturating_mul(4)),
        (Some(b), None) => b,
        (None, Some(t)) => t.saturating_mul(4),
        (None, None) => 16 * 1024,
    };

    let mut used_bytes = target.source.len();
    if used_bytes > byte_budget {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "target requires {used_bytes} bytes, exceeds budget {byte_budget}. Request a line slice or raise max_bytes."
            ),
        });
    }
    let import_count = imports.len();
    imports.retain(|line| {
        if used_bytes + line.len() + 1 > byte_budget {
            return false;
        }
        used_bytes += line.len() + 1;
        true
    });
    let omitted_imports = import_count - imports.len();
    let leaf = target
        .qualified_name
        .rsplit("::")
        .next()
        .unwrap_or_default()
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .trim();
    let mut related_callers = Vec::new();
    let mut omitted_callers = 0usize;
    let mut seen = BTreeSet::new();
    seen.insert((
        crate::merge::path_key(file_path),
        target.qualified_name.clone(),
    ));
    let refs = find_references_paginated(root, leaf, Some(200), 0, true)?;
    let mut completeness = refs.completeness;
    {
        for hit in refs.hits {
            let Some(ref enc) = hit.enclosing_symbol else {
                continue;
            };
            if !seen.insert((crate::merge::path_key(Path::new(&hit.path)), enc.clone())) {
                continue;
            }
            let p = Path::new(&hit.path);
            let Ok(h_src) = fs::read_to_string(p) else {
                completeness = crate::refs::SearchCompleteness::PartialFailed;
                continue;
            };
            if crate::hash::file_hash(&h_src) != hit.file_hash {
                completeness = crate::refs::SearchCompleteness::PartialFailed;
                continue;
            }
            let Ok(outline) = cache::index_source_cached(&h_src, hit.language, &hit.path) else {
                continue;
            };
            let Ok(sym) = resolve_symbol(&outline.symbols, enc) else {
                continue;
            };
            let item_cost = hit.path.len() + sym.qualified_name.len() + sym.signature.len() + 48;
            if used_bytes + item_cost > byte_budget {
                omitted_callers += 1;
                continue;
            }
            used_bytes += item_cost;
            related_callers.push(RelatedContextItem {
                path: hit.path,
                qualified_name: sym.qualified_name.clone(),
                start_line: sym.start_line,
                end_line: sym.end_line,
                signature: sym.signature.clone(),
                file_hash: hit.file_hash,
                symbol_hash: sym.symbol_hash.clone(),
                relation: "potential_caller".into(),
            });
        }
    }

    let estimated_tokens_heuristic = used_bytes.div_ceil(4);
    Ok(ContextBundle {
        omitted_imports,
        completeness,
        path: label,
        language: lang,
        file_hash: target.file_hash,
        target_symbol: target.qualified_name,
        target_symbol_hash: target.symbol_hash,
        target_lines: (target.start_line, target.end_line),
        imports,
        target_source: target.source,
        related_callers,
        omitted_callers,
        total_bytes: used_bytes,
        estimated_tokens_heuristic,
        max_bytes: byte_budget,
        resolution_mode: "structural_ast".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn impact_and_context_pack_respect_budget_and_identify_test_files() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        let tests = dir.path().join("tests");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();

        let lib_rs = src.join("lib.rs");
        fs::write(
            &lib_rs,
            "use std::fmt;\n\npub fn compute_fee(x: i32) -> i32 {\n    x * 3\n}\n",
        )
        .unwrap();
        fs::write(
            src.join("billing.rs"),
            "pub fn invoice(n: i32) -> i32 {\n    crate::compute_fee(n)\n}\n",
        )
        .unwrap();
        fs::write(
            tests.join("billing_test.rs"),
            "#[test]\nfn fee_works() {\n    assert_eq!(compute_fee(2), 6);\n}\n",
        )
        .unwrap();

        let impact = analyze_impact(dir.path(), "compute_fee", None).unwrap();
        assert_eq!(impact.resolution_mode, "structural_ast");
        assert_eq!(impact.definitions.len(), 1);
        assert_eq!(impact.callers.len(), 2);
        assert_eq!(impact.affected_test_files.len(), 1);

        let bundle = pack_context(dir.path(), &lib_rs, "compute_fee", Some(4096), None).unwrap();
        assert_eq!(bundle.target_symbol, "compute_fee");
        assert_eq!(bundle.imports, vec!["use std::fmt;"]);
        assert_eq!(bundle.related_callers.len(), 2);
        assert_eq!(bundle.omitted_callers, 0);

        // Tight budget forces caller omission without corrupting target symbol!
        let tiny = pack_context(dir.path(), &lib_rs, "compute_fee", Some(120), None).unwrap();
        assert_eq!(tiny.target_symbol, "compute_fee");
        assert!(tiny.omitted_callers >= 1);
    }
}

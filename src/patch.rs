use serde::{Deserialize, Serialize};
use similar::TextDiff;

use crate::error::{Result, SymbolConflictDetails, SympatchError, diff_syntax_diagnostics};
use crate::hash;
use crate::indent::{
    Eol, UTF8_BOM, detect_eol, detect_indent_unit, line_indent_at, line_start_offset,
    normalize_eol, reindent_block,
};
use crate::lang::{
    BodyStyle, ByteSpan, Language, Symbol, SymbolKind, check_syntax_errors, parse_source,
    resolve_symbol,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InsertPosition {
    Top,
    #[default]
    Bottom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PatchOp {
    ReplaceSymbol {
        symbol: String,
        content: String,
        #[serde(default)]
        preserve_leading: Option<bool>,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    ReplaceBody {
        symbol: String,
        content: String,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    ReplaceSignature {
        symbol: String,
        content: String,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    InsertBefore {
        symbol: String,
        content: String,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    InsertAfter {
        symbol: String,
        content: String,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    InsertInside {
        symbol: String,
        content: String,
        #[serde(default)]
        position: Option<InsertPosition>,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    DeleteSymbol {
        symbol: String,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    RenameSymbol {
        symbol: String,
        new_name: String,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        expected_symbol_hash: Option<String>,
    },
    EnsureImport {
        import: String,
    },
    RemoveImport {
        import: String,
    },
    OrganizeImports,
    CreateFile {
        content: String,
    },
    ReplaceLines {
        start_line: usize,
        end_line: usize,
        content: String,
        #[serde(default)]
        auto_indent: Option<bool>,
    },
}

impl PatchOp {
    /// Returns true when the op is idempotent and commutative across concurrent file edits
    /// (does not target a specific symbol span or require an `expected_symbol_hash`).
    pub fn is_commutative(&self) -> bool {
        matches!(
            self,
            Self::EnsureImport { .. } | Self::RemoveImport { .. } | Self::OrganizeImports
        )
    }

    /// Returns the symbol query used for concurrency CAS validation.
    pub fn cas_symbol(&self) -> &str {
        match self {
            Self::ReplaceSymbol { symbol, .. }
            | Self::ReplaceBody { symbol, .. }
            | Self::ReplaceSignature { symbol, .. }
            | Self::InsertBefore { symbol, .. }
            | Self::InsertAfter { symbol, .. }
            | Self::InsertInside { symbol, .. }
            | Self::DeleteSymbol { symbol, .. } => symbol,
            Self::RenameSymbol { symbol, scope, .. } => scope.as_deref().unwrap_or(symbol),
            Self::EnsureImport { import } | Self::RemoveImport { import } => import,
            Self::OrganizeImports | Self::CreateFile { .. } | Self::ReplaceLines { .. } => "",
        }
    }

    pub fn expected_symbol_hash(&self) -> Option<&str> {
        match self {
            Self::ReplaceSymbol {
                expected_symbol_hash,
                ..
            }
            | Self::ReplaceBody {
                expected_symbol_hash,
                ..
            }
            | Self::ReplaceSignature {
                expected_symbol_hash,
                ..
            }
            | Self::InsertBefore {
                expected_symbol_hash,
                ..
            }
            | Self::InsertAfter {
                expected_symbol_hash,
                ..
            }
            | Self::InsertInside {
                expected_symbol_hash,
                ..
            }
            | Self::DeleteSymbol {
                expected_symbol_hash,
                ..
            }
            | Self::RenameSymbol {
                expected_symbol_hash,
                ..
            } => expected_symbol_hash.as_deref(),
            Self::EnsureImport { .. }
            | Self::RemoveImport { .. }
            | Self::OrganizeImports
            | Self::CreateFile { .. }
            | Self::ReplaceLines { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatchOptions {
    /// Allow writing output even if Tree-sitter detects newly introduced syntax errors.
    #[serde(default)]
    pub allow_syntax_errors: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolReadResult {
    pub path: String,
    pub language: Language,
    pub file_hash: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol_start_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol_end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub signature: String,
    pub symbol_hash: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineSliceResult {
    pub path: String,
    pub language: Language,
    pub file_hash: String,
    pub start_line: usize,
    pub end_line: usize,
    pub total_lines: usize,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchOutcome {
    pub path: String,
    pub language: Language,
    pub before_file_hash: String,
    pub after_file_hash: String,
    pub ops_applied: usize,
    pub changed: bool,
    pub syntax_valid: bool,
    pub diff: String,
    #[serde(skip_serializing)]
    pub patched_source: String,
}

/// Read a single symbol cleanly from `source` with its hashes and line bounds.
pub fn read_symbol(
    source: &str,
    lang: Language,
    path_label: &str,
    symbol_query: &str,
    include_leading: bool,
) -> Result<SymbolReadResult> {
    read_symbol_slice(
        source,
        lang,
        path_label,
        symbol_query,
        include_leading,
        None,
        None,
    )
}

/// Read a single symbol (or an optional 1-indexed inclusive `start_line..=end_line` slice within it)
/// while always returning the full symbol's `symbol_hash` for CAS patching.
pub fn read_symbol_slice(
    source: &str,
    lang: Language,
    path_label: &str,
    symbol_query: &str,
    include_leading: bool,
    slice_start: Option<usize>,
    slice_end: Option<usize>,
) -> Result<SymbolReadResult> {
    let outline = crate::cache::index_source_cached(source, lang, path_label)?;
    let sym = resolve_symbol(&outline.symbols, symbol_query)?;
    let start_byte = if include_leading {
        sym.full_span.start
    } else {
        sym.span.start
    };
    let line_start = line_start_offset(source, start_byte);
    let snippet_start = if source[line_start..start_byte]
        .bytes()
        .all(|b| b == b' ' || b == b'\t')
    {
        line_start
    } else {
        start_byte
    };
    let full_snippet = &source[snippet_start..sym.full_span.end];
    let full_start_line = source[..snippet_start]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1;
    let snippet_lines: Vec<&str> = full_snippet.lines().collect();
    let full_end_line = if snippet_lines.is_empty() {
        full_start_line
    } else {
        full_start_line + snippet_lines.len() - 1
    };

    if slice_start.is_none() && slice_end.is_none() {
        return Ok(SymbolReadResult {
            path: path_label.to_string(),
            language: lang,
            file_hash: outline.file_hash.clone(),
            qualified_name: sym.qualified_name.clone(),
            kind: sym.kind,
            start_line: sym.start_line,
            end_line: sym.end_line,
            symbol_start_line: None,
            symbol_end_line: None,
            truncated: false,
            signature: sym.signature.clone(),
            symbol_hash: sym.symbol_hash.clone(),
            source: full_snippet.to_string(),
        });
    }

    let req_start = slice_start.unwrap_or(full_start_line);
    let req_end = slice_end.unwrap_or(full_end_line);
    if req_start == 0 || req_end < req_start {
        return Err(SympatchError::InvalidOperation {
            message: format!("invalid line range {req_start}..={req_end}"),
        });
    }
    let eff_start = req_start.max(full_start_line);
    let eff_end = req_end.min(full_end_line);
    if eff_start > eff_end || snippet_lines.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "requested line range {req_start}..={req_end} does not overlap symbol '{}' (L{full_start_line}-L{full_end_line})",
                sym.qualified_name
            ),
        });
    }
    let rel_start = eff_start - full_start_line;
    let rel_end = eff_end - full_start_line;
    let eol = detect_eol(source);
    let sliced = snippet_lines[rel_start..=rel_end].join(eol.as_str());
    let truncated = eff_start > full_start_line || eff_end < full_end_line;

    Ok(SymbolReadResult {
        path: path_label.to_string(),
        language: lang,
        file_hash: outline.file_hash.clone(),
        qualified_name: sym.qualified_name.clone(),
        kind: sym.kind,
        start_line: eff_start,
        end_line: eff_end,
        symbol_start_line: Some(full_start_line),
        symbol_end_line: Some(full_end_line),
        truncated,
        signature: sym.signature.clone(),
        symbol_hash: sym.symbol_hash.clone(),
        source: sliced,
    })
}

/// Read an explicit 1-indexed inclusive line range from `source` with its `file_hash`.
pub fn read_lines(
    source: &str,
    lang: Language,
    path_label: &str,
    start_line: usize,
    end_line: Option<usize>,
) -> Result<LineSliceResult> {
    let bom_offset = if source.starts_with(UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    };
    let spans = collect_line_spans_from(source, bom_offset);
    let total_lines = spans.len();
    if total_lines == 0 {
        return Ok(LineSliceResult {
            path: path_label.to_string(),
            language: lang,
            file_hash: hash::file_hash(source),
            start_line: 1,
            end_line: 0,
            total_lines: 0,
            source: String::new(),
        });
    }
    let eff_end = end_line.unwrap_or(total_lines).min(total_lines);
    if start_line == 0 || start_line > total_lines || eff_end < start_line {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "invalid line range {start_line}..={eff_end} (file has {total_lines} lines)"
            ),
        });
    }
    let start_byte = spans[start_line - 1].0;
    let end_byte = spans[eff_end - 1].1;
    Ok(LineSliceResult {
        path: path_label.to_string(),
        language: lang,
        file_hash: hash::file_hash(source),
        start_line,
        end_line: eff_end,
        total_lines,
        source: source[start_byte..end_byte].to_string(),
    })
}

/// Apply one or more AST symbol patch operations in memory, verifying Tree-sitter syntax
/// integrity before returning the patched source and unified diff.
pub fn apply_ops_in_memory(
    source: &str,
    lang: Language,
    path_label: &str,
    ops: &[PatchOp],
    options: &PatchOptions,
) -> Result<PatchOutcome> {
    if ops.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "patch must contain at least one operation".into(),
        });
    }

    let eol = detect_eol(source);
    let indent_unit = detect_indent_unit(source);
    let before_file_hash = hash::file_hash(source);

    let mut current = source.to_string();
    for op in ops {
        current = apply_single_op(&current, lang, path_label, op, eol, &indent_unit)?;
    }

    let after_errors = check_syntax_errors(&current, lang, path_label)?;
    let syntax_valid = after_errors.is_empty();

    // Differential syntax diagnostics: only parse baseline when `after_errors` is non-empty,
    // then compare by diagnostic identity `(kind, normalized_snippet)` so replacing Error A
    // with Error B is caught even when total count stays unchanged, while pure line shifts pass.
    if !options.allow_syntax_errors && !after_errors.is_empty() {
        let baseline_errors = check_syntax_errors(source, lang, path_label)?;
        let diff = diff_syntax_diagnostics(&baseline_errors, &after_errors);
        if !diff.introduced.is_empty() {
            return Err(SympatchError::SyntaxErrorIntroduced {
                path: path_label.to_string(),
                errors: diff.introduced,
            });
        }
    }

    let after_file_hash = hash::file_hash(&current);
    let changed = current != source;
    let diff = make_unified_diff(source, &current, path_label);

    Ok(PatchOutcome {
        path: path_label.to_string(),
        language: lang,
        before_file_hash,
        after_file_hash,
        ops_applied: ops.len(),
        changed,
        syntax_valid,
        diff,
        patched_source: current,
    })
}

pub fn make_unified_diff(before: &str, after: &str, path_label: &str) -> String {
    if before == after {
        return String::new();
    }
    TextDiff::from_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path_label}"), &format!("b/{path_label}"))
        .to_string()
}

fn apply_single_op(
    source: &str,
    lang: Language,
    path_label: &str,
    op: &PatchOp,
    eol: Eol,
    indent_unit: &str,
) -> Result<String> {
    match op {
        PatchOp::EnsureImport { import } => {
            return do_ensure_import(source, lang, import, eol);
        }
        PatchOp::RemoveImport { import } => {
            return do_remove_import(source, lang, import, eol);
        }
        PatchOp::OrganizeImports => {
            return crate::refactor::organize_imports_in_source(source, lang);
        }
        PatchOp::CreateFile { content } => {
            if !source.is_empty() {
                return Err(SympatchError::InvalidOperation {
                    message: format!("create_file cannot overwrite existing file '{path_label}'"),
                });
            }
            return Ok(content.clone());
        }
        PatchOp::ReplaceLines {
            start_line,
            end_line,
            content,
            auto_indent,
        } => {
            return do_replace_lines(
                source,
                *start_line,
                *end_line,
                content,
                auto_indent.unwrap_or(false),
                eol,
            );
        }
        _ => {}
    }
    let outline = crate::cache::index_source_cached(source, lang, path_label)?;

    match op {
        PatchOp::ReplaceSymbol {
            symbol,
            content,
            preserve_leading,
            expected_symbol_hash,
        } => {
            let sym = resolve_symbol(&outline.symbols, symbol)?;
            verify_expected_hash(path_label, sym, source, expected_symbol_hash.as_deref())?;
            Ok(do_replace_symbol(
                source,
                sym,
                content,
                *preserve_leading,
                eol,
            ))
        }
        PatchOp::ReplaceBody {
            symbol,
            content,
            expected_symbol_hash,
        } => {
            let sym = resolve_symbol(&outline.symbols, symbol)?;
            verify_expected_hash(path_label, sym, source, expected_symbol_hash.as_deref())?;
            do_replace_body(source, lang, sym, content, eol, indent_unit)
        }
        PatchOp::ReplaceSignature {
            symbol,
            content,
            expected_symbol_hash,
        } => {
            let sym = resolve_symbol(&outline.symbols, symbol)?;
            verify_expected_hash(path_label, sym, source, expected_symbol_hash.as_deref())?;
            do_replace_signature(source, lang, sym, content, eol)
        }
        PatchOp::InsertBefore {
            symbol,
            content,
            expected_symbol_hash,
        } => {
            let sym = resolve_symbol(&outline.symbols, symbol)?;
            verify_expected_hash(path_label, sym, source, expected_symbol_hash.as_deref())?;
            Ok(do_insert_before(source, sym, content, eol))
        }
        PatchOp::InsertAfter {
            symbol,
            content,
            expected_symbol_hash,
        } => {
            let sym = resolve_symbol(&outline.symbols, symbol)?;
            verify_expected_hash(path_label, sym, source, expected_symbol_hash.as_deref())?;
            Ok(do_insert_after(source, sym, content, eol))
        }
        PatchOp::InsertInside {
            symbol,
            content,
            position,
            expected_symbol_hash,
        } => {
            let sym = resolve_symbol(&outline.symbols, symbol)?;
            verify_expected_hash(path_label, sym, source, expected_symbol_hash.as_deref())?;
            do_insert_inside(
                source,
                lang,
                sym,
                content,
                position.unwrap_or_default(),
                eol,
                indent_unit,
            )
        }
        PatchOp::DeleteSymbol {
            symbol,
            expected_symbol_hash,
        } => {
            let sym = resolve_symbol(&outline.symbols, symbol)?;
            verify_expected_hash(path_label, sym, source, expected_symbol_hash.as_deref())?;
            Ok(do_delete_symbol(source, sym, eol))
        }
        PatchOp::RenameSymbol {
            symbol,
            new_name,
            scope,
            expected_symbol_hash,
        } => do_rename_symbol(
            source,
            lang,
            path_label,
            &outline.symbols,
            symbol,
            new_name,
            scope.as_deref(),
            expected_symbol_hash.as_deref(),
        ),
        PatchOp::EnsureImport { .. }
        | PatchOp::RemoveImport { .. }
        | PatchOp::OrganizeImports
        | PatchOp::CreateFile { .. }
        | PatchOp::ReplaceLines { .. } => unreachable!(),
    }
}

fn verify_expected_hash(
    path_label: &str,
    sym: &Symbol,
    source: &str,
    expected: Option<&str>,
) -> Result<()> {
    if let Some(exp) = expected
        && sym.symbol_hash != exp
    {
        return Err(SympatchError::SymbolConflict(Box::new(
            SymbolConflictDetails {
                path: path_label.to_string(),
                symbol: sym.qualified_name.clone(),
                expected_hash: exp.to_string(),
                actual_hash: sym.symbol_hash.clone(),
                current_start_line: sym.start_line,
                current_end_line: sym.end_line,
                current_source: source[sym.full_span.start..sym.full_span.end].to_string(),
            },
        )));
    }
    Ok(())
}

fn starts_with_leading_metadata(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed.starts_with("///")
        || trimmed.starts_with("/**")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("<!--")
        || trimmed.starts_with("#[")
        || trimmed.starts_with("# ")
        || trimmed.starts_with('@')
        || trimmed.starts_with("//")
}

fn trim_outer_blank_lines(text: &str) -> &str {
    let mut s = text;
    while let Some(rest) = s.strip_prefix("\r\n") {
        s = rest;
    }
    while let Some(rest) = s.strip_prefix('\n') {
        s = rest;
    }
    while let Some(rest) = s.strip_suffix("\r\n") {
        s = rest;
    }
    while let Some(rest) = s.strip_suffix('\n') {
        s = rest;
    }
    s
}

fn do_replace_symbol(
    source: &str,
    sym: &Symbol,
    content: &str,
    preserve_leading: Option<bool>,
    eol: Eol,
) -> String {
    let replace_full = match preserve_leading {
        Some(true) => false,
        Some(false) => true,
        None => sym.full_span.start == sym.span.start || starts_with_leading_metadata(content),
    };

    let target_start = if replace_full {
        sym.full_span.start
    } else {
        sym.span.start
    };
    let target_end = sym.full_span.end;

    let cleaned = trim_outer_blank_lines(content);
    let line_start = line_start_offset(source, target_start);
    let only_ws_before = source[line_start..target_start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t');

    if only_ws_before {
        let indent = &source[line_start..target_start];
        let reindented = reindent_block(cleaned, indent);
        let normalized = normalize_eol(&reindented, eol);
        let mut out = String::with_capacity(source.len() + normalized.len());
        out.push_str(&source[..line_start]);
        out.push_str(&normalized);
        out.push_str(&source[target_end..]);
        out
    } else {
        let normalized = normalize_eol(cleaned.trim(), eol);
        let mut out = String::with_capacity(source.len() + normalized.len());
        out.push_str(&source[..target_start]);
        out.push_str(&normalized);
        out.push_str(&source[target_end..]);
        out
    }
}

fn do_replace_body(
    source: &str,
    lang: Language,
    sym: &Symbol,
    content: &str,
    eol: Eol,
    indent_unit: &str,
) -> Result<String> {
    let body_span = sym
        .body_span
        .ok_or_else(|| SympatchError::InvalidOperation {
            message: format!(
                "symbol '{}' ({}) has no replaceable body block",
                sym.qualified_name,
                sym.kind.as_str()
            ),
        })?;

    let owner_indent = line_indent_at(source, sym.span.start);
    let inner_indent = format!("{owner_indent}{indent_unit}");
    let e = eol.as_str();

    match lang.body_style() {
        BodyStyle::Braced => {
            let trimmed = content.trim();
            let replacement = if trimmed.starts_with('{') && trimmed.ends_with('}') {
                let inner = &trimmed[1..trimmed.len() - 1];
                if inner.trim().is_empty() {
                    "{}".to_string()
                } else if !trimmed.contains('\n') && !trimmed.contains('\r') {
                    trimmed.to_string()
                } else {
                    let inner_clean = trim_outer_blank_lines(inner);
                    let reindented = reindent_block(inner_clean, &inner_indent);
                    format!("{{\n{reindented}\n{owner_indent}}}")
                }
            } else if trimmed.is_empty() {
                "{}".to_string()
            } else {
                let inner_clean = trim_outer_blank_lines(content);
                let reindented = reindent_block(inner_clean, &inner_indent);
                format!("{{\n{reindented}\n{owner_indent}}}")
            };

            let normalized = normalize_eol(&replacement, eol);
            let mut out = String::with_capacity(source.len() + normalized.len());
            out.push_str(&source[..body_span.start]);
            out.push_str(&normalized);
            out.push_str(&source[body_span.end..]);
            Ok(out)
        }
        BodyStyle::PythonIndent => {
            let cleaned = trim_outer_blank_lines(content);
            if cleaned.trim().is_empty() {
                return Err(SympatchError::InvalidOperation {
                    message: "python body cannot be empty; use 'pass' if intentionally empty"
                        .into(),
                });
            }
            let body_line_start = line_start_offset(source, body_span.start);
            let multi_line_body = source[body_line_start..body_span.start]
                .bytes()
                .all(|b| b == b' ' || b == b'\t');

            if multi_line_body {
                let body_indent = &source[body_line_start..body_span.start];
                let target_indent = if body_indent.is_empty() {
                    inner_indent.as_str()
                } else {
                    body_indent
                };
                let reindented = reindent_block(cleaned, target_indent);
                let normalized = normalize_eol(&reindented, eol);
                let mut out = String::with_capacity(source.len() + normalized.len());
                out.push_str(&source[..body_line_start]);
                out.push_str(&normalized);
                out.push_str(&source[body_span.end..]);
                Ok(out)
            } else {
                let reindented = reindent_block(cleaned, &inner_indent);
                let normalized = normalize_eol(&format!("\n{reindented}"), eol);
                let mut cut_start = body_span.start;
                while cut_start > 0 && source.as_bytes()[cut_start - 1] == b' ' {
                    cut_start -= 1;
                }
                let mut out = String::with_capacity(source.len() + normalized.len());
                out.push_str(&source[..cut_start]);
                out.push_str(&normalized);
                out.push_str(&source[body_span.end..]);
                Ok(out)
            }
        }
        BodyStyle::RubyEnd => {
            let cleaned = trim_outer_blank_lines(content);
            let replacement = if cleaned.trim().is_empty() {
                String::new()
            } else {
                let reindented = reindent_block(cleaned, &inner_indent);
                format!("{}{e}", normalize_eol(&reindented, eol))
            };
            let mut out = String::with_capacity(source.len() + replacement.len());
            out.push_str(&source[..body_span.start]);
            out.push_str(&replacement);
            out.push_str(&source[body_span.end..]);
            Ok(out)
        }
        BodyStyle::HtmlElement => {
            let cleaned = trim_outer_blank_lines(content);
            let existing_inner = &source[body_span.start..body_span.end];
            let replacement = if cleaned.trim().is_empty() {
                String::new()
            } else if !cleaned.contains('\n')
                && !cleaned.contains('\r')
                && !existing_inner.contains('\n')
            {
                cleaned.trim().to_string()
            } else {
                let reindented = reindent_block(cleaned, &inner_indent);
                format!("{e}{}{e}{owner_indent}", normalize_eol(&reindented, eol))
            };
            let mut out = String::with_capacity(source.len() + replacement.len());
            out.push_str(&source[..body_span.start]);
            out.push_str(&replacement);
            out.push_str(&source[body_span.end..]);
            Ok(out)
        }
        BodyStyle::Section => Err(SympatchError::InvalidOperation {
            message: format!(
                "replace_body is not supported for {} sections; use replace_symbol instead",
                lang.as_str()
            ),
        }),
    }
}

fn do_insert_before(source: &str, sym: &Symbol, content: &str, eol: Eol) -> String {
    let line_start = line_start_offset(source, sym.full_span.start);
    let indent = line_indent_at(source, sym.full_span.start);
    let cleaned = trim_outer_blank_lines(content);
    let reindented = reindent_block(cleaned, indent);
    let sep = if matches!(
        sym.kind,
        SymbolKind::Const | SymbolKind::Static | SymbolKind::Var
    ) {
        eol.as_str().to_string()
    } else {
        format!("{}{}", eol.as_str(), eol.as_str())
    };
    let normalized = normalize_eol(&reindented, eol);

    let mut out = String::with_capacity(source.len() + normalized.len() + sep.len());
    out.push_str(&source[..line_start]);
    out.push_str(&normalized);
    out.push_str(&sep);
    out.push_str(&source[line_start..]);
    out
}

fn do_insert_after(source: &str, sym: &Symbol, content: &str, eol: Eol) -> String {
    let indent = line_indent_at(source, sym.full_span.start);
    let cleaned = trim_outer_blank_lines(content);
    let reindented = reindent_block(cleaned, indent);
    let sep = if matches!(
        sym.kind,
        SymbolKind::Const | SymbolKind::Static | SymbolKind::Var
    ) {
        eol.as_str().to_string()
    } else {
        format!("{}{}", eol.as_str(), eol.as_str())
    };
    let normalized = normalize_eol(&reindented, eol);

    let mut out = String::with_capacity(source.len() + normalized.len() + sep.len());
    out.push_str(&source[..sym.full_span.end]);
    out.push_str(&sep);
    out.push_str(&normalized);
    out.push_str(&source[sym.full_span.end..]);
    out
}

fn do_insert_inside(
    source: &str,
    lang: Language,
    sym: &Symbol,
    content: &str,
    position: InsertPosition,
    eol: Eol,
    indent_unit: &str,
) -> Result<String> {
    let body_span = sym
        .body_span
        .ok_or_else(|| SympatchError::InvalidOperation {
            message: format!(
                "symbol '{}' ({}) is not a container with an insertable body",
                sym.qualified_name,
                sym.kind.as_str()
            ),
        })?;

    let owner_indent = line_indent_at(source, sym.span.start);
    let child_indent = format!("{owner_indent}{indent_unit}");
    let cleaned = trim_outer_blank_lines(content);
    let e = eol.as_str();

    match lang.body_style() {
        BodyStyle::Braced => {
            let body_text = &source[body_span.start..body_span.end];
            if !body_text.starts_with('{') || !body_text.ends_with('}') {
                return Err(SympatchError::InvalidOperation {
                    message: format!(
                        "symbol '{}' body is not brace-delimited",
                        sym.qualified_name
                    ),
                });
            }
            let inner = &body_text[1..body_text.len() - 1];
            let reindented = normalize_eol(&reindent_block(cleaned, &child_indent), eol);

            if inner.trim().is_empty() {
                let replacement = format!("{{{e}{reindented}{e}{owner_indent}}}");
                let mut out = String::with_capacity(source.len() + replacement.len());
                out.push_str(&source[..body_span.start]);
                out.push_str(&replacement);
                out.push_str(&source[body_span.end..]);
                return Ok(out);
            }

            let use_blank_line = matches!(
                sym.kind,
                SymbolKind::Impl | SymbolKind::Class | SymbolKind::Trait | SymbolKind::Module
            );
            let gap = if use_blank_line {
                format!("{e}{e}")
            } else {
                e.to_string()
            };

            match position {
                InsertPosition::Top => {
                    let mut insert_at = body_span.start + 1;
                    if source[insert_at..].starts_with("\r\n") {
                        insert_at += 2;
                    } else if source[insert_at..].starts_with('\n') {
                        insert_at += 1;
                    }
                    let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                    out.push_str(&source[..insert_at]);
                    if insert_at == body_span.start + 1 {
                        out.push_str(e);
                    }
                    out.push_str(&reindented);
                    out.push_str(&gap);
                    out.push_str(&source[insert_at..]);
                    Ok(out)
                }
                InsertPosition::Bottom => {
                    let close_brace = body_span.end - 1;
                    let close_line_start = line_start_offset(source, close_brace);
                    let close_on_own_line = source[close_line_start..close_brace]
                        .bytes()
                        .all(|b| b == b' ' || b == b'\t');

                    if close_on_own_line {
                        let before = &source[..close_line_start];
                        let before_trimmed = before.trim_end_matches(['\r', '\n']);
                        let mut out = String::with_capacity(source.len() + reindented.len() + 8);
                        out.push_str(before_trimmed);
                        out.push_str(&gap);
                        out.push_str(&reindented);
                        out.push_str(e);
                        out.push_str(&source[close_line_start..]);
                        Ok(out)
                    } else {
                        let before = source[..close_brace].trim_end();
                        let mut out = String::with_capacity(source.len() + reindented.len() + 8);
                        out.push_str(before);
                        out.push_str(e);
                        out.push_str(&reindented);
                        out.push_str(e);
                        out.push_str(owner_indent);
                        out.push_str(&source[close_brace..]);
                        Ok(out)
                    }
                }
            }
        }
        BodyStyle::PythonIndent => {
            let body_line_start = line_start_offset(source, body_span.start);
            let existing_child_indent = if source[body_line_start..body_span.start]
                .bytes()
                .all(|b| b == b' ' || b == b'\t')
                && body_span.start > body_line_start
            {
                &source[body_line_start..body_span.start]
            } else {
                child_indent.as_str()
            };
            let reindented = normalize_eol(&reindent_block(cleaned, existing_child_indent), eol);

            match position {
                InsertPosition::Top => {
                    let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                    out.push_str(&source[..body_line_start]);
                    out.push_str(&reindented);
                    out.push_str(e);
                    out.push_str(e);
                    out.push_str(&source[body_line_start..]);
                    Ok(out)
                }
                InsertPosition::Bottom => {
                    let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                    out.push_str(&source[..body_span.end]);
                    out.push_str(e);
                    out.push_str(e);
                    out.push_str(&reindented);
                    out.push_str(&source[body_span.end..]);
                    Ok(out)
                }
            }
        }
        BodyStyle::RubyEnd => {
            let reindented = normalize_eol(&reindent_block(cleaned, &child_indent), eol);
            let existing_inner = &source[body_span.start..body_span.end];
            if existing_inner.trim().is_empty() {
                let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                out.push_str(&source[..body_span.start]);
                out.push_str(&reindented);
                out.push_str(e);
                out.push_str(&source[body_span.end..]);
                return Ok(out);
            }
            match position {
                InsertPosition::Top => {
                    let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                    out.push_str(&source[..body_span.start]);
                    out.push_str(&reindented);
                    out.push_str(e);
                    out.push_str(e);
                    out.push_str(&source[body_span.start..]);
                    Ok(out)
                }
                InsertPosition::Bottom => {
                    let before_trimmed = source[..body_span.end].trim_end_matches(['\r', '\n']);
                    let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                    out.push_str(before_trimmed);
                    out.push_str(e);
                    out.push_str(e);
                    out.push_str(&reindented);
                    out.push_str(e);
                    out.push_str(&source[body_span.end..]);
                    Ok(out)
                }
            }
        }
        BodyStyle::HtmlElement => {
            let reindented = normalize_eol(&reindent_block(cleaned, &child_indent), eol);
            let existing_inner = &source[body_span.start..body_span.end];
            if existing_inner.trim().is_empty() {
                let mut out = String::with_capacity(source.len() + reindented.len() + 8);
                out.push_str(&source[..body_span.start]);
                out.push_str(e);
                out.push_str(&reindented);
                out.push_str(e);
                out.push_str(owner_indent);
                out.push_str(&source[body_span.end..]);
                return Ok(out);
            }
            match position {
                InsertPosition::Top => {
                    let mut insert_at = body_span.start;
                    if source[insert_at..].starts_with("\r\n") {
                        insert_at += 2;
                    } else if source[insert_at..].starts_with('\n') {
                        insert_at += 1;
                    }
                    let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                    out.push_str(&source[..insert_at]);
                    if insert_at == body_span.start {
                        out.push_str(e);
                    }
                    out.push_str(&reindented);
                    out.push_str(e);
                    out.push_str(&source[insert_at..]);
                    Ok(out)
                }
                InsertPosition::Bottom => {
                    let end_line_start = line_start_offset(source, body_span.end);
                    let end_on_own_line = source[end_line_start..body_span.end]
                        .bytes()
                        .all(|b| b == b' ' || b == b'\t');
                    if end_on_own_line {
                        let before_trimmed =
                            source[..end_line_start].trim_end_matches(['\r', '\n']);
                        let mut out = String::with_capacity(source.len() + reindented.len() + 4);
                        out.push_str(before_trimmed);
                        out.push_str(e);
                        out.push_str(&reindented);
                        out.push_str(e);
                        out.push_str(&source[end_line_start..]);
                        Ok(out)
                    } else {
                        let before = source[..body_span.end].trim_end();
                        let mut out = String::with_capacity(source.len() + reindented.len() + 8);
                        out.push_str(before);
                        out.push_str(e);
                        out.push_str(&reindented);
                        out.push_str(e);
                        out.push_str(owner_indent);
                        out.push_str(&source[body_span.end..]);
                        Ok(out)
                    }
                }
            }
        }
        BodyStyle::Section => Err(SympatchError::InvalidOperation {
            message: format!(
                "insert_inside is not supported for {} sections; use insert_after or replace_symbol",
                lang.as_str()
            ),
        }),
    }
}

fn do_delete_symbol(source: &str, sym: &Symbol, eol: Eol) -> String {
    let line_start = line_start_offset(source, sym.full_span.start);
    let only_ws_before = source[line_start..sym.full_span.start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t');
    let del_start = if only_ws_before {
        line_start
    } else {
        sym.full_span.start
    };

    // Consume trailing horizontal whitespace and up to one newline (plus one extra blank line
    // if removing leaves double blank lines).
    let mut del_end = sym.full_span.end;
    let bytes = source.as_bytes();
    while del_end < bytes.len() && (bytes[del_end] == b' ' || bytes[del_end] == b'\t') {
        del_end += 1;
    }
    if source[del_end..].starts_with("\r\n") {
        del_end += 2;
    } else if source[del_end..].starts_with('\n') {
        del_end += 1;
    }

    // Avoid leaving 3+ blank lines by eating one trailing blank line if preceded by a blank line
    // or at the very start of the file.
    let preceded_by_blank = del_start == 0
        || source[..del_start].ends_with("\n\n")
        || source[..del_start].ends_with("\r\n\r\n");
    if preceded_by_blank {
        if source[del_end..].starts_with("\r\n") {
            del_end += 2;
        } else if source[del_end..].starts_with('\n') {
            del_end += 1;
        }
    }

    let mut out = String::with_capacity(source.len());
    out.push_str(&source[..del_start]);
    out.push_str(&source[del_end..]);

    // Collapse accidental triple newlines around the cut point while preserving file EOL.
    let triple = format!("{}{}{}", eol.as_str(), eol.as_str(), eol.as_str());
    let double = format!("{}{}", eol.as_str(), eol.as_str());
    while out.contains(&triple) {
        out = out.replace(&triple, &double);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn do_rename_symbol(
    source: &str,
    lang: Language,
    path_label: &str,
    symbols: &[Symbol],
    symbol_query: &str,
    new_name: &str,
    scope_query: Option<&str>,
    expected_symbol_hash: Option<&str>,
) -> Result<String> {
    if lang.ts_language().is_none() {
        return Err(SympatchError::InvalidOperation {
            message: format!("rename_symbol is not supported for {} files", lang.as_str()),
        });
    }
    if !is_valid_identifier(new_name) {
        return Err(SympatchError::InvalidOperation {
            message: format!("invalid identifier for rename: '{new_name}'"),
        });
    }

    let (old_ident, search_range) = if let Some(sq) = scope_query {
        let scope_sym = resolve_symbol(symbols, sq)?;
        verify_expected_hash(path_label, scope_sym, source, expected_symbol_hash)?;
        let leaf = if symbol_query == scope_sym.qualified_name {
            scope_sym.name.as_str()
        } else {
            symbol_query
        };
        (leaf.to_string(), scope_sym.span)
    } else {
        let sym = resolve_symbol(symbols, symbol_query)?;
        verify_expected_hash(path_label, sym, source, expected_symbol_hash)?;
        (
            sym.name.clone(),
            ByteSpan {
                start: 0,
                end: source.len(),
            },
        )
    };

    let (has_bom, clean) = crate::indent::strip_utf8_bom(source);
    let bom_shift = if has_bom { UTF8_BOM.len() } else { 0 };
    let tree = parse_source(clean, lang, path_label)?;
    let mut matches: Vec<ByteSpan> = Vec::new();
    let mut cursor = tree.walk();
    let mut visited_children = false;

    loop {
        let node = cursor.node();
        if !visited_children {
            let start = node.start_byte() + bom_shift;
            let end = node.end_byte() + bom_shift;
            if start >= search_range.start
                && end <= search_range.end
                && is_identifier_node_kind(node.kind())
                && source[start..end] == old_ident
            {
                matches.push(ByteSpan { start, end });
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

    if matches.is_empty() {
        return Err(SympatchError::SymbolNotFound {
            symbol: old_ident,
            available: symbols.iter().map(|s| s.qualified_name.clone()).collect(),
        });
    }

    // Apply in reverse byte order so offsets remain exact.
    matches.sort_by_key(|s| std::cmp::Reverse(s.start));
    let mut out = source.to_string();
    for span in matches {
        out.replace_range(span.start..span.end, new_name);
    }
    Ok(out)
}

fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn is_identifier_node_kind(kind: &str) -> bool {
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

fn do_replace_signature(
    source: &str,
    lang: Language,
    sym: &Symbol,
    new_sig: &str,
    eol: Eol,
) -> Result<String> {
    let body_span = sym
        .body_span
        .ok_or_else(|| SympatchError::InvalidOperation {
            message: format!(
                "symbol '{}' ({}) does not have a replaceable signature header",
                sym.qualified_name,
                sym.kind.as_str()
            ),
        })?;
    if body_span.start <= sym.span.start {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "symbol '{}' has empty signature span before its body",
                sym.qualified_name
            ),
        });
    }

    let cleaned = trim_outer_blank_lines(new_sig).trim();
    if cleaned.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "replace_signature content must not be empty".into(),
        });
    }

    let owner_indent = line_indent_at(source, sym.span.start);
    let mut sig_end = body_span.start;

    // For Python/Ruby, include the trailing `:` or newline separation right before the body.
    match lang.body_style() {
        BodyStyle::Braced => {
            // Trim horizontal whitespace right before `{` so we attach ` {` cleanly.
            while sig_end > sym.span.start && matches!(source.as_bytes()[sig_end - 1], b' ' | b'\t')
            {
                sig_end -= 1;
            }
            let sig_no_brace = cleaned.trim_end().trim_end_matches('{').trim_end();
            let formatted = normalize_eol(&reindent_block(sig_no_brace, owner_indent), eol);
            let stripped = formatted.strip_prefix(owner_indent).unwrap_or(&formatted);
            let mut out = String::with_capacity(source.len() + stripped.len() + 4);
            out.push_str(&source[..sym.span.start]);
            out.push_str(stripped);
            out.push_str(&source[sig_end..]);
            Ok(out)
        }
        BodyStyle::PythonIndent => {
            // Preserve the `:` + newline right before the indented suite.
            let header_slice = &source[sym.span.start..body_span.start];
            let colon_rel = header_slice.rfind(':').unwrap_or(header_slice.len());
            let colon_abs = sym.span.start + colon_rel;
            let sig_no_colon = cleaned.trim_end().trim_end_matches(':').trim_end();
            let formatted = normalize_eol(&reindent_block(sig_no_colon, owner_indent), eol);
            let stripped = formatted.strip_prefix(owner_indent).unwrap_or(&formatted);
            let mut out = String::with_capacity(source.len() + stripped.len() + 4);
            out.push_str(&source[..sym.span.start]);
            out.push_str(stripped);
            out.push_str(&source[colon_abs..]);
            Ok(out)
        }
        BodyStyle::RubyEnd => {
            // Header ends at the newline before the body.
            let mut header_end = body_span.start;
            while header_end > sym.span.start
                && matches!(source.as_bytes()[header_end - 1], b'\n' | b'\r')
            {
                header_end -= 1;
            }
            let formatted = normalize_eol(&reindent_block(cleaned, owner_indent), eol);
            let stripped = formatted.strip_prefix(owner_indent).unwrap_or(&formatted);
            let mut out = String::with_capacity(source.len() + stripped.len() + 4);
            out.push_str(&source[..sym.span.start]);
            out.push_str(stripped);
            out.push_str(&source[header_end..]);
            Ok(out)
        }
        BodyStyle::HtmlElement | BodyStyle::Section => Err(SympatchError::InvalidOperation {
            message: format!(
                "replace_signature is not supported for {} files; use replace_symbol",
                lang.as_str()
            ),
        }),
    }
}

fn do_remove_import(source: &str, lang: Language, raw_import: &str, eol: Eol) -> Result<String> {
    let trimmed = trim_outer_blank_lines(raw_import).trim();
    if trimmed.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "remove_import statement must not be empty".into(),
        });
    }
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
            message: format!("remove_import is not supported for {} files", lang.as_str()),
        });
    }

    let bom_offset = if source.starts_with(UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    };
    let lines = collect_line_spans_from(source, bom_offset);

    if lang == Language::Go {
        let spec = trimmed
            .strip_prefix("import ")
            .map(str::trim)
            .unwrap_or(trimmed);
        let spec_compact = compact_ws(spec);
        let mut i = 0usize;
        while i < lines.len() {
            let (ls, le, next_start) = lines[i];
            let t = source[ls..le].trim();
            if t.starts_with("import (") || t == "import(" {
                let mut j = i + 1;
                while j < lines.len() {
                    let (jls, jle, jnext) = lines[j];
                    let inner = source[jls..jle].trim();
                    if inner == ")" {
                        break;
                    }
                    if compact_ws(inner) == spec_compact {
                        let mut out = String::with_capacity(source.len());
                        out.push_str(&source[..jls]);
                        out.push_str(&source[jnext..]);
                        return Ok(out);
                    }
                    j += 1;
                }
                i = j + 1;
                continue;
            } else if let Some(rest) = t.strip_prefix("import ")
                && compact_ws(rest.trim()) == spec_compact
            {
                let mut out = String::with_capacity(source.len());
                out.push_str(&source[..ls]);
                out.push_str(&source[next_start..]);
                return Ok(collapse_triple_eol(out, eol));
            }
            i += 1;
        }
        return Ok(source.to_string());
    }

    let target_compact = compact_ws(trimmed);
    let mut i = 0usize;
    while i < lines.len() {
        let (ls, le, _) = lines[i];
        let line = &source[ls..le];
        if is_import_line_start(line, lang) {
            let end_idx = statement_end_line_index(source, &lines, i, lang);
            let stmt_slice = &source[lines[i].0..lines[end_idx].1];
            if compact_ws(stmt_slice) == target_compact {
                let mut out = String::with_capacity(source.len());
                out.push_str(&source[..lines[i].0]);
                out.push_str(&source[lines[end_idx].2..]);
                return Ok(collapse_triple_eol(out, eol));
            }
            i = end_idx + 1;
        } else {
            i += 1;
        }
    }
    Ok(source.to_string())
}

fn collapse_triple_eol(mut out: String, eol: Eol) -> String {
    let triple = format!("{}{}{}", eol.as_str(), eol.as_str(), eol.as_str());
    let double = format!("{}{}", eol.as_str(), eol.as_str());
    while out.contains(&triple) {
        out = out.replace(&triple, &double);
    }
    out
}

fn do_replace_lines(
    source: &str,
    start_line: usize,
    end_line: usize,
    content: &str,
    auto_indent: bool,
    eol: Eol,
) -> Result<String> {
    if start_line == 0 || end_line < start_line {
        return Err(SympatchError::InvalidOperation {
            message: format!("invalid line range {start_line}..={end_line}"),
        });
    }
    let bom_offset = if source.starts_with(UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    };
    let spans = collect_line_spans_from(source, bom_offset);
    if spans.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "cannot replace lines in an empty file; use create_file".into(),
        });
    }
    if end_line > spans.len() {
        return Err(SympatchError::InvalidOperation {
            message: format!(
                "line range {start_line}..={end_line} out of bounds (file has {} lines)",
                spans.len()
            ),
        });
    }

    let start_byte = spans[start_line - 1].0;
    let (_, end_no_eol, end_with_eol) = spans[end_line - 1];

    if content.is_empty() {
        let mut out = String::with_capacity(source.len());
        out.push_str(&source[..start_byte]);
        out.push_str(&source[end_with_eol..]);
        return Ok(out);
    }

    let had_trailing_eol = end_with_eol > end_no_eol;
    let mut body = content;
    if had_trailing_eol {
        if let Some(stripped) = body.strip_suffix("\r\n") {
            body = stripped;
        } else if let Some(stripped) = body.strip_suffix('\n') {
            body = stripped;
        }
    }

    let formatted = if auto_indent {
        let base_indent = line_indent_at(source, start_byte);
        normalize_eol(&reindent_block(body, base_indent), eol)
    } else {
        normalize_eol(body, eol)
    };

    let mut out = String::with_capacity(source.len() + formatted.len() + 4);
    out.push_str(&source[..start_byte]);
    out.push_str(&formatted);
    if had_trailing_eol {
        out.push_str(eol.as_str());
    }
    out.push_str(&source[end_with_eol..]);
    Ok(out)
}

fn compact_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn do_ensure_import(source: &str, lang: Language, raw_import: &str, eol: Eol) -> Result<String> {
    let trimmed = trim_outer_blank_lines(raw_import).trim();
    if trimmed.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "ensure_import statement must not be empty".into(),
        });
    }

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
            message: format!("ensure_import is not supported for {} files", lang.as_str()),
        });
    }

    let e = eol.as_str();
    let bom_offset = if source.starts_with(UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    };

    // Special handling for Go grouped `import ( ... )` blocks and single `import "..."` lines.
    if lang == Language::Go {
        return do_ensure_go_import(source, bom_offset, trimmed, eol);
    }

    // Collect line spans after optional BOM.
    let lines = collect_line_spans_from(source, bom_offset);

    // 1. Idempotency check: check if statement already exists (ignoring horizontal/vertical whitespace drift).
    let target_compact = compact_ws(trimmed);
    if has_matching_import_statement(source, &lines, lang, &target_compact) {
        return Ok(source.to_string());
    }

    // 2. Find insertion offset: after the last top-level import block, or after language header.
    let (insert_at, add_trailing_blank) =
        find_import_insert_offset(source, &lines, bom_offset, lang);

    let normalized_import = normalize_eol(trimmed, eol);
    let mut out = String::with_capacity(source.len() + normalized_import.len() + 8);
    out.push_str(&source[..insert_at]);
    if insert_at > bom_offset && !source[..insert_at].ends_with('\n') {
        out.push_str(e);
    }
    out.push_str(&normalized_import);
    out.push_str(e);
    if add_trailing_blank
        && insert_at < source.len()
        && !source[insert_at..].starts_with(['\r', '\n'])
    {
        out.push_str(e);
    }
    out.push_str(&source[insert_at..]);
    Ok(out)
}

fn collect_line_spans_from(source: &str, start_offset: usize) -> Vec<(usize, usize, usize)> {
    let mut lines = Vec::new();
    let bytes = source.as_bytes();
    let mut start = start_offset;
    let mut i = start_offset;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end_no_eol = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            lines.push((start, end_no_eol, i + 1));
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        lines.push((start, bytes.len(), bytes.len()));
    }
    lines
}

fn is_import_line_start(line: &str, lang: Language) -> bool {
    if line.starts_with([' ', '\t']) {
        return false;
    }
    let t = line.trim_start();
    match lang {
        Language::Rust => {
            t.starts_with("use ")
                || t.starts_with("pub use ")
                || t.starts_with("pub(crate) use ")
                || t.starts_with("pub(super) use ")
        }
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
            t.starts_with("import ") || t.starts_with("import\"") || t.starts_with("import'")
        }
        Language::Python => t.starts_with("import ") || t.starts_with("from "),
        Language::C | Language::Cpp => {
            t.starts_with("#include ") || t.starts_with("#include<") || t.starts_with("#include\"")
        }
        Language::Java => t.starts_with("import "),
        Language::CSharp => {
            t.starts_with("using ") && !t.starts_with("using (") && !t.starts_with("using(")
        }
        Language::Php => t.starts_with("use "),
        Language::Ruby => t.starts_with("require ") || t.starts_with("require_relative "),
        Language::Bash => t.starts_with("source ") || t.starts_with(". "),
        _ => false,
    }
}

fn statement_end_line_index(
    source: &str,
    lines: &[(usize, usize, usize)],
    start_idx: usize,
    lang: Language,
) -> usize {
    let mut idx = start_idx;
    match lang {
        Language::Rust | Language::Java | Language::CSharp | Language::Php => {
            while idx + 1 < lines.len() {
                let (ls, le, _) = lines[idx];
                if source[ls..le].trim_end().ends_with(';') {
                    break;
                }
                idx += 1;
            }
        }
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
            let (ls0, le0, _) = lines[idx];
            if source[ls0..le0].contains('{') && !source[ls0..le0].contains('}') {
                while idx + 1 < lines.len() {
                    idx += 1;
                    let (ls, le, _) = lines[idx];
                    if source[ls..le].contains('}') {
                        break;
                    }
                }
            }
        }
        Language::Python => {
            let (ls0, le0, _) = lines[idx];
            if source[ls0..le0].contains('(') && !source[ls0..le0].contains(')') {
                while idx + 1 < lines.len() {
                    idx += 1;
                    let (ls, le, _) = lines[idx];
                    if source[ls..le].contains(')') {
                        break;
                    }
                }
            }
        }
        _ => {}
    }
    idx
}

fn has_matching_import_statement(
    source: &str,
    lines: &[(usize, usize, usize)],
    lang: Language,
    target_compact: &str,
) -> bool {
    let mut i = 0usize;
    while i < lines.len() {
        let (ls, le, _) = lines[i];
        let line = &source[ls..le];
        if is_import_line_start(line, lang) {
            let end_idx = statement_end_line_index(source, lines, i, lang);
            let stmt_slice = &source[lines[i].0..lines[end_idx].1];
            if compact_ws(stmt_slice) == target_compact {
                return true;
            }
            i = end_idx + 1;
        } else {
            i += 1;
        }
    }
    false
}

fn find_import_insert_offset(
    source: &str,
    lines: &[(usize, usize, usize)],
    bom_offset: usize,
    lang: Language,
) -> (usize, bool) {
    // 1. If any top-level imports already exist, insert immediately after the last one.
    let mut last_import_end: Option<usize> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let (ls, le, _) = lines[i];
        let line = &source[ls..le];
        if is_import_line_start(line, lang) {
            let end_idx = statement_end_line_index(source, lines, i, lang);
            last_import_end = Some(lines[end_idx].2);
            i = end_idx + 1;
        } else {
            i += 1;
        }
    }
    if let Some(pos) = last_import_end {
        return (pos, false);
    }

    // 2. No imports yet: insert right after the language-specific leading header.
    let mut header_end = bom_offset;
    let mut idx = 0usize;
    while idx < lines.len() {
        let (ls, le, next_start) = lines[idx];
        let line = source[ls..le].trim();
        if line.is_empty() {
            header_end = next_start;
            idx += 1;
            continue;
        }
        let is_header = match lang {
            Language::Rust => {
                line.starts_with("//!")
                    || line.starts_with("#![")
                    || line.starts_with("extern crate ")
            }
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
                line.starts_with("\"use ") || line.starts_with("'use ") || line.starts_with("//")
            }
            Language::Python => {
                line.starts_with("#!") || line.starts_with("# -*-") || line.starts_with("# coding")
            }
            Language::C | Language::Cpp => line == "#pragma once",
            Language::Java => line.starts_with("package "),
            Language::CSharp => line.starts_with("namespace ") && line.ends_with(';'),
            Language::Php => {
                line.starts_with("<?php")
                    || line.starts_with("declare(")
                    || (line.starts_with("namespace ") && line.ends_with(';'))
            }
            Language::Ruby => line.starts_with("# frozen_string_literal") || line.starts_with("#!"),
            Language::Bash => line.starts_with("#!") || line.starts_with("set -"),
            _ => false,
        };
        if is_header {
            header_end = next_start;
            idx += 1;
        } else {
            break;
        }
    }
    (header_end, true)
}

fn do_ensure_go_import(
    source: &str,
    bom_offset: usize,
    raw_import: &str,
    eol: Eol,
) -> Result<String> {
    let e = eol.as_str();
    let spec = raw_import
        .strip_prefix("import ")
        .map(str::trim)
        .unwrap_or(raw_import);
    let spec_compact = compact_ws(spec);
    let lines = collect_line_spans_from(source, bom_offset);

    // Check existing grouped `import ( ... )` block or single `import "..."` lines.
    let mut group_close_line_start: Option<usize> = None;
    let mut last_single_import_end: Option<usize> = None;
    let mut package_line_end: Option<usize> = None;

    let mut i = 0usize;
    while i < lines.len() {
        let (ls, le, next_start) = lines[i];
        let trimmed = source[ls..le].trim();
        if trimmed.starts_with("package ") && package_line_end.is_none() {
            package_line_end = Some(next_start);
        } else if trimmed.starts_with("import (") || trimmed == "import(" {
            let mut j = i + 1;
            while j < lines.len() {
                let (jls, jle, _) = lines[j];
                let inner = source[jls..jle].trim();
                if inner == ")" {
                    group_close_line_start = Some(jls);
                    break;
                }
                if compact_ws(inner) == spec_compact {
                    return Ok(source.to_string());
                }
                j += 1;
            }
            i = j + 1;
            continue;
        } else if let Some(rest) = trimmed.strip_prefix("import ") {
            if compact_ws(rest.trim()) == spec_compact {
                return Ok(source.to_string());
            }
            last_single_import_end = Some(next_start);
        }
        i += 1;
    }

    if let Some(close_start) = group_close_line_start {
        let inserted = format!("\t{spec}{e}");
        let mut out = String::with_capacity(source.len() + inserted.len());
        out.push_str(&source[..close_start]);
        out.push_str(&inserted);
        out.push_str(&source[close_start..]);
        return Ok(out);
    }

    if let Some(pos) = last_single_import_end {
        let inserted = format!("import {spec}{e}");
        let mut out = String::with_capacity(source.len() + inserted.len());
        out.push_str(&source[..pos]);
        if pos > bom_offset && !source[..pos].ends_with('\n') {
            out.push_str(e);
        }
        out.push_str(&inserted);
        out.push_str(&source[pos..]);
        return Ok(out);
    }

    let pos = package_line_end.unwrap_or(bom_offset);
    let mut out = String::with_capacity(source.len() + spec.len() + 16);
    out.push_str(&source[..pos]);
    if pos > bom_offset && !source[..pos].ends_with('\n') {
        out.push_str(e);
    }
    if pos > bom_offset {
        out.push_str(e);
    }
    out.push_str(&format!("import {spec}{e}"));
    if pos < source.len() && !source[pos..].starts_with(['\r', '\n']) {
        out.push_str(e);
    }
    out.push_str(&source[pos..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_body_preserves_signature_docs_and_attributes() {
        let src = r#"/// Adds two numbers.
#[inline]
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}
"#;
        let out = apply_ops_in_memory(
            src,
            Language::Rust,
            "math.rs",
            &[PatchOp::ReplaceBody {
                symbol: "add".into(),
                content: "let sum = a.saturating_add(b);\nsum".into(),
                expected_symbol_hash: None,
            }],
            &PatchOptions::default(),
        )
        .unwrap();

        assert!(out.syntax_valid);
        assert!(out.changed);
        assert!(out.patched_source.contains("/// Adds two numbers."));
        assert!(out.patched_source.contains("#[inline]"));
        assert!(out.patched_source.contains(
            "pub fn add(a: i32, b: i32) -> i32 {\n    let sum = a.saturating_add(b);\n    sum\n}"
        ));
    }

    #[test]
    fn insert_inside_impl_and_class_auto_indents() {
        let src = r#"pub struct Counter {
    n: usize,
}

impl Counter {
    pub fn get(&self) -> usize {
        self.n
    }
}
"#;
        let out = apply_ops_in_memory(
            src,
            Language::Rust,
            "counter.rs",
            &[PatchOp::InsertInside {
                symbol: "impl Counter".into(),
                content: "pub fn reset(&mut self) {\n    self.n = 0;\n}".into(),
                position: Some(InsertPosition::Bottom),
                expected_symbol_hash: None,
            }],
            &PatchOptions::default(),
        )
        .unwrap();

        assert!(out.syntax_valid);
        assert!(
            out.patched_source
                .contains("    pub fn reset(&mut self) {\n        self.n = 0;\n    }\n}")
        );
    }

    #[test]
    fn rejects_syntax_error_before_write() {
        let src = "pub fn ok() -> i32 {\n    1\n}\n";
        let err = apply_ops_in_memory(
            src,
            Language::Rust,
            "ok.rs",
            &[PatchOp::ReplaceBody {
                symbol: "ok".into(),
                content: "let x = (1 + ;".into(),
                expected_symbol_hash: None,
            }],
            &PatchOptions::default(),
        )
        .unwrap_err();

        assert!(matches!(err, SympatchError::SyntaxErrorIntroduced { .. }));
    }

    #[test]
    fn rename_symbol_skips_comments_and_strings() {
        let src = r#"// compute_tax calculates tax.
pub fn compute_tax(amount: f64) -> f64 {
    let label = "compute_tax";
    let _ = label;
    amount * 0.1
}

pub fn total(amount: f64) -> f64 {
    amount + compute_tax(amount)
}
"#;
        let out = apply_ops_in_memory(
            src,
            Language::Rust,
            "tax.rs",
            &[PatchOp::RenameSymbol {
                symbol: "compute_tax".into(),
                new_name: "calc_vat".into(),
                scope: None,
                expected_symbol_hash: None,
            }],
            &PatchOptions::default(),
        )
        .unwrap();

        assert!(out.syntax_valid);
        assert!(
            out.patched_source
                .contains("// compute_tax calculates tax.")
        );
        assert!(out.patched_source.contains("let label = \"compute_tax\";"));
        assert!(out.patched_source.contains("pub fn calc_vat(amount: f64)"));
        assert!(out.patched_source.contains("amount + calc_vat(amount)"));
    }

    #[test]
    fn python_replace_body_and_insert_inside() {
        let src = r#"class Calc:
    @staticmethod
    def add(a: int, b: int) -> int:
        return a + b
"#;
        let out = apply_ops_in_memory(
            src,
            Language::Python,
            "calc.py",
            &[
                PatchOp::ReplaceBody {
                    symbol: "Calc.add".into(),
                    content: "total = a + b\nreturn total".into(),
                    expected_symbol_hash: None,
                },
                PatchOp::InsertInside {
                    symbol: "Calc".into(),
                    content: "def sub(self, a: int, b: int) -> int:\n    return a - b".into(),
                    position: Some(InsertPosition::Bottom),
                    expected_symbol_hash: None,
                },
            ],
            &PatchOptions::default(),
        )
        .unwrap();

        assert!(out.syntax_valid);
        assert!(out.patched_source.contains("@staticmethod"));
        assert!(
            out.patched_source
                .contains("        total = a + b\n        return total")
        );
        assert!(
            out.patched_source
                .contains("    def sub(self, a: int, b: int) -> int:\n        return a - b")
        );
    }

    #[test]
    fn delete_symbol_removes_docs_and_attributes_cleanly() {
        let src = r#"pub fn first() -> i32 {
    1
}

/// Deprecated helper.
#[allow(dead_code)]
pub fn obsolete() -> i32 {
    2
}

pub fn last() -> i32 {
    3
}
"#;
        let out = apply_ops_in_memory(
            src,
            Language::Rust,
            "del.rs",
            &[PatchOp::DeleteSymbol {
                symbol: "obsolete".into(),
                expected_symbol_hash: None,
            }],
            &PatchOptions::default(),
        )
        .unwrap();

        assert!(out.syntax_valid);
        assert!(!out.patched_source.contains("obsolete"));
        assert!(!out.patched_source.contains("Deprecated helper"));
        assert!(!out.patched_source.contains("#[allow(dead_code)]"));
        assert!(!out.patched_source.contains("\n\n\n"));
        assert!(out.patched_source.contains("pub fn first()"));
        assert!(out.patched_source.contains("pub fn last()"));
    }
}

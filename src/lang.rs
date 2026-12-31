use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tree_sitter::{Language as TsLanguage, Node, Parser, Tree};

use crate::error::{Result, SymbolCandidate, SympatchError, SyntaxErrorInfo};
use crate::hash;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Python,
    Go,
    C,
    Cpp,
    Json,
    Toml,
}

impl Language {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "mjs" | "cjs" => Some(Self::JavaScript),
            "jsx" => Some(Self::Jsx),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            "c" | "h" => Some(Self::C),
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "ipp" | "tpp" => Some(Self::Cpp),
            "json" => Some(Self::Json),
            "toml" => Some(Self::Toml),
            _ => None,
        }
    }

    pub fn ts_language(self) -> Option<TsLanguage> {
        match self {
            Self::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
            Self::TypeScript => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
            Self::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
            Self::JavaScript | Self::Jsx => Some(tree_sitter_javascript::LANGUAGE.into()),
            Self::Python => Some(tree_sitter_python::LANGUAGE.into()),
            Self::Go => Some(tree_sitter_go::LANGUAGE.into()),
            Self::C => Some(tree_sitter_c::LANGUAGE.into()),
            Self::Cpp => Some(tree_sitter_cpp::LANGUAGE.into()),
            Self::Json => Some(tree_sitter_json::LANGUAGE.into()),
            Self::Toml => None,
        }
    }

    pub fn separator(self) -> &'static str {
        match self {
            Self::Rust | Self::C | Self::Cpp => "::",
            Self::TypeScript
            | Self::Tsx
            | Self::JavaScript
            | Self::Jsx
            | Self::Python
            | Self::Go
            | Self::Json
            | Self::Toml => ".",
        }
    }

    pub fn uses_braces(self) -> bool {
        !matches!(self, Self::Python | Self::Toml)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Jsx => "jsx",
            Self::Python => "python",
            Self::Go => "go",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Json => "json",
            Self::Toml => "toml",
        }
    }
}

/// Returns true for well-known JSON-with-comments config files (`tsconfig.json`, `plugin.json`, etc.).
pub fn is_jsonc_path(path_label: &str) -> bool {
    let Some(name) = Path::new(path_label)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
    else {
        return false;
    };
    name.starts_with("tsconfig")
        || name.starts_with("jsconfig")
        || matches!(
            name.as_str(),
            "plugin.json" | "settings.json" | "launch.json" | "tasks.json" | "keybindings.json"
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Impl,
    Class,
    Interface,
    TypeAlias,
    Const,
    Static,
    Var,
    Module,
    Macro,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::TypeAlias => "type_alias",
            Self::Const => "const",
            Self::Static => "static",
            Self::Var => "var",
            Self::Module => "module",
            Self::Macro => "macro",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symbol {
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    /// Core AST node span (e.g. `pub fn foo() { ... }`).
    pub span: ByteSpan,
    /// Full span including contiguous leading doc comments, attributes, or decorators.
    pub full_span: ByteSpan,
    /// Body span (e.g. `{ ... }` block or Python indented suite) when present.
    pub body_span: Option<ByteSpan>,
    /// 1-indexed start line of `full_span`.
    pub start_line: usize,
    /// 1-indexed end line of `full_span`.
    pub end_line: usize,
    /// Compact single-line signature summary.
    pub signature: String,
    /// Deterministic BLAKE3 hash of `source[full_span]`.
    pub symbol_hash: String,
    /// 0-based ordinal when multiple symbols share the same `qualified_name`.
    pub occurrence: usize,
}

impl Symbol {
    /// Returns `qualified_name` or `qualified_name#occurrence` when disambiguation is helpful.
    pub fn disambiguated_name(&self) -> String {
        format!("{}#{}", self.qualified_name, self.occurrence)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outline {
    pub path: String,
    pub language: Language,
    pub file_hash: String,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub syntax_errors: Vec<SyntaxErrorInfo>,
    pub symbols: Vec<Symbol>,
}

pub fn parse_source(source: &str, lang: Language, path_label: &str) -> Result<Tree> {
    let ts_lang = lang
        .ts_language()
        .ok_or_else(|| SympatchError::ParseFailed {
            path: path_label.to_string(),
        })?;
    let mut parser = Parser::new();
    parser
        .set_language(&ts_lang)
        .map_err(|_| SympatchError::ParseFailed {
            path: path_label.to_string(),
        })?;
    parser
        .parse(source, None)
        .ok_or_else(|| SympatchError::ParseFailed {
            path: path_label.to_string(),
        })
}

/// Validate syntax for any supported language (Tree-sitter AST languages + TOML).
pub fn check_syntax_errors(
    source: &str,
    lang: Language,
    path_label: &str,
) -> Result<Vec<SyntaxErrorInfo>> {
    if lang == Language::Toml {
        return Ok(find_toml_syntax_errors(source));
    }
    let tree = parse_source(source, lang, path_label)?;
    Ok(find_syntax_errors(&tree, source))
}

fn find_toml_syntax_errors(source: &str) -> Vec<SyntaxErrorInfo> {
    match toml::from_str::<toml::Value>(source) {
        Ok(_) => Vec::new(),
        Err(err) => {
            let byte_offset = err.span().map(|s| s.start).unwrap_or(0).min(source.len());
            let (line, column) = line_col_at(source, byte_offset);
            let snippet = source
                .lines()
                .nth(line.saturating_sub(1))
                .unwrap_or("")
                .trim()
                .chars()
                .take(120)
                .collect();
            vec![SyntaxErrorInfo {
                line,
                column,
                kind: format!("TOML_ERROR: {}", err.message()),
                snippet,
            }]
        }
    }
}

fn line_col_at(source: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(source.len());
    let prefix = &source[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let last_nl = prefix.rfind('\n').map(|p| p + 1).unwrap_or(0);
    let column = prefix[last_nl..].chars().count() + 1;
    (line, column)
}

/// Collect all `ERROR` and `MISSING` syntax nodes from a Tree-sitter syntax tree.
pub fn find_syntax_errors(tree: &Tree, source: &str) -> Vec<SyntaxErrorInfo> {
    let mut errors = Vec::new();
    let mut cursor = tree.walk();
    let mut visited_children = false;

    loop {
        let node = cursor.node();
        if !visited_children && (node.is_error() || node.is_missing()) {
            let pos = node.start_position();
            let line_num = pos.row + 1;
            let col_num = pos.column + 1;
            let kind = if node.is_missing() {
                format!("MISSING {}", node.kind())
            } else {
                "ERROR".to_string()
            };
            let snippet = source
                .lines()
                .nth(pos.row)
                .unwrap_or("")
                .trim()
                .chars()
                .take(120)
                .collect();
            errors.push(SyntaxErrorInfo {
                line: line_num,
                column: col_num,
                kind,
                snippet,
            });
            // Do not descend into an ERROR node to avoid noisy duplicate inner reports.
            visited_children = true;
            continue;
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

    errors
}

/// Index all top-level and nested symbols in `source`.
pub fn index_source(source: &str, lang: Language, path_label: &str) -> Result<Outline> {
    let mut symbols = Vec::new();
    let syntax_errors = if lang == Language::Toml {
        collect_toml_sections(source, &mut symbols);
        find_toml_syntax_errors(source)
    } else {
        let tree = parse_source(source, lang, path_label)?;
        let errs = find_syntax_errors(&tree, source);
        let mut scope: Vec<String> = Vec::new();
        match lang {
            Language::Rust => collect_rust(tree.root_node(), source, &mut scope, &mut symbols),
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
                collect_ts_js(tree.root_node(), source, lang, &mut scope, &mut symbols)
            }
            Language::Python => collect_python(tree.root_node(), source, &mut scope, &mut symbols),
            Language::Go => collect_go(tree.root_node(), source, &scope, &mut symbols),
            Language::C | Language::Cpp => {
                collect_c_cpp(tree.root_node(), source, lang, &mut scope, &mut symbols)
            }
            Language::Json => collect_json(tree.root_node(), source, &mut symbols),
            Language::Toml => unreachable!(),
        }
        errs
    };

    // Assign deterministic occurrence ordinals per qualified_name.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for sym in &mut symbols {
        let entry = counts.entry(sym.qualified_name.clone()).or_insert(0);
        sym.occurrence = *entry;
        *entry += 1;
    }

    let total_lines = if source.is_empty() {
        0
    } else {
        source.lines().count()
    };

    Ok(Outline {
        path: path_label.to_string(),
        language: lang,
        file_hash: hash::file_hash(source),
        total_lines,
        total_bytes: source.len(),
        syntax_errors,
        symbols,
    })
}

/// Resolve a symbol query against an indexed symbol list.
///
/// Accepts:
/// - Exact `qualified_name` (e.g. `AuthService::refresh` or `UserService.login`)
/// - Exact `qualified_name#ordinal` (e.g. `impl Foo#1` or `Foo::new#0`)
/// - Unambiguous short `name` (e.g. `refresh`)
pub fn resolve_symbol<'a>(symbols: &'a [Symbol], query: &str) -> Result<&'a Symbol> {
    let (base_query, requested_ord) = parse_ordinal_query(query);

    let qualified_matches: Vec<&Symbol> = symbols
        .iter()
        .filter(|s| s.qualified_name == base_query)
        .collect();

    if !qualified_matches.is_empty() {
        return pick_match(query, qualified_matches, requested_ord);
    }

    let short_matches: Vec<&Symbol> = symbols.iter().filter(|s| s.name == base_query).collect();
    if !short_matches.is_empty() {
        return pick_match(query, short_matches, requested_ord);
    }

    Err(SympatchError::SymbolNotFound {
        symbol: query.to_string(),
        available: symbols.iter().map(|s| s.qualified_name.clone()).collect(),
    })
}

fn parse_ordinal_query(query: &str) -> (&str, Option<usize>) {
    if let Some((prefix, suffix)) = query.rsplit_once('#')
        && !prefix.is_empty()
        && let Ok(ord) = suffix.parse::<usize>()
    {
        return (prefix, Some(ord));
    }
    (query, None)
}

fn pick_match<'a>(
    raw_query: &str,
    matches: Vec<&'a Symbol>,
    requested_ord: Option<usize>,
) -> Result<&'a Symbol> {
    if let Some(ord) = requested_ord {
        if let Some(sym) = matches.iter().copied().find(|s| s.occurrence == ord) {
            return Ok(sym);
        }
        if let Some(&sym) = matches.get(ord) {
            return Ok(sym);
        }
        return Err(SympatchError::SymbolNotFound {
            symbol: raw_query.to_string(),
            available: matches.iter().map(|s| s.disambiguated_name()).collect(),
        });
    }

    if matches.len() == 1 {
        return Ok(matches[0]);
    }

    let candidates = matches
        .into_iter()
        .map(|s| SymbolCandidate {
            qualified_name: s.qualified_name.clone(),
            disambiguated: s.disambiguated_name(),
            kind: s.kind.as_str().to_string(),
            start_line: s.start_line,
            end_line: s.end_line,
            symbol_hash: s.symbol_hash.clone(),
        })
        .collect();

    Err(SympatchError::AmbiguousSymbol {
        symbol: raw_query.to_string(),
        candidates,
    })
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

fn make_qualified(scope: &[String], name: &str, sep: &str) -> String {
    if scope.is_empty() {
        name.to_string()
    } else {
        format!("{}{}{}", scope.join(sep), sep, name)
    }
}

fn build_signature(source: &str, node: Node<'_>, body: Option<Node<'_>>) -> String {
    let end = body
        .map(|b| b.start_byte())
        .unwrap_or_else(|| node.end_byte());
    let raw = &source[node.start_byte()..end.max(node.start_byte())];
    let compact: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['{', ':'])
        .trim()
        .to_string();
    if compact.len() > 160 {
        let mut s: String = compact.chars().take(157).collect();
        s.push_str("...");
        s
    } else {
        compact
    }
}

fn line_number_at(source: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(source.len());
    source[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

fn build_symbol(
    source: &str,
    name: String,
    qualified_name: String,
    kind: SymbolKind,
    core_node: Node<'_>,
    full_start_byte: usize,
    body_node: Option<Node<'_>>,
) -> Symbol {
    let span = ByteSpan {
        start: core_node.start_byte(),
        end: core_node.end_byte(),
    };
    let full_span = ByteSpan {
        start: full_start_byte.min(span.start),
        end: span.end,
    };
    let body_span = body_node.map(|b| ByteSpan {
        start: b.start_byte(),
        end: b.end_byte(),
    });
    let start_line = line_number_at(source, full_span.start);
    let end_line = line_number_at(source, full_span.end.saturating_sub(1).max(full_span.start));
    let signature = build_signature(source, core_node, body_node);
    let symbol_hash = hash::symbol_hash(&source[full_span.start..full_span.end]);

    Symbol {
        name,
        qualified_name,
        kind,
        span,
        full_span,
        body_span,
        start_line,
        end_line,
        signature,
        symbol_hash,
        occurrence: 0,
    }
}

/// Walk backwards over immediately contiguous leading comments / attributes.
fn leading_start_byte(node: Node<'_>, source: &str, lang: Language) -> usize {
    let mut current = node;
    let mut start = node.start_byte();

    while let Some(prev) = current.prev_sibling() {
        let prev_row = prev.end_position().row;
        let curr_row = current.start_position().row;
        // Stop on blank line gap (> 1 row between previous node end and current node start).
        if curr_row > prev_row + 1 {
            break;
        }

        let is_attached = match lang {
            Language::Rust => match prev.kind() {
                "attribute_item" => true,
                "line_comment" => {
                    let txt = node_text(prev, source).trim_start();
                    !txt.starts_with("//!")
                }
                "block_comment" => {
                    let txt = node_text(prev, source).trim_start();
                    !txt.starts_with("/*!")
                }
                _ => false,
            },
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
                matches!(prev.kind(), "comment" | "decorator")
            }
            Language::Python => matches!(prev.kind(), "comment" | "decorator"),
            Language::Go | Language::C | Language::Cpp | Language::Json => prev.kind() == "comment",
            Language::Toml => false,
        };

        if !is_attached {
            break;
        }

        start = prev.start_byte();
        current = prev;
    }

    start
}

// ============================================================================
// Rust
// ============================================================================

fn collect_rust(node: Node<'_>, source: &str, scope: &mut Vec<String>, out: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "function_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let kind = if scope.is_empty() {
                        SymbolKind::Function
                    } else {
                        SymbolKind::Method
                    };
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Rust);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source, name, qname, kind, child, full_start, body,
                    ));
                }
            }
            "struct_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Rust);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source,
                        name,
                        qname,
                        SymbolKind::Struct,
                        child,
                        full_start,
                        body,
                    ));
                }
            }
            "enum_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Rust);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source,
                        name,
                        qname,
                        SymbolKind::Enum,
                        child,
                        full_start,
                        body,
                    ));
                }
            }
            "trait_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Rust);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        qname,
                        SymbolKind::Trait,
                        child,
                        full_start,
                        body,
                    ));
                    if let Some(b) = body {
                        scope.push(name);
                        collect_rust(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            "impl_item" => {
                let (impl_name, method_scope) = rust_impl_names(child, source);
                let qname = make_qualified(scope, &impl_name, "::");
                let full_start = leading_start_byte(child, source, Language::Rust);
                let body = child.child_by_field_name("body");
                out.push(build_symbol(
                    source,
                    impl_name,
                    qname,
                    SymbolKind::Impl,
                    child,
                    full_start,
                    body,
                ));
                if let Some(b) = body {
                    scope.push(method_scope);
                    collect_rust(b, source, scope, out);
                    scope.pop();
                }
            }
            "mod_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Rust);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        qname,
                        SymbolKind::Module,
                        child,
                        full_start,
                        body,
                    ));
                    if let Some(b) = body {
                        scope.push(name);
                        collect_rust(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            "const_item" | "static_item" | "type_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Rust);
                    let kind = match child.kind() {
                        "const_item" => SymbolKind::Const,
                        "static_item" => SymbolKind::Static,
                        _ => SymbolKind::TypeAlias,
                    };
                    out.push(build_symbol(
                        source, name, qname, kind, child, full_start, None,
                    ));
                }
            }
            "macro_definition" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Rust);
                    out.push(build_symbol(
                        source,
                        name,
                        qname,
                        SymbolKind::Macro,
                        child,
                        full_start,
                        None,
                    ));
                }
            }
            _ => {}
        }
    }
}

fn rust_impl_names(node: Node<'_>, source: &str) -> (String, String) {
    let ty = node
        .child_by_field_name("type")
        .map(|n| clean_type_name(node_text(n, source)))
        .unwrap_or_else(|| "Unknown".to_string());
    if let Some(tr) = node.child_by_field_name("trait") {
        let tr_name = clean_type_name(node_text(tr, source));
        let full = format!("impl {tr_name} for {ty}");
        (full.clone(), full)
    } else {
        (format!("impl {ty}"), ty)
    }
}

fn clean_type_name(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ============================================================================
// TypeScript / TSX / JavaScript / JSX
// ============================================================================

fn collect_ts_js(
    node: Node<'_>,
    source: &str,
    lang: Language,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "export_statement" {
            if let Some(decl) = child.child_by_field_name("declaration") {
                index_ts_js_decl(child, decl, source, lang, scope, out);
            }
            continue;
        }
        index_ts_js_decl(child, child, source, lang, scope, out);
    }
}

fn index_ts_js_decl(
    outer_node: Node<'_>,
    decl: Node<'_>,
    source: &str,
    lang: Language,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    match decl.kind() {
        "function_declaration" | "generator_function_declaration" => {
            if let Some(name_node) = decl.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let qname = make_qualified(scope, &name, ".");
                let full_start = leading_start_byte(outer_node, source, lang);
                let body = decl.child_by_field_name("body");
                out.push(build_symbol(
                    source,
                    name,
                    qname,
                    SymbolKind::Function,
                    outer_node,
                    full_start,
                    body,
                ));
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(name_node) = decl.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let qname = make_qualified(scope, &name, ".");
                let full_start = leading_start_byte(outer_node, source, lang);
                let body = decl.child_by_field_name("body");
                out.push(build_symbol(
                    source,
                    name.clone(),
                    qname,
                    SymbolKind::Class,
                    outer_node,
                    full_start,
                    body,
                ));
                if let Some(b) = body {
                    scope.push(name);
                    collect_ts_js_class_members(b, source, lang, scope, out);
                    scope.pop();
                }
            }
        }
        "interface_declaration" => {
            if let Some(name_node) = decl.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let qname = make_qualified(scope, &name, ".");
                let full_start = leading_start_byte(outer_node, source, lang);
                let body = decl.child_by_field_name("body");
                out.push(build_symbol(
                    source,
                    name,
                    qname,
                    SymbolKind::Interface,
                    outer_node,
                    full_start,
                    body,
                ));
            }
        }
        "type_alias_declaration" => {
            if let Some(name_node) = decl.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let qname = make_qualified(scope, &name, ".");
                let full_start = leading_start_byte(outer_node, source, lang);
                out.push(build_symbol(
                    source,
                    name,
                    qname,
                    SymbolKind::TypeAlias,
                    outer_node,
                    full_start,
                    None,
                ));
            }
        }
        "enum_declaration" => {
            if let Some(name_node) = decl.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let qname = make_qualified(scope, &name, ".");
                let full_start = leading_start_byte(outer_node, source, lang);
                let body = decl.child_by_field_name("body");
                out.push(build_symbol(
                    source,
                    name,
                    qname,
                    SymbolKind::Enum,
                    outer_node,
                    full_start,
                    body,
                ));
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            // Index single-declarator top-level `const foo = (...) => { ... }` or function expressions.
            let mut declarators = Vec::new();
            let mut cur = decl.walk();
            for ch in decl.children(&mut cur) {
                if ch.kind() == "variable_declarator" {
                    declarators.push(ch);
                }
            }
            if declarators.len() == 1 {
                let d = declarators[0];
                if let (Some(name_node), Some(val)) = (
                    d.child_by_field_name("name"),
                    d.child_by_field_name("value"),
                ) && name_node.kind() == "identifier"
                {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(outer_node, source, lang);
                    let (kind, body) = match val.kind() {
                        "arrow_function" | "function_expression" | "generator_function" => {
                            let b = val
                                .child_by_field_name("body")
                                .filter(|n| n.kind() == "statement_block");
                            (SymbolKind::Function, b)
                        }
                        _ => (SymbolKind::Const, None),
                    };
                    out.push(build_symbol(
                        source, name, qname, kind, outer_node, full_start, body,
                    ));
                }
            }
        }
        _ => {}
    }
}

fn collect_ts_js_class_members(
    class_body: Node<'_>,
    source: &str,
    lang: Language,
    scope: &[String],
    out: &mut Vec<Symbol>,
) {
    let mut cursor = class_body.walk();
    for child in class_body.children(&mut cursor) {
        if child.kind() == "method_definition"
            && let Some(name_node) = child.child_by_field_name("name")
        {
            let name = node_text(name_node, source).to_string();
            let qname = make_qualified(scope, &name, ".");
            let full_start = leading_start_byte(child, source, lang);
            let body = child.child_by_field_name("body");
            out.push(build_symbol(
                source,
                name,
                qname,
                SymbolKind::Method,
                child,
                full_start,
                body,
            ));
        }
    }
}

// ============================================================================
// Python
// ============================================================================

fn collect_python(node: Node<'_>, source: &str, scope: &mut Vec<String>, out: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let (outer, inner) = if child.kind() == "decorated_definition" {
            match child.child_by_field_name("definition") {
                Some(def) => (child, def),
                None => continue,
            }
        } else {
            (child, child)
        };

        match inner.kind() {
            "function_definition" => {
                if let Some(name_node) = inner.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let kind = if scope.is_empty() {
                        SymbolKind::Function
                    } else {
                        SymbolKind::Method
                    };
                    let qname = make_qualified(scope, &name, ".");
                    let full_start =
                        leading_start_byte(outer, source, Language::Python).min(outer.start_byte());
                    let body = inner.child_by_field_name("body");
                    out.push(build_symbol(
                        source, name, qname, kind, inner, full_start, body,
                    ));
                }
            }
            "class_definition" => {
                if let Some(name_node) = inner.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start =
                        leading_start_byte(outer, source, Language::Python).min(outer.start_byte());
                    let body = inner.child_by_field_name("body");
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        qname,
                        SymbolKind::Class,
                        inner,
                        full_start,
                        body,
                    ));
                    if let Some(b) = body {
                        scope.push(name);
                        collect_python(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            _ => {}
        }
    }
}

// ============================================================================
// Go
// ============================================================================

fn collect_go(node: Node<'_>, source: &str, scope: &[String], out: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "function_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::Go);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source,
                        name,
                        qname,
                        SymbolKind::Function,
                        child,
                        full_start,
                        body,
                    ));
                }
            }
            "method_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let recv_type = go_receiver_type(child, source);
                    let qname = match recv_type {
                        Some(rt) => format!("{rt}.{name}"),
                        None => name.clone(),
                    };
                    let full_start = leading_start_byte(child, source, Language::Go);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source,
                        name,
                        qname,
                        SymbolKind::Method,
                        child,
                        full_start,
                        body,
                    ));
                }
            }
            "type_declaration" => {
                let mut cur = child.walk();
                let specs: Vec<Node<'_>> = child
                    .children(&mut cur)
                    .filter(|c| c.kind() == "type_spec")
                    .collect();
                for spec in specs {
                    if let Some(name_node) = spec.child_by_field_name("name") {
                        let name = node_text(name_node, source).to_string();
                        let type_node = spec.child_by_field_name("type");
                        let (kind, body) = match type_node.map(|t| t.kind()) {
                            Some("struct_type") => {
                                let b = type_node.and_then(|t| {
                                    let mut c = t.walk();
                                    t.children(&mut c)
                                        .find(|n| n.kind() == "field_declaration_list")
                                });
                                (SymbolKind::Struct, b)
                            }
                            Some("interface_type") => (SymbolKind::Interface, type_node),
                            _ => (SymbolKind::TypeAlias, None),
                        };
                        let core = if child.named_child_count() == 1 {
                            child
                        } else {
                            spec
                        };
                        let full_start = leading_start_byte(core, source, Language::Go);
                        let qname = make_qualified(scope, &name, ".");
                        out.push(build_symbol(
                            source, name, qname, kind, core, full_start, body,
                        ));
                    }
                }
            }
            "const_declaration" | "var_declaration" => {
                let spec_kind = if child.kind() == "const_declaration" {
                    "const_spec"
                } else {
                    "var_spec"
                };
                let mut cur = child.walk();
                let specs: Vec<Node<'_>> = child
                    .children(&mut cur)
                    .filter(|c| c.kind() == spec_kind)
                    .collect();
                if specs.len() == 1
                    && let Some(name_node) = specs[0].child_by_field_name("name")
                {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::Go);
                    let kind = if child.kind() == "const_declaration" {
                        SymbolKind::Const
                    } else {
                        SymbolKind::Var
                    };
                    out.push(build_symbol(
                        source, name, qname, kind, child, full_start, None,
                    ));
                }
            }
            _ => {}
        }
    }
}

fn go_receiver_type(method_node: Node<'_>, source: &str) -> Option<String> {
    let recv = method_node.child_by_field_name("receiver")?;
    let mut cur = recv.walk();
    for ch in recv.children(&mut cur) {
        if ch.kind() == "parameter_declaration"
            && let Some(ty) = ch.child_by_field_name("type")
        {
            let raw = node_text(ty, source).trim();
            let stripped = raw.trim_start_matches('*').trim();
            return Some(stripped.to_string());
        }
    }
    None
}

// ============================================================================
// C / C++
// ============================================================================

fn collect_c_cpp(
    node: Node<'_>,
    source: &str,
    lang: Language,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        index_c_cpp_node(child, child, source, lang, scope, out);
    }
}

fn index_c_cpp_node(
    outer: Node<'_>,
    inner: Node<'_>,
    source: &str,
    lang: Language,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    match inner.kind() {
        "template_declaration" => {
            let mut cur = inner.walk();
            for ch in inner.children(&mut cur) {
                if matches!(
                    ch.kind(),
                    "function_definition" | "class_specifier" | "struct_specifier"
                ) {
                    index_c_cpp_node(outer, ch, source, lang, scope, out);
                    break;
                }
            }
        }
        "linkage_specification" => {
            if let Some(body) = inner.child_by_field_name("body") {
                collect_c_cpp(body, source, lang, scope, out);
            }
        }
        "namespace_definition" => {
            let name = inner
                .child_by_field_name("name")
                .map(|n| clean_type_name(node_text(n, source)))
                .unwrap_or_else(|| "anonymous".to_string());
            let qname = make_qualified(scope, &name, "::");
            let full_start = leading_start_byte(outer, source, lang);
            let body = inner.child_by_field_name("body");
            out.push(build_symbol(
                source,
                name.clone(),
                qname,
                SymbolKind::Module,
                outer,
                full_start,
                body,
            ));
            if let Some(b) = body {
                scope.push(name);
                collect_c_cpp(b, source, lang, scope, out);
                scope.pop();
            }
        }
        "declaration" | "field_declaration" => {
            // Look for top-level `struct Foo { ... };` / `class Bar { ... };` / `enum Baz { ... };`
            let mut cur = inner.walk();
            for ch in inner.children(&mut cur) {
                if matches!(
                    ch.kind(),
                    "struct_specifier" | "class_specifier" | "enum_specifier"
                ) && ch.child_by_field_name("body").is_some()
                {
                    index_c_cpp_node(outer, ch, source, lang, scope, out);
                }
            }
        }
        "struct_specifier" | "class_specifier" => {
            if let (Some(name_node), Some(body)) = (
                inner.child_by_field_name("name"),
                inner.child_by_field_name("body"),
            ) {
                let name = clean_type_name(node_text(name_node, source));
                let qname = make_qualified(scope, &name, "::");
                let full_start = leading_start_byte(outer, source, lang);
                let kind = if inner.kind() == "class_specifier" {
                    SymbolKind::Class
                } else {
                    SymbolKind::Struct
                };
                out.push(build_symbol(
                    source,
                    name.clone(),
                    qname,
                    kind,
                    outer,
                    full_start,
                    Some(body),
                ));
                if lang == Language::Cpp {
                    scope.push(name);
                    collect_c_cpp(body, source, lang, scope, out);
                    scope.pop();
                }
            }
        }
        "enum_specifier" => {
            if let (Some(name_node), Some(body)) = (
                inner.child_by_field_name("name"),
                inner.child_by_field_name("body"),
            ) {
                let name = clean_type_name(node_text(name_node, source));
                let qname = make_qualified(scope, &name, "::");
                let full_start = leading_start_byte(outer, source, lang);
                out.push(build_symbol(
                    source,
                    name,
                    qname,
                    SymbolKind::Enum,
                    outer,
                    full_start,
                    Some(body),
                ));
            }
        }
        "function_definition" => {
            if let Some(decl) = inner.child_by_field_name("declarator")
                && let Some((leaf, qualified_raw)) = extract_c_cpp_func_name(decl, source)
            {
                let is_method = !scope.is_empty() || qualified_raw.contains("::");
                let kind = if is_method {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let qname = make_qualified(scope, &qualified_raw, "::");
                let full_start = leading_start_byte(outer, source, lang);
                let body = inner.child_by_field_name("body");
                out.push(build_symbol(
                    source, leaf, qname, kind, outer, full_start, body,
                ));
            }
        }
        "type_definition" => {
            if let Some(decl) = inner.child_by_field_name("declarator")
                && let Some(name) = extract_c_cpp_leaf_ident(decl, source)
            {
                let qname = make_qualified(scope, &name, "::");
                let full_start = leading_start_byte(outer, source, lang);
                out.push(build_symbol(
                    source,
                    name,
                    qname,
                    SymbolKind::TypeAlias,
                    outer,
                    full_start,
                    None,
                ));
            }
        }
        "preproc_function_def" => {
            if let Some(name_node) = inner.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let qname = make_qualified(scope, &name, "::");
                let full_start = leading_start_byte(outer, source, lang);
                out.push(build_symbol(
                    source,
                    name,
                    qname,
                    SymbolKind::Macro,
                    outer,
                    full_start,
                    None,
                ));
            }
        }
        _ => {}
    }
}

fn extract_c_cpp_func_name(node: Node<'_>, source: &str) -> Option<(String, String)> {
    match node.kind() {
        "identifier" | "field_identifier" | "destructor_name" | "operator_name" => {
            let s = clean_type_name(node_text(node, source));
            Some((s.clone(), s))
        }
        "qualified_identifier" => {
            let full = clean_type_name(node_text(node, source));
            let leaf = full.rsplit("::").next().unwrap_or(&full).to_string();
            Some((leaf, full))
        }
        "function_declarator"
        | "pointer_declarator"
        | "reference_declarator"
        | "parenthesized_declarator"
        | "attributed_declarator" => {
            if let Some(inner) = node.child_by_field_name("declarator") {
                return extract_c_cpp_func_name(inner, source);
            }
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if let Some(res) = extract_c_cpp_func_name(ch, source) {
                    return Some(res);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_c_cpp_leaf_ident(node: Node<'_>, source: &str) -> Option<String> {
    if matches!(node.kind(), "type_identifier" | "identifier") {
        return Some(node_text(node, source).to_string());
    }
    if let Some(inner) = node.child_by_field_name("declarator") {
        return extract_c_cpp_leaf_ident(inner, source);
    }
    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        if let Some(id) = extract_c_cpp_leaf_ident(ch, source) {
            return Some(id);
        }
    }
    None
}

// ============================================================================
// JSON
// ============================================================================

fn collect_json(root: Node<'_>, source: &str, out: &mut Vec<Symbol>) {
    let mut cur = root.walk();
    for child in root.children(&mut cur) {
        if child.kind() == "object" {
            let mut obj_cur = child.walk();
            for member in child.children(&mut obj_cur) {
                if member.kind() == "pair"
                    && let Some(key_node) = member.child_by_field_name("key")
                {
                    let raw_key = node_text(key_node, source).trim();
                    let name = raw_key
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .unwrap_or(raw_key)
                        .to_string();
                    let val_node = member.child_by_field_name("value");
                    let body = val_node.filter(|v| v.kind() == "object");
                    let full_start = leading_start_byte(member, source, Language::Json);
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        name,
                        SymbolKind::Const,
                        member,
                        full_start,
                        body,
                    ));
                }
            }
        }
    }
}

// ============================================================================
// TOML
// ============================================================================

fn collect_toml_sections(source: &str, out: &mut Vec<Symbol>) {
    // Track line spans: (start_byte, end_byte_no_eol, end_byte_with_eol)
    let mut lines: Vec<(usize, usize, usize)> = Vec::new();
    let bytes = source.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let end_no_eol = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            lines.push((start, end_no_eol, i + 1));
            start = i + 1;
        }
    }
    if start < bytes.len() {
        lines.push((start, bytes.len(), bytes.len()));
    }

    // Locate section header lines `[table]` and `[[array_table]]` outside multiline strings.
    let mut headers: Vec<(usize, String)> = Vec::new();
    let mut in_triple: Option<&'static str> = None;

    for (idx, &(ls, le, _)) in lines.iter().enumerate() {
        let line = &source[ls..le];
        if let Some(delim) = in_triple {
            if line.contains(delim) {
                in_triple = None;
            }
            continue;
        }
        let trimmed = line.trim();
        if let Some(name) = parse_toml_header_name(trimmed) {
            headers.push((idx, name));
            continue;
        }
        // Track multiline string openings (odd count of """ or ''' on a line).
        if line.matches("\"\"\"").count() % 2 == 1 {
            in_triple = Some("\"\"\"");
        } else if line.matches("'''").count() % 2 == 1 {
            in_triple = Some("'''");
        }
    }

    for h_pos in 0..headers.len() {
        let (line_idx, ref name) = headers[h_pos];
        let next_header_line = headers
            .get(h_pos + 1)
            .map(|(idx, _)| *idx)
            .unwrap_or(lines.len());

        // Walk backwards over contiguous leading `#` comments.
        let mut full_line_idx = line_idx;
        while full_line_idx > 0 {
            let (ps, pe, _) = lines[full_line_idx - 1];
            if source[ps..pe].trim_start().starts_with('#') {
                full_line_idx -= 1;
            } else {
                break;
            }
        }

        // End at the last non-blank line before the next section header (excluding comments
        // immediately attached to the next header).
        let mut end_line_idx = next_header_line.saturating_sub(1);
        if next_header_line < lines.len() {
            while end_line_idx > line_idx {
                let (ps, pe, _) = lines[end_line_idx];
                if source[ps..pe].trim_start().starts_with('#') {
                    end_line_idx -= 1;
                } else {
                    break;
                }
            }
        }
        while end_line_idx > line_idx {
            let (ps, pe, _) = lines[end_line_idx];
            if source[ps..pe].trim().is_empty() {
                end_line_idx -= 1;
            } else {
                break;
            }
        }

        let core_start = lines[line_idx].0;
        let full_start = lines[full_line_idx].0;
        let end_byte = lines[end_line_idx].1;
        let span = ByteSpan {
            start: core_start,
            end: end_byte,
        };
        let full_span = ByteSpan {
            start: full_start,
            end: end_byte,
        };
        let signature = source[lines[line_idx].0..lines[line_idx].1]
            .trim()
            .to_string();
        let sym_hash = hash::symbol_hash(&source[full_span.start..full_span.end]);

        out.push(Symbol {
            name: name.clone(),
            qualified_name: name.clone(),
            kind: SymbolKind::Module,
            span,
            full_span,
            body_span: None,
            start_line: full_line_idx + 1,
            end_line: end_line_idx + 1,
            signature,
            symbol_hash: sym_hash,
            occurrence: 0,
        });
    }
}

fn parse_toml_header_name(trimmed: &str) -> Option<String> {
    // Strip trailing inline `# comment` outside quotes/brackets.
    let without_comment = match trimmed.find('#') {
        Some(pos) => trimmed[..pos].trim_end(),
        None => trimmed,
    };
    if let Some(inner) = without_comment
        .strip_prefix("[[")
        .and_then(|s| s.strip_suffix("]]"))
    {
        let name = inner.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    } else if let Some(inner) = without_comment
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        && !inner.starts_with('[')
    {
        let name = inner.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_rust_symbols_docs_and_impls() {
        let src = r#"
/// Greets a user.
#[inline]
pub fn greet(name: &str) -> String {
    format!("hi {name}")
}

#[derive(Debug)]
pub struct Service {
    pub count: usize,
}

impl Service {
    /// Increment counter.
    pub fn bump(&mut self) -> usize {
        self.count += 1;
        self.count
    }
}

impl std::fmt::Display for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.count)
    }
}
"#;
        let outline = index_source(src, Language::Rust, "lib.rs").unwrap();
        assert!(outline.syntax_errors.is_empty());

        let qnames: Vec<&str> = outline
            .symbols
            .iter()
            .map(|s| s.qualified_name.as_str())
            .collect();
        assert_eq!(
            qnames,
            vec![
                "greet",
                "Service",
                "impl Service",
                "Service::bump",
                "impl std::fmt::Display for Service",
                "impl std::fmt::Display for Service::fmt",
            ]
        );

        // greet full_span includes doc comment and #[inline]
        let greet = resolve_symbol(&outline.symbols, "greet").unwrap();
        let full_text = &src[greet.full_span.start..greet.full_span.end];
        assert!(full_text.starts_with("/// Greets a user."));
        assert!(full_text.contains("#[inline]"));
        assert!(greet.body_span.is_some());

        // struct Service and impl Service resolve unambiguously
        let s_struct = resolve_symbol(&outline.symbols, "Service").unwrap();
        let s_impl = resolve_symbol(&outline.symbols, "impl Service").unwrap();
        assert_eq!(s_struct.kind, SymbolKind::Struct);
        assert_eq!(s_impl.kind, SymbolKind::Impl);

        // Unique leaf name resolves cleanly
        let bump = resolve_symbol(&outline.symbols, "bump").unwrap();
        assert_eq!(bump.qualified_name, "Service::bump");
    }

    #[test]
    fn indexes_typescript_exports_classes_and_arrows() {
        let src = r#"
/** Compute total. */
export const sum = (a: number, b: number): number => {
  return a + b;
};

export interface User {
  id: string;
}

export class AuthService {
  /** Refresh token. */
  async refresh(id: string): Promise<string> {
    return id;
  }
}
"#;
        let outline = index_source(src, Language::TypeScript, "auth.ts").unwrap();
        assert!(outline.syntax_errors.is_empty());

        let qnames: Vec<&str> = outline
            .symbols
            .iter()
            .map(|s| s.qualified_name.as_str())
            .collect();
        assert_eq!(
            qnames,
            vec!["sum", "User", "AuthService", "AuthService.refresh"]
        );

        let sum = resolve_symbol(&outline.symbols, "sum").unwrap();
        assert_eq!(sum.kind, SymbolKind::Function);
        assert!(src[sum.span.start..sum.span.end].starts_with("export const sum"));
        assert!(sum.body_span.is_some());
    }

    #[test]
    fn indexes_python_decorated_functions_and_classes() {
        let src = r#"
@cache
def fib(n: int) -> int:
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)

class Store:
    @property
    def size(self) -> int:
        return 0
"#;
        let outline = index_source(src, Language::Python, "store.py").unwrap();
        assert!(outline.syntax_errors.is_empty());

        let qnames: Vec<&str> = outline
            .symbols
            .iter()
            .map(|s| s.qualified_name.as_str())
            .collect();
        assert_eq!(qnames, vec!["fib", "Store", "Store.size"]);

        let fib = resolve_symbol(&outline.symbols, "fib").unwrap();
        assert!(src[fib.full_span.start..fib.full_span.end].starts_with("@cache"));
        assert!(src[fib.span.start..fib.span.end].starts_with("def fib"));
    }

    #[test]
    fn indexes_go_funcs_methods_and_types() {
        let src = r#"package server

// Server handles traffic.
type Server struct {
	Port int
}

// Start launches the server.
func (s *Server) Start() error {
	return nil
}

func Health() string {
	return "ok"
}
"#;
        let outline = index_source(src, Language::Go, "server.go").unwrap();
        assert!(outline.syntax_errors.is_empty());

        let qnames: Vec<&str> = outline
            .symbols
            .iter()
            .map(|s| s.qualified_name.as_str())
            .collect();
        assert_eq!(qnames, vec!["Server", "Server.Start", "Health"]);

        let start = resolve_symbol(&outline.symbols, "Server.Start").unwrap();
        assert_eq!(start.kind, SymbolKind::Method);
        assert!(src[start.full_span.start..start.full_span.end].starts_with("// Start launches"));
    }

    #[test]
    fn detects_syntax_errors() {
        let broken = "fn broken( { let x = ; }";
        let outline = index_source(broken, Language::Rust, "broken.rs").unwrap();
        assert!(!outline.syntax_errors.is_empty());
    }
}

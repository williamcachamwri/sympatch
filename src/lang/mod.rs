mod code;
mod extra;
mod markup;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tree_sitter::{InputEdit, Language as TsLanguage, Node, Parser, Point, Tree};

use crate::error::{Result, SymbolCandidate, SympatchError, SyntaxErrorInfo};
use crate::hash;
use crate::indent::{UTF8_BOM, strip_utf8_bom};

thread_local! {
    static PARSER_CACHE: RefCell<HashMap<Language, Parser>> = RefCell::new(HashMap::new());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    Java,
    CSharp,
    Bash,
    Ruby,
    Php,
    Html,
    Css,
    Json,
    Toml,
    Yaml,
    Markdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyStyle {
    Braced,
    PythonIndent,
    RubyEnd,
    HtmlElement,
    Section,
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
            "java" => Some(Self::Java),
            "cs" => Some(Self::CSharp),
            "sh" | "bash" | "zsh" => Some(Self::Bash),
            "rb" | "rake" | "gemspec" => Some(Self::Ruby),
            "php" | "phtml" => Some(Self::Php),
            "html" | "htm" => Some(Self::Html),
            "css" => Some(Self::Css),
            "json" | "jsonc" => Some(Self::Json),
            "toml" => Some(Self::Toml),
            "yaml" | "yml" => Some(Self::Yaml),
            "md" | "markdown" => Some(Self::Markdown),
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
            Self::Java => Some(tree_sitter_java::LANGUAGE.into()),
            Self::CSharp => Some(tree_sitter_c_sharp::LANGUAGE.into()),
            Self::Bash => Some(tree_sitter_bash::LANGUAGE.into()),
            Self::Ruby => Some(tree_sitter_ruby::LANGUAGE.into()),
            Self::Php => Some(tree_sitter_php::LANGUAGE_PHP.into()),
            Self::Html => Some(tree_sitter_html::LANGUAGE.into()),
            Self::Css => Some(tree_sitter_css::LANGUAGE.into()),
            Self::Json => Some(tree_sitter_json::LANGUAGE.into()),
            Self::Toml | Self::Yaml | Self::Markdown => None,
        }
    }

    pub fn separator(self) -> &'static str {
        match self {
            Self::Rust | Self::C | Self::Cpp | Self::Ruby | Self::Php => "::",
            Self::Css | Self::Markdown => " > ",
            Self::TypeScript
            | Self::Tsx
            | Self::JavaScript
            | Self::Jsx
            | Self::Python
            | Self::Go
            | Self::Java
            | Self::CSharp
            | Self::Bash
            | Self::Html
            | Self::Json
            | Self::Toml
            | Self::Yaml => ".",
        }
    }

    pub fn body_style(self) -> BodyStyle {
        match self {
            Self::Python => BodyStyle::PythonIndent,
            Self::Ruby => BodyStyle::RubyEnd,
            Self::Html => BodyStyle::HtmlElement,
            Self::Toml | Self::Yaml | Self::Markdown => BodyStyle::Section,
            _ => BodyStyle::Braced,
        }
    }

    pub fn uses_braces(self) -> bool {
        self.body_style() == BodyStyle::Braced
    }

    /// Whether token-stream fuzzy healing (ignoring newlines between tokens) is semantically safe.
    /// Disabled for YAML and Markdown where newlines delimit mapping keys or prose paragraphs.
    pub fn supports_token_stream_healing(self) -> bool {
        !matches!(self, Self::Yaml | Self::Markdown)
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
            Self::Java => "java",
            Self::CSharp => "csharp",
            Self::Bash => "bash",
            Self::Ruby => "ruby",
            Self::Php => "php",
            Self::Html => "html",
            Self::Css => "css",
            Self::Json => "json",
            Self::Toml => "toml",
            Self::Yaml => "yaml",
            Self::Markdown => "markdown",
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
    name.ends_with(".jsonc")
        || name.starts_with("tsconfig")
        || name.starts_with("jsconfig")
        || matches!(
            name.as_str(),
            "plugin.json" | "settings.json" | "launch.json" | "tasks.json" | "keybindings.json"
        )
}

/// Returns true for Helm/Jinja YAML templates that use bare `{{ ... }}` control tags outside
/// standard GitHub Actions `${{ ... }}` expressions.
pub fn is_yaml_template(source: &str) -> bool {
    if source.contains("{{-") || source.contains("-}}") {
        return true;
    }
    let bytes = source.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let preceded_by_dollar = i > 0 && bytes[i - 1] == b'$';
            if !preceded_by_dollar && source[i + 2..].contains("}}") {
                return true;
            }
        }
    }
    false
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
    /// Body span (e.g. `{ ... }` block, Python suite, Ruby interior, or HTML inner content).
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
    PARSER_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        let parser = match map.entry(lang) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let mut p = Parser::new();
                p.set_language(&ts_lang)
                    .map_err(|_| SympatchError::ParseFailed {
                        path: path_label.to_string(),
                    })?;
                e.insert(p)
            }
        };
        parser
            .parse(source, None)
            .ok_or_else(|| SympatchError::ParseFailed {
                path: path_label.to_string(),
            })
    })
}

/// Compute Tree-sitter 0-indexed `(row, column)` byte `Point` for `byte_offset` in `source`.
pub fn byte_offset_to_point(source: &str, byte_offset: usize) -> Point {
    let clamped = byte_offset.min(source.len());
    let prefix = &source.as_bytes()[..clamped];
    let mut row = 0usize;
    let mut last_nl = 0usize;
    for (i, &b) in prefix.iter().enumerate() {
        if b == b'\n' {
            row += 1;
            last_nl = i + 1;
        }
    }
    Point {
        row,
        column: clamped - last_nl,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncrementalByteEdit {
    pub start_byte: usize,
    pub old_end_byte: usize,
    pub new_end_byte: usize,
}

/// Perform an incremental Tree-sitter re-parse given a previous `(old_source, old_tree)` and
/// single byte-range edit `[start_byte..old_end_byte]` -> `[start_byte..new_end_byte]`.
pub fn parse_source_incremental(
    old_source: &str,
    old_tree: &Tree,
    new_source: &str,
    byte_edit: IncrementalByteEdit,
    lang: Language,
    path_label: &str,
) -> Result<Tree> {
    let ts_lang = lang
        .ts_language()
        .ok_or_else(|| SympatchError::UnsupportedLanguage {
            path: path_label.to_string(),
        })?;
    let mut edited = old_tree.clone();
    let edit = InputEdit {
        start_byte: byte_edit.start_byte,
        old_end_byte: byte_edit.old_end_byte,
        new_end_byte: byte_edit.new_end_byte,
        start_position: byte_offset_to_point(old_source, byte_edit.start_byte),
        old_end_position: byte_offset_to_point(old_source, byte_edit.old_end_byte),
        new_end_position: byte_offset_to_point(new_source, byte_edit.new_end_byte),
    };
    edited.edit(&edit);

    PARSER_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        let parser = match map.entry(lang) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let mut p = Parser::new();
                p.set_language(&ts_lang)
                    .map_err(|_| SympatchError::ParseFailed {
                        path: path_label.to_string(),
                    })?;
                e.insert(p)
            }
        };
        parser
            .parse(new_source, Some(&edited))
            .ok_or_else(|| SympatchError::ParseFailed {
                path: path_label.to_string(),
            })
    })
}

/// Validate syntax for any supported language (Tree-sitter AST languages, TOML, YAML, Markdown).
/// Strips any leading UTF-8 BOM before parsing so BOM files on Windows never trigger false errors.
pub fn check_syntax_errors(
    source: &str,
    lang: Language,
    path_label: &str,
) -> Result<Vec<SyntaxErrorInfo>> {
    let (_, clean) = strip_utf8_bom(source);
    match lang {
        Language::Toml => Ok(markup::find_toml_syntax_errors(clean)),
        Language::Yaml => Ok(markup::find_yaml_syntax_errors(clean)),
        Language::Markdown => Ok(Vec::new()),
        _ => {
            let tree = parse_source(clean, lang, path_label)?;
            Ok(tree_diagnostics(&tree, clean, lang, path_label))
        }
    }
}

fn tree_diagnostics(tree: &Tree, source: &str, lang: Language, path: &str) -> Vec<SyntaxErrorInfo> {
    if lang == Language::Json {
        if is_jsonc_path(path) {
            return Vec::new();
        }
        if let Err(err) = serde_json::from_str::<serde_json::Value>(source) {
            return vec![SyntaxErrorInfo {
                line: err.line(),
                column: err.column(),
                kind: format!(
                    "JSON_ERROR: {}",
                    err.to_string()
                        .split(" at line ")
                        .next()
                        .unwrap_or("invalid document")
                ),
                snippet: source
                    .lines()
                    .nth(err.line().saturating_sub(1))
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect(),
            }];
        }
        return Vec::new();
    }
    find_syntax_errors(tree, source)
}

/// Collect all `ERROR` and `MISSING` syntax nodes from a Tree-sitter syntax tree.
pub fn find_syntax_errors(tree: &Tree, source: &str) -> Vec<SyntaxErrorInfo> {
    let mut errors = Vec::new();
    let lines = std::cell::OnceCell::new();
    let mut cursor = tree.walk();
    let mut visited_children = false;

    loop {
        let node = cursor.node();
        let empty_suite = node.kind() == "block"
            && node.parent().is_some_and(|n| {
                n.child_by_field_name("body") == Some(node)
                    || n.child_by_field_name("consequence") == Some(node)
            })
            && *node.language() == TsLanguage::from(tree_sitter_python::LANGUAGE)
            && node
                .named_children(&mut node.walk())
                .all(|n| n.kind() == "comment");
        if !visited_children && (node.is_error() || node.is_missing() || empty_suite) {
            let pos = node.start_position();
            let line_num = pos.row + 1;
            let col_num = pos.column + 1;
            let kind = if empty_suite {
                "MISSING Python suite".to_owned()
            } else if node.is_missing() {
                format!("MISSING {}", node.kind())
            } else {
                "ERROR".to_string()
            };
            let text = lines
                .get_or_init(|| source.lines().collect::<Vec<_>>())
                .get(pos.row)
                .copied()
                .unwrap_or("");
            let offset = source
                .get(node.start_byte().saturating_sub(pos.column)..node.start_byte())
                .map_or(0, |s| s.chars().count().saturating_sub(70));
            let snippet = text
                .chars()
                .skip(offset)
                .take(120)
                .collect::<String>()
                .trim()
                .to_owned();
            errors.push(SyntaxErrorInfo {
                line: line_num,
                column: col_num,
                kind,
                snippet,
            });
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
/// Transparently handles UTF-8 BOM while returning byte spans aligned to the original `source`.
pub fn index_source(source: &str, lang: Language, path_label: &str) -> Result<Outline> {
    let (has_bom, clean) = strip_utf8_bom(source);
    let bom_shift = if has_bom { UTF8_BOM.len() } else { 0 };
    let mut symbols = Vec::new();
    let syntax_errors = match lang {
        Language::Toml => {
            markup::collect_toml_sections(clean, &mut symbols);
            markup::find_toml_syntax_errors(clean)
        }
        Language::Yaml => {
            markup::collect_yaml_sections(clean, &mut symbols);
            markup::find_yaml_syntax_errors(clean)
        }
        Language::Markdown => {
            markup::collect_markdown_sections(clean, &mut symbols);
            Vec::new()
        }
        _ => {
            let tree = parse_source(clean, lang, path_label)?;
            let errs = tree_diagnostics(&tree, clean, lang, path_label);
            let mut scope: Vec<String> = Vec::new();
            match lang {
                Language::Rust => {
                    code::collect_rust(tree.root_node(), clean, &mut scope, &mut symbols)
                }
                Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
                    code::collect_ts_js(tree.root_node(), clean, lang, &mut scope, &mut symbols)
                }
                Language::Python => {
                    code::collect_python(tree.root_node(), clean, &mut scope, &mut symbols)
                }
                Language::Go => code::collect_go(tree.root_node(), clean, &scope, &mut symbols),
                Language::C | Language::Cpp => {
                    code::collect_c_cpp(tree.root_node(), clean, lang, &mut scope, &mut symbols)
                }
                Language::Java => {
                    extra::collect_java(tree.root_node(), clean, &mut scope, &mut symbols)
                }
                Language::CSharp => {
                    extra::collect_csharp(tree.root_node(), clean, &mut scope, &mut symbols)
                }
                Language::Bash => extra::collect_bash(tree.root_node(), clean, &mut symbols),
                Language::Ruby => {
                    extra::collect_ruby(tree.root_node(), clean, &mut scope, &mut symbols)
                }
                Language::Php => {
                    extra::collect_php(tree.root_node(), clean, &mut scope, &mut symbols)
                }
                Language::Html => markup::collect_html(tree.root_node(), clean, &mut symbols),
                Language::Css => {
                    markup::collect_css(tree.root_node(), clean, &mut scope, &mut symbols)
                }
                Language::Json => markup::collect_json(tree.root_node(), clean, &mut symbols),
                Language::Toml | Language::Yaml | Language::Markdown => unreachable!(),
            }
            errs
        }
    };

    if bom_shift > 0 {
        for sym in &mut symbols {
            sym.span.start += bom_shift;
            sym.span.end += bom_shift;
            sym.full_span.start += bom_shift;
            sym.full_span.end += bom_shift;
            if let Some(ref mut bs) = sym.body_span {
                bs.start += bom_shift;
                bs.end += bom_shift;
            }
        }
    }

    // Build newline offset table ONCE in O(N) so resolving start_line/end_line for all symbols
    // is O(S log L) instead of O(S * N) quadratic scanning on multi-megabyte files.
    let nl_offsets: Vec<usize> = source
        .as_bytes()
        .iter()
        .enumerate()
        .filter_map(|(idx, &b)| (b == b'\n').then_some(idx))
        .collect();
    let line_at = |byte: usize| -> usize {
        let clamped = byte.min(source.len());
        nl_offsets.partition_point(|&pos| pos < clamped) + 1
    };

    let mut counts: HashMap<String, usize> = HashMap::new();
    for sym in &mut symbols {
        if sym.start_line == 0 {
            sym.start_line = line_at(sym.full_span.start);
            sym.end_line = line_at(sym.full_span.end.saturating_sub(1).max(sym.full_span.start));
        }
        let entry = counts.entry(sym.qualified_name.clone()).or_insert(0);
        sym.occurrence = *entry;
        *entry += 1;
    }

    let total_lines = if source.is_empty() {
        0
    } else if source.ends_with('\n') {
        nl_offsets.len()
    } else {
        nl_offsets.len() + 1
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
pub fn resolve_symbol<'a>(symbols: &'a [Symbol], query: &str) -> Result<&'a Symbol> {
    if query.contains('#') {
        let exact: Vec<_> = symbols
            .iter()
            .filter(|s| s.qualified_name == query)
            .collect();
        if !exact.is_empty() {
            return pick_match(query, exact, None);
        }
    }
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

// ============================================================================
// Shared internal helpers
// ============================================================================

pub(super) fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

pub(super) fn clean_type_name(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn make_qualified(scope: &[String], name: &str, sep: &str) -> String {
    if scope.is_empty() {
        name.to_string()
    } else {
        format!("{}{}{}", scope.join(sep), sep, name)
    }
}

pub(super) fn build_signature(source: &str, node: Node<'_>, body: Option<ByteSpan>) -> String {
    let end = body.map(|b| b.start).unwrap_or_else(|| node.end_byte());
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

pub(super) fn line_col_at(source: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(source.len());
    let prefix = &source[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let last_nl = prefix.rfind('\n').map(|p| p + 1).unwrap_or(0);
    let column = prefix[last_nl..].chars().count() + 1;
    (line, column)
}

pub(super) fn build_symbol(
    source: &str,
    name: String,
    qualified_name: String,
    kind: SymbolKind,
    core_node: Node<'_>,
    full_start_byte: usize,
    body_node: Option<Node<'_>>,
) -> Symbol {
    let body_span = body_node.map(|b| ByteSpan {
        start: b.start_byte(),
        end: b.end_byte(),
    });
    build_symbol_with_body_span(
        source,
        name,
        qualified_name,
        kind,
        core_node,
        full_start_byte,
        body_span,
    )
}

pub(super) fn build_symbol_with_body_span(
    source: &str,
    name: String,
    qualified_name: String,
    kind: SymbolKind,
    core_node: Node<'_>,
    full_start_byte: usize,
    body_span: Option<ByteSpan>,
) -> Symbol {
    let span = ByteSpan {
        start: core_node.start_byte(),
        end: core_node.end_byte(),
    };
    let full_span = ByteSpan {
        start: full_start_byte.min(span.start),
        end: span.end,
    };
    let signature = build_signature(source, core_node, body_span);
    let symbol_hash = hash::symbol_hash(&source[full_span.start..full_span.end]);

    Symbol {
        name,
        qualified_name,
        kind,
        span,
        full_span,
        body_span,
        start_line: 0,
        end_line: 0,
        signature,
        symbol_hash,
        occurrence: 0,
    }
}

/// Walk backwards over immediately contiguous leading comments / attributes.
pub(super) fn leading_start_byte(node: Node<'_>, source: &str, lang: Language) -> usize {
    let mut current = node;
    let mut start = node.start_byte();

    while let Some(prev) = current.prev_sibling() {
        let prev_row = prev.end_position().row;
        let curr_row = current.start_position().row;
        if curr_row > prev_row + 1 {
            break;
        }

        let prefix =
            &source[crate::indent::line_start_offset(source, prev.start_byte())..prev.start_byte()];
        let txt = node_text(prev, source);
        if !prefix.trim().is_empty()
            || txt.starts_with("#!")
            || (lang == Language::Python
                && prev_row < 2
                && (txt.contains("coding:") || txt.contains("coding=")))
        {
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
            Language::Java => matches!(prev.kind(), "line_comment" | "block_comment"),
            Language::CSharp => matches!(prev.kind(), "comment" | "attribute_list"),
            Language::Php => matches!(prev.kind(), "comment" | "attribute_list"),
            Language::Go
            | Language::C
            | Language::Cpp
            | Language::Bash
            | Language::Ruby
            | Language::Html
            | Language::Css
            | Language::Json => prev.kind() == "comment",
            Language::Toml | Language::Yaml | Language::Markdown => false,
        };

        if !is_attached {
            break;
        }

        start = prev.start_byte();
        current = prev;
    }

    start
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

        let greet = resolve_symbol(&outline.symbols, "greet").unwrap();
        let full_text = &src[greet.full_span.start..greet.full_span.end];
        assert!(full_text.starts_with("/// Greets a user."));
        assert!(full_text.contains("#[inline]"));
        assert!(greet.body_span.is_some());

        let s_struct = resolve_symbol(&outline.symbols, "Service").unwrap();
        let s_impl = resolve_symbol(&outline.symbols, "impl Service").unwrap();
        assert_eq!(s_struct.kind, SymbolKind::Struct);
        assert_eq!(s_impl.kind, SymbolKind::Impl);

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

use tree_sitter::Node;

use super::{
    ByteSpan, Language, Symbol, SymbolKind, build_symbol, build_symbol_with_body_span,
    clean_type_name, leading_start_byte, make_qualified, node_text,
};

// ============================================================================
// Java
// ============================================================================

pub(super) fn collect_java(
    node: Node<'_>,
    source: &str,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::Java);
                    let body = child.child_by_field_name("body");
                    let kind = match child.kind() {
                        "interface_declaration" | "annotation_type_declaration" => {
                            SymbolKind::Interface
                        }
                        "enum_declaration" => SymbolKind::Enum,
                        "record_declaration" => SymbolKind::Struct,
                        _ => SymbolKind::Class,
                    };
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        qname,
                        kind,
                        child,
                        full_start,
                        body,
                    ));
                    if let Some(b) = body {
                        scope.push(name);
                        collect_java(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            "method_declaration" | "constructor_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::Java);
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
            _ => {}
        }
    }
}

// ============================================================================
// C#
// ============================================================================

pub(super) fn collect_csharp(
    node: Node<'_>,
    source: &str,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "namespace_declaration" | "file_scoped_namespace_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = clean_type_name(node_text(name_node, source));
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::CSharp);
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
                    scope.push(name);
                    if let Some(b) = body {
                        collect_csharp(b, source, scope, out);
                    } else {
                        // File-scoped namespace in tree-sitter-c-sharp may nest declarations directly under the node.
                        collect_csharp(child, source, scope, out);
                    }
                    scope.pop();
                }
            }
            "class_declaration"
            | "struct_declaration"
            | "record_declaration"
            | "interface_declaration"
            | "enum_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::CSharp);
                    let body = child.child_by_field_name("body");
                    let kind = match child.kind() {
                        "struct_declaration" | "record_declaration" => SymbolKind::Struct,
                        "interface_declaration" => SymbolKind::Interface,
                        "enum_declaration" => SymbolKind::Enum,
                        _ => SymbolKind::Class,
                    };
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        qname,
                        kind,
                        child,
                        full_start,
                        body,
                    ));
                    if let Some(b) = body {
                        scope.push(name);
                        collect_csharp(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            "method_declaration" | "constructor_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::CSharp);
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
            "property_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, ".");
                    let full_start = leading_start_byte(child, source, Language::CSharp);
                    let body = child.child_by_field_name("accessors");
                    out.push(build_symbol(
                        source,
                        name,
                        qname,
                        SymbolKind::Var,
                        child,
                        full_start,
                        body,
                    ));
                }
            }
            _ => {}
        }
    }
}

// ============================================================================
// Bash / Shell
// ============================================================================

pub(super) fn collect_bash(node: Node<'_>, source: &str, out: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "function_definition"
            && let Some(name_node) = child.child_by_field_name("name")
        {
            let name = node_text(name_node, source).to_string();
            let full_start = leading_start_byte(child, source, Language::Bash);
            let body = child
                .child_by_field_name("body")
                .filter(|b| b.kind() == "compound_statement");
            out.push(build_symbol(
                source,
                name.clone(),
                name,
                SymbolKind::Function,
                child,
                full_start,
                body,
            ));
        }
    }
}

// ============================================================================
// Ruby
// ============================================================================

pub(super) fn collect_ruby(
    node: Node<'_>,
    source: &str,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "module" | "class" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = clean_type_name(node_text(name_node, source));
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Ruby);
                    let body_span = ruby_interior_span(child, source);
                    let kind = if child.kind() == "module" {
                        SymbolKind::Module
                    } else {
                        SymbolKind::Class
                    };
                    out.push(build_symbol_with_body_span(
                        source,
                        name.clone(),
                        qname,
                        kind,
                        child,
                        full_start,
                        body_span,
                    ));
                    if let Some(b) = child.child_by_field_name("body") {
                        scope.push(name);
                        collect_ruby(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            "method" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let kind = if scope.is_empty() {
                        SymbolKind::Function
                    } else {
                        SymbolKind::Method
                    };
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Ruby);
                    let body_span = ruby_interior_span(child, source);
                    out.push(build_symbol_with_body_span(
                        source, name, qname, kind, child, full_start, body_span,
                    ));
                }
            }
            "singleton_method" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let obj = child
                        .child_by_field_name("object")
                        .map(|o| node_text(o, source))
                        .unwrap_or("self");
                    let leaf = format!("{obj}.{}", node_text(name_node, source));
                    let qname = make_qualified(scope, &leaf, "::");
                    let full_start = leading_start_byte(child, source, Language::Ruby);
                    let body_span = ruby_interior_span(child, source);
                    out.push(build_symbol_with_body_span(
                        source,
                        leaf,
                        qname,
                        SymbolKind::Method,
                        child,
                        full_start,
                        body_span,
                    ));
                }
            }
            _ => {}
        }
    }
}

/// Compute the interior byte span of a Ruby `def`/`class`/`module ... end` block:
/// from immediately after the header line's newline to the start of the closing `end` line.
fn ruby_interior_span(node: Node<'_>, source: &str) -> Option<ByteSpan> {
    let text = &source[node.start_byte()..node.end_byte()];
    let first_nl = text.find('\n')?;
    let body_start = node.start_byte() + first_nl + 1;

    // Locate the closing `end` token at the end of the node.
    let mut cur = node.walk();
    let end_tok = node
        .children(&mut cur)
        .filter(|c| c.kind() == "end")
        .last()?;
    let end_start = end_tok.start_byte();
    if body_start > end_start {
        return None;
    }
    // Walk back over leading spaces/tabs on the `end` line so `body_end` stops right before `end`'s line.
    let end_line_start = crate::indent::line_start_offset(source, end_start);
    let body_end = if source[end_line_start..end_start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t')
    {
        end_line_start.max(body_start)
    } else {
        end_start
    };
    Some(ByteSpan {
        start: body_start,
        end: body_end,
    })
}

// ============================================================================
// PHP
// ============================================================================

pub(super) fn collect_php(
    node: Node<'_>,
    source: &str,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "namespace_definition" => {
                if let Some(body) = child.child_by_field_name("body") {
                    let name = child
                        .child_by_field_name("name")
                        .map(|n| clean_type_name(node_text(n, source)))
                        .unwrap_or_else(|| "global".to_string());
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Php);
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        qname,
                        SymbolKind::Module,
                        child,
                        full_start,
                        Some(body),
                    ));
                    scope.push(name);
                    collect_php(body, source, scope, out);
                    scope.pop();
                }
            }
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Php);
                    let body = child.child_by_field_name("body");
                    let kind = match child.kind() {
                        "interface_declaration" => SymbolKind::Interface,
                        "trait_declaration" => SymbolKind::Trait,
                        "enum_declaration" => SymbolKind::Enum,
                        _ => SymbolKind::Class,
                    };
                    out.push(build_symbol(
                        source,
                        name.clone(),
                        qname,
                        kind,
                        child,
                        full_start,
                        body,
                    ));
                    if let Some(b) = body {
                        scope.push(name);
                        collect_php(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            "function_definition" | "method_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = node_text(name_node, source).to_string();
                    let kind = if child.kind() == "method_declaration" || !scope.is_empty() {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    let qname = make_qualified(scope, &name, "::");
                    let full_start = leading_start_byte(child, source, Language::Php);
                    let body = child.child_by_field_name("body");
                    out.push(build_symbol(
                        source, name, qname, kind, child, full_start, body,
                    ));
                }
            }
            _ => {}
        }
    }
}

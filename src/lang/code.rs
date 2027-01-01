use tree_sitter::Node;

use super::{
    Language, Symbol, SymbolKind, build_symbol, clean_type_name, leading_start_byte,
    make_qualified, node_text,
};

// ============================================================================
// Rust
// ============================================================================

pub(super) fn collect_rust(
    node: Node<'_>,
    source: &str,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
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

// ============================================================================
// TypeScript / TSX / JavaScript / JSX
// ============================================================================

pub(super) fn collect_ts_js(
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

pub(super) fn collect_python(
    node: Node<'_>,
    source: &str,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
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

pub(super) fn collect_go(node: Node<'_>, source: &str, scope: &[String], out: &mut Vec<Symbol>) {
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
                        let mut symbol =
                            build_symbol(source, name, qname, kind, core, full_start, body);
                        if kind == SymbolKind::Interface
                            && let Some(b) = body
                            && let Some(brace) = b.children(&mut b.walk()).find(|c| c.kind() == "{")
                        {
                            symbol.body_span = Some(super::ByteSpan {
                                start: brace.start_byte(),
                                end: b.end_byte(),
                            });
                            symbol.signature =
                                super::build_signature(source, core, symbol.body_span);
                        }
                        out.push(symbol);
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
                    && specs[0]
                        .children_by_field_name("name", &mut specs[0].walk())
                        .count()
                        == 1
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

pub(super) fn collect_c_cpp(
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

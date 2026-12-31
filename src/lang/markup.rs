use tree_sitter::Node;

use crate::error::SyntaxErrorInfo;
use crate::hash;

use super::{
    ByteSpan, Language, Symbol, SymbolKind, build_symbol, build_symbol_with_body_span,
    clean_type_name, leading_start_byte, line_col_at, make_qualified, node_text,
};

// ============================================================================
// HTML
// ============================================================================

pub(super) fn collect_html(node: Node<'_>, source: &str, out: &mut Vec<Symbol>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "script_element" | "style_element" => {
                let tag = if child.kind() == "script_element" {
                    "script"
                } else {
                    "style"
                };
                let (id_opt, start_end, end_start) = html_tag_bounds(child, source);
                let name = match id_opt {
                    Some(id) => format!("{tag}#{id}"),
                    None => tag.to_string(),
                };
                let body_span = match (start_end, end_start) {
                    (Some(s), Some(e)) if s <= e => Some(ByteSpan { start: s, end: e }),
                    _ => None,
                };
                let full_start = leading_start_byte(child, source, Language::Html);
                out.push(build_symbol_with_body_span(
                    source,
                    name.clone(),
                    name,
                    SymbolKind::Module,
                    child,
                    full_start,
                    body_span,
                ));
            }
            "element" => {
                let (tag_name, id_opt, start_end, end_start) = html_element_info(child, source);
                let is_landmark = matches!(
                    tag_name.as_deref(),
                    Some("head" | "body" | "header" | "nav" | "main" | "footer" | "template")
                );
                if let Some(tag) = tag_name
                    && (id_opt.is_some() || is_landmark)
                {
                    let name = match id_opt {
                        Some(id) => format!("{tag}#{id}"),
                        None => tag,
                    };
                    let body_span = match (start_end, end_start) {
                        (Some(s), Some(e)) if s <= e => Some(ByteSpan { start: s, end: e }),
                        _ => None,
                    };
                    let full_start = leading_start_byte(child, source, Language::Html);
                    out.push(build_symbol_with_body_span(
                        source,
                        name.clone(),
                        name,
                        SymbolKind::Module,
                        child,
                        full_start,
                        body_span,
                    ));
                }
                collect_html(child, source, out);
            }
            _ => {}
        }
    }
}

fn html_tag_bounds(node: Node<'_>, source: &str) -> (Option<String>, Option<usize>, Option<usize>) {
    let mut id_opt = None;
    let mut start_end = None;
    let mut end_start = None;
    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        if ch.kind() == "start_tag" {
            start_end = Some(ch.end_byte());
            id_opt = html_start_tag_id(ch, source);
        } else if ch.kind() == "end_tag" {
            end_start = Some(ch.start_byte());
        }
    }
    (id_opt, start_end, end_start)
}

fn html_element_info(
    node: Node<'_>,
    source: &str,
) -> (Option<String>, Option<String>, Option<usize>, Option<usize>) {
    let mut tag_name = None;
    let mut id_opt = None;
    let mut start_end = None;
    let mut end_start = None;
    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        match ch.kind() {
            "start_tag" | "self_closing_tag" => {
                if ch.kind() == "start_tag" {
                    start_end = Some(ch.end_byte());
                }
                let mut tc = ch.walk();
                for sub in ch.children(&mut tc) {
                    if sub.kind() == "tag_name" {
                        tag_name = Some(node_text(sub, source).to_ascii_lowercase());
                    }
                }
                id_opt = html_start_tag_id(ch, source);
            }
            "end_tag" => {
                end_start = Some(ch.start_byte());
            }
            _ => {}
        }
    }
    (tag_name, id_opt, start_end, end_start)
}

fn html_start_tag_id(tag_node: Node<'_>, source: &str) -> Option<String> {
    let mut cur = tag_node.walk();
    for ch in tag_node.children(&mut cur) {
        if ch.kind() == "attribute" {
            let mut attr_name = None;
            let mut attr_val = None;
            let mut ac = ch.walk();
            for part in ch.children(&mut ac) {
                match part.kind() {
                    "attribute_name" => attr_name = Some(node_text(part, source)),
                    "quoted_attribute_value" => {
                        let raw = node_text(part, source);
                        let unquoted = raw
                            .strip_prefix('"')
                            .and_then(|s| s.strip_suffix('"'))
                            .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                            .unwrap_or(raw);
                        attr_val = Some(unquoted.to_string());
                    }
                    "attribute_value" => {
                        attr_val = Some(node_text(part, source).to_string());
                    }
                    _ => {}
                }
            }
            if attr_name.is_some_and(|n| n.eq_ignore_ascii_case("id")) {
                return attr_val.filter(|v| !v.is_empty());
            }
        }
    }
    None
}

// ============================================================================
// CSS
// ============================================================================

pub(super) fn collect_css(
    node: Node<'_>,
    source: &str,
    scope: &mut Vec<String>,
    out: &mut Vec<Symbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "rule_set" => {
                let mut selector_node = None;
                let mut block_node = None;
                let mut rc = child.walk();
                for sub in child.children(&mut rc) {
                    match sub.kind() {
                        "selectors" => selector_node = Some(sub),
                        "block" => block_node = Some(sub),
                        _ => {}
                    }
                }
                if let Some(sel) = selector_node {
                    let name = clean_type_name(node_text(sel, source));
                    let qname = make_qualified(scope, &name, " > ");
                    let full_start = leading_start_byte(child, source, Language::Css);
                    out.push(build_symbol(
                        source,
                        name,
                        qname,
                        SymbolKind::Struct,
                        child,
                        full_start,
                        block_node,
                    ));
                }
            }
            "media_statement" | "supports_statement" | "at_rule" => {
                let mut block_node = None;
                let mut rc = child.walk();
                for sub in child.children(&mut rc) {
                    if sub.kind() == "block" {
                        block_node = Some(sub);
                        break;
                    }
                }
                if let Some(b) = block_node {
                    let header = clean_type_name(&source[child.start_byte()..b.start_byte()]);
                    if !header.is_empty() {
                        let qname = make_qualified(scope, &header, " > ");
                        let full_start = leading_start_byte(child, source, Language::Css);
                        out.push(build_symbol(
                            source,
                            header.clone(),
                            qname,
                            SymbolKind::Module,
                            child,
                            full_start,
                            Some(b),
                        ));
                        scope.push(header);
                        collect_css(b, source, scope, out);
                        scope.pop();
                    }
                }
            }
            "keyframes_statement" => {
                let mut kf_name = None;
                let mut block_node = None;
                let mut rc = child.walk();
                for sub in child.children(&mut rc) {
                    match sub.kind() {
                        "keyframes_name" => kf_name = Some(clean_type_name(node_text(sub, source))),
                        "keyframe_block_list" => block_node = Some(sub),
                        _ => {}
                    }
                }
                if let Some(name) = kf_name {
                    let label = format!("@keyframes {name}");
                    let qname = make_qualified(scope, &label, " > ");
                    let full_start = leading_start_byte(child, source, Language::Css);
                    out.push(build_symbol(
                        source,
                        label,
                        qname,
                        SymbolKind::Module,
                        child,
                        full_start,
                        block_node,
                    ));
                }
            }
            _ => {}
        }
    }
}

// ============================================================================
// JSON
// ============================================================================

pub(super) fn collect_json(root: Node<'_>, source: &str, out: &mut Vec<Symbol>) {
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

pub(super) fn find_toml_syntax_errors(source: &str) -> Vec<SyntaxErrorInfo> {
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

pub(super) fn collect_toml_sections(source: &str, out: &mut Vec<Symbol>) {
    let lines = split_line_spans(source);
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

        let mut full_line_idx = line_idx;
        while full_line_idx > 0 {
            let (ps, pe, _) = lines[full_line_idx - 1];
            if source[ps..pe].trim_start().starts_with('#') {
                full_line_idx -= 1;
            } else {
                break;
            }
        }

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

// ============================================================================
// YAML
// ============================================================================

pub(super) fn find_yaml_syntax_errors(source: &str) -> Vec<SyntaxErrorInfo> {
    match yaml_rust2::YamlLoader::load_from_str(source) {
        Ok(_) => Vec::new(),
        Err(err) => {
            let marker = err.marker();
            let line = marker.line().max(1);
            let column = marker.col() + 1;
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
                kind: format!("YAML_ERROR: {}", err.info()),
                snippet,
            }]
        }
    }
}

pub(super) fn collect_yaml_sections(source: &str, out: &mut Vec<Symbol>) {
    let lines = split_line_spans(source);
    let mut keys: Vec<(usize, String)> = Vec::new();
    let mut doc_boundaries: Vec<usize> = Vec::new();
    let mut in_block_scalar = false;
    let mut in_double_quote = false;

    for (idx, &(ls, le, _)) in lines.iter().enumerate() {
        let line = &source[ls..le];
        let trimmed = line.trim();

        if in_double_quote {
            if count_unescaped_double_quotes(line) % 2 == 1 {
                in_double_quote = false;
            }
            continue;
        }

        if in_block_scalar {
            // A block scalar started at indent 0 ends on the first non-empty line at indent 0.
            if !trimmed.is_empty() && !line.starts_with([' ', '\t']) {
                in_block_scalar = false;
            } else {
                continue;
            }
        }

        if trimmed == "---" || trimmed == "..." {
            doc_boundaries.push(idx);
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with([' ', '\t', '-']) {
            continue;
        }

        if let Some((key_name, starts_block_scalar, value_rest)) = parse_yaml_top_level_key(line) {
            keys.push((idx, key_name));
            if starts_block_scalar {
                in_block_scalar = true;
            } else if count_unescaped_double_quotes(value_rest) % 2 == 1 {
                in_double_quote = true;
            }
        }
    }

    for k_pos in 0..keys.len() {
        let (line_idx, ref name) = keys[k_pos];
        let next_key_line = keys
            .get(k_pos + 1)
            .map(|(idx, _)| *idx)
            .unwrap_or(lines.len());
        let next_doc_line = doc_boundaries
            .iter()
            .copied()
            .find(|&b| b > line_idx)
            .unwrap_or(lines.len());
        let boundary = next_key_line.min(next_doc_line);

        let mut full_line_idx = line_idx;
        while full_line_idx > 0 {
            let (ps, pe, _) = lines[full_line_idx - 1];
            if source[ps..pe].trim_start().starts_with('#') {
                full_line_idx -= 1;
            } else {
                break;
            }
        }

        let mut end_line_idx = boundary.saturating_sub(1);
        if boundary < lines.len() {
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

fn count_unescaped_double_quotes(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            count += 1;
        }
        i += 1;
    }
    count
}

fn parse_yaml_top_level_key(line: &str) -> Option<(String, bool, &str)> {
    let bytes = line.as_bytes();
    let (key, colon_pos) = if bytes.first() == Some(&b'"') || bytes.first() == Some(&b'\'') {
        let quote = bytes[0];
        let mut i = 1usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' && quote == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                break;
            }
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let after = &line[i + 1..];
        let trimmed_after = after.trim_start();
        if !trimmed_after.starts_with(':') {
            return None;
        }
        let colon_offset = line.len() - trimmed_after.len();
        (line[1..i].to_string(), colon_offset)
    } else {
        // Find first `:` that is followed by whitespace, `#`, or EOL (avoid matching `http://`!).
        let mut found = None;
        for (idx, ch) in line.char_indices() {
            if ch == ':' {
                let next = line[idx + 1..].chars().next();
                if matches!(next, None | Some(' ' | '\t' | '#')) {
                    found = Some(idx);
                    break;
                }
            }
        }
        let pos = found?;
        let key = line[..pos].trim();
        if key.is_empty() {
            return None;
        }
        (key.to_string(), pos)
    };

    let after_colon = line[colon_pos + 1..].trim();
    let value_no_comment = match after_colon.find(" #") {
        Some(p) => after_colon[..p].trim(),
        None => after_colon,
    };
    let starts_block = matches!(value_no_comment, "|" | "|-" | "|+" | ">" | ">-" | ">+")
        || value_no_comment.starts_with("|2")
        || value_no_comment.starts_with(">2");

    Some((key, starts_block, after_colon))
}

// ============================================================================
// Markdown
// ============================================================================

pub(super) fn collect_markdown_sections(source: &str, out: &mut Vec<Symbol>) {
    let lines = split_line_spans(source);
    let mut headings: Vec<(usize, usize, String)> = Vec::new(); // (line_idx, level, title)
    let mut fence: Option<(u8, usize)> = None; // (fence_char b'`' or b'~', opening_len)

    for (idx, &(ls, le, _)) in lines.iter().enumerate() {
        let line = &source[ls..le];
        let trimmed = line.trim_start();

        if let Some((fch, flen)) = fence {
            let run = trimmed.bytes().take_while(|&b| b == fch).count();
            if run >= flen && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }

        if let Some(first) = trimmed.bytes().next()
            && (first == b'`' || first == b'~')
        {
            let run = trimmed.bytes().take_while(|&b| b == first).count();
            if run >= 3 {
                // Backtick info strings cannot contain backticks per CommonMark.
                if first == b'~' || !trimmed[run..].contains('`') {
                    fence = Some((first, run));
                    continue;
                }
            }
        }

        if let Some((level, title)) = parse_atx_heading(trimmed) {
            headings.push((idx, level, title));
        }
    }

    // Build hierarchical qualified names (`Parent > Child`) and hierarchical end bounds.
    let mut stack: Vec<(usize, String)> = Vec::new();
    for h_pos in 0..headings.len() {
        let (line_idx, level, ref title) = headings[h_pos];
        while stack.last().is_some_and(|(lvl, _)| *lvl >= level) {
            stack.pop();
        }
        let qualified_name = if stack.is_empty() {
            title.clone()
        } else {
            let parents: Vec<&str> = stack.iter().map(|(_, t)| t.as_str()).collect();
            format!("{} > {title}", parents.join(" > "))
        };
        stack.push((level, title.clone()));

        // Section ends right before the next heading with level <= current level (or EOF).
        let next_peer_line = headings[h_pos + 1..]
            .iter()
            .find(|(_, nxt_lvl, _)| *nxt_lvl <= level)
            .map(|(idx, _, _)| *idx)
            .unwrap_or(lines.len());

        let mut end_line_idx = next_peer_line.saturating_sub(1);
        while end_line_idx > line_idx {
            let (ps, pe, _) = lines[end_line_idx];
            if source[ps..pe].trim().is_empty() {
                end_line_idx -= 1;
            } else {
                break;
            }
        }

        let start_byte = lines[line_idx].0;
        let end_byte = lines[end_line_idx].1;
        let span = ByteSpan {
            start: start_byte,
            end: end_byte,
        };
        let signature = source[lines[line_idx].0..lines[line_idx].1]
            .trim()
            .to_string();
        let sym_hash = hash::symbol_hash(&source[span.start..span.end]);

        out.push(Symbol {
            name: title.clone(),
            qualified_name,
            kind: SymbolKind::Module,
            span,
            full_span: span,
            body_span: None,
            start_line: line_idx + 1,
            end_line: end_line_idx + 1,
            signature,
            symbol_hash: sym_hash,
            occurrence: 0,
        });
    }
}

fn parse_atx_heading(trimmed: &str) -> Option<(usize, String)> {
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim();
    if title.is_empty() {
        return None;
    }
    Some((level, title.to_string()))
}

fn split_line_spans(source: &str) -> Vec<(usize, usize, usize)> {
    let mut lines = Vec::new();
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
    lines
}

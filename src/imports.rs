//! Only top-level declarations are eligible for edits. Go groups expose their specs.
use crate::error::{Result, SympatchError};
use crate::indent::{Eol, detect_eol, normalize_eol, strip_utf8_bom};
use crate::lang::{Language, parse_source};
use tree_sitter::Node;

fn invalid() -> SympatchError {
    SympatchError::InvalidOperation {
        message: "Expected one supported top-level import with unambiguous boundaries".into(),
    }
}

pub(crate) fn declarations<'a>(root: Node<'a>, src: &str, lang: Language) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    for n in root.named_children(&mut root.walk()) {
        let text = &src[n.byte_range()];
        let yes = match lang {
            Language::Rust => n.kind() == "use_declaration",
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
                n.kind() == "import_statement"
            }
            Language::Python => matches!(
                n.kind(),
                "import_statement" | "import_from_statement" | "future_import_statement"
            ),
            Language::C | Language::Cpp => n.kind() == "preproc_include",
            Language::CSharp => n.kind() == "using_directive",
            Language::Java => n.kind() == "import_declaration",
            Language::Php => n.kind() == "namespace_use_declaration",
            Language::Ruby => {
                n.kind() == "call"
                    && (text.starts_with("require ") || text.starts_with("require_relative "))
            }
            Language::Bash => {
                n.kind() == "command" && (text.starts_with("source ") || text.starts_with(". "))
            }
            Language::Go if n.kind() == "import_declaration" => {
                if let Some(list) = n.named_child(0).filter(|c| c.kind() == "import_spec_list") {
                    out.extend(
                        list.named_children(&mut list.walk())
                            .filter(|s| s.kind() == "import_spec"),
                    );
                    false
                } else {
                    true
                }
            }
            _ => false,
        };
        if yes && !n.has_error() {
            out.push(n);
        }
    }
    out
}

fn tokens(node: Node, src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.child_count() == 0 || n.kind().contains("string") {
            out.push(src[n.byte_range()].to_owned());
        } else {
            for i in (0..n.child_count()).rev() {
                if let Some(c) = n.child(i) {
                    stack.push(c);
                }
            }
        }
    }
    out
}

fn line_range(src: &str, node: Node) -> (usize, usize, usize) {
    let start = src[..node.start_byte()].rfind('\n').map_or(0, |i| i + 1);
    let end = node.start_byte() + src[node.byte_range()].trim_end().len();
    let next = src[end..].find('\n').map_or(src.len(), |i| end + i + 1);
    (start, end, next)
}

fn attached(n: Node, src: &str) -> bool {
    n.prev_named_sibling().is_some_and(|p| {
        p.kind() == "attribute_item"
            || (p.kind().contains("comment")
                && src[p.end_byte()..n.start_byte()].matches('\n').count() <= 1)
    })
}

pub(crate) fn edit(
    source: &str,
    lang: Language,
    raw: &str,
    eol: Eol,
    remove: bool,
) -> Result<String> {
    if lang.ts_language().is_none() {
        return Err(invalid());
    }
    let (_, src) = strip_utf8_bom(source);
    let shift = source.len() - src.len();
    let raw = raw.trim();
    let statement = if lang == Language::Go {
        format!(
            "import {}",
            raw.strip_prefix("import ").unwrap_or(raw).trim()
        )
    } else {
        normalize_eol(raw, eol)
    };
    let prefix = match lang {
        Language::Php => "<?php\n",
        Language::Go => "package p\n",
        _ => "",
    };
    let probe = format!("{prefix}{statement}\n");
    let parsed = parse_source(&probe, lang, "<import>")?;
    let wanted = declarations(parsed.root_node(), &probe, lang);
    if parsed.root_node().has_error()
        || wanted.len() != 1
        || probe[wanted[0].byte_range()].trim() != statement
    {
        return Err(invalid());
    }
    let key = tokens(wanted[0], &probe);
    let tree = parse_source(src, lang, "<imports>")?;
    let root = tree.root_node();
    let decls = declarations(root, src, lang);
    let mut result = source.to_string();
    let nl = eol.as_str();
    for &node in &decls {
        let reference = if node.kind() == "import_spec" {
            &key[1..]
        } else {
            &key[..]
        };
        if tokens(node, src) == reference {
            if remove {
                let (start, end, next) = line_range(src, node);
                if attached(node, src)
                    || !src[start..node.start_byte()].trim().is_empty()
                    || !src[end..next].trim().is_empty()
                {
                    return Err(invalid());
                }
                result.replace_range(shift + start..shift + next, "");
            }
            return Ok(result);
        }
    }
    if remove {
        return Ok(result);
    }
    if let Some(&spec) = decls.iter().find(|n| n.kind() == "import_spec") {
        let list = spec.parent().ok_or_else(invalid)?;
        let close = list.end_byte() - 1;
        let pos = src[..close].rfind('\n').map_or(0, |i| i + 1);
        if src[pos..close].trim().is_empty() {
            result.insert_str(shift + pos, &format!("\t{}{nl}", &statement[7..]));
            return Ok(result);
        }
    }
    let future = lang == Language::Python && statement.starts_with("from __future__");
    let last = decls
        .iter()
        .rev()
        .find(|n| !future || n.kind() == "future_import_statement");
    let mut pos = 0;
    if let Some(&n) = last {
        let n = if n.kind() == "import_spec" {
            n.parent().ok_or_else(invalid)?
        } else {
            n
        };
        let (_, end, next) = line_range(src, n);
        let tail = src[end..next].trim();
        if !tail.is_empty() && !tail.starts_with("//") && !tail.starts_with('#') {
            return Err(invalid());
        }
        pos = next;
    } else {
        for node in root.named_children(&mut root.walk()) {
            let text = src[node.byte_range()].trim();
            let header = match node.kind() {
                "package_clause"
                | "package_declaration"
                | "inner_attribute_item"
                | "extern_crate_declaration"
                | "php_tag"
                | "declare_statement"
                | "file_scoped_namespace_declaration"
                | "hash_bang_line"
                | "shebang" => true,
                "namespace_definition" => text.ends_with(';'),
                "preproc_call" => text == "#pragma once",
                "comment" | "line_comment" => {
                    text.starts_with("#!")
                        || text.starts_with("//!")
                        || lang == Language::Python
                        || lang == Language::Ruby
                }
                "expression_statement" => node
                    .named_child(0)
                    .is_some_and(|n| matches!(n.kind(), "string" | "concatenated_string")),
                "command" => lang == Language::Bash && text.starts_with("set -"),
                _ => false,
            };
            if !header {
                break;
            }
            pos = node.end_byte();
        }
        pos += src[pos..]
            .trim_start_matches(['\r', '\n'])
            .len()
            .abs_diff(src[pos..].len());
        if lang == Language::Php && !src[..pos].contains("<?php") {
            return Err(invalid());
        }
    }
    let mut insert = String::new();
    if pos != 0 && !src[..pos].ends_with('\n') {
        insert.push_str(nl);
    }
    insert.push_str(&statement);
    insert.push_str(nl);
    if last.is_none() && pos < src.len() {
        insert.push_str(nl);
    }
    result.insert_str(shift + pos, &insert);
    Ok(result)
}

pub(crate) fn organize(source: &str, lang: Language) -> Result<String> {
    // Preserve evaluation order for executable imports and preprocessor includes.
    if !matches!(
        lang,
        Language::Rust | Language::Go | Language::Java | Language::CSharp
    ) {
        return Ok(source.into());
    }
    let (_, src) = strip_utf8_bom(source);
    let shift = source.len() - src.len();
    let tree = parse_source(src, lang, "<imports>")?;
    let nodes = declarations(tree.root_node(), src, lang);
    let mut result = source.to_owned();
    let mut groups: Vec<Vec<(usize, usize, usize)>> = Vec::new();
    for n in nodes {
        let (start, end, next) = line_range(src, n);
        if (lang == Language::Go && n.kind() != "import_spec")
            || attached(n, src)
            || !src[start..n.start_byte()].trim().is_empty()
            || !src[end..next].trim().is_empty()
            || src[start..end].contains('\n')
            || src[start..end].contains("/*")
        {
            continue;
        }
        if let Some(group) = groups.last_mut()
            && group.last().is_some_and(|p| p.2 == start)
        {
            group.push((start, end, next));
        } else {
            groups.push(vec![(start, end, next)]);
        }
    }
    for group in groups.into_iter().rev().filter(|g| g.len() > 1) {
        let mut lines: Vec<_> = group.iter().map(|&(a, b, _)| &src[a..b]).collect();
        lines.sort_unstable();
        lines.dedup();
        result.replace_range(
            shift + group[0].0..shift + group.last().unwrap().1,
            &lines.join(detect_eol(source).as_str()),
        );
    }
    Ok(result)
}

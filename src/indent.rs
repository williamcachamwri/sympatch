use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Eol {
    Lf,
    Crlf,
}

impl Eol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// Detect dominant line ending in `source`. Defaults to LF when no newlines are present.
pub fn detect_eol(source: &str) -> Eol {
    let mut crlf = 0usize;
    let mut lf = 0usize;
    let bytes = source.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i > 0 && bytes[i - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    if crlf > lf { Eol::Crlf } else { Eol::Lf }
}

/// Normalize all line endings (`\r\n`, `\r`, `\n`) in `text` to `target`.
pub fn normalize_eol(text: &str, target: Eol) -> String {
    let lf_only = text.replace("\r\n", "\n").replace('\r', "\n");
    match target {
        Eol::Lf => lf_only,
        Eol::Crlf => lf_only.replace('\n', "\r\n"),
    }
}

/// UTF-8 Byte Order Mark (`\u{FEFF}`).
pub const UTF8_BOM: &str = "\u{FEFF}";

/// Strip a leading UTF-8 BOM if present, returning `(had_bom, rest)`.
pub fn strip_utf8_bom(source: &str) -> (bool, &str) {
    match source.strip_prefix(UTF8_BOM) {
        Some(rest) => (true, rest),
        None => (false, source),
    }
}

/// Byte offset of the start of the line containing `byte_offset`, skipping past a
/// leading UTF-8 BOM on line 0 so BOM bytes are preserved intact.
pub fn line_start_offset(source: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(source.len());
    match source[..clamped].rfind('\n') {
        Some(pos) => pos + 1,
        None => {
            if source.starts_with(UTF8_BOM) && clamped >= UTF8_BOM.len() {
                UTF8_BOM.len()
            } else {
                0
            }
        }
    }
}

/// Leading horizontal whitespace (`' '` / `'\t'`) of the line containing `byte_offset`.
pub fn line_indent_at(source: &str, byte_offset: usize) -> &str {
    let start = line_start_offset(source, byte_offset);
    let rest = &source[start..];
    let len = rest
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &rest[..len]
}

/// Detect the primary single indentation step in `source` (e.g. `"\t"`, `"  "`, or `"    "`).
pub fn detect_indent_unit(source: &str) -> String {
    let mut tab_lines = 0usize;
    let mut space_indents: Vec<usize> = Vec::new();

    for line in source.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('\t') {
            tab_lines += 1;
        } else {
            let spaces = line.bytes().take_while(|&b| b == b' ').count();
            if spaces > 0 {
                space_indents.push(spaces);
            }
        }
    }

    if tab_lines > space_indents.len() {
        return "\t".to_string();
    }

    if space_indents.is_empty() {
        return "    ".to_string();
    }

    // Look for minimal positive deltas between consecutive indented lines, falling back to min indent.
    let mut deltas = [0usize; 9];
    let mut prev = 0usize;
    for &sp in &space_indents {
        let diff = sp.abs_diff(prev);
        if (2..=8).contains(&diff) {
            deltas[diff] += 1;
        }
        prev = sp;
    }

    if deltas[2] > 0 && deltas[2] >= deltas[4] {
        return "  ".to_string();
    }
    if deltas[4] > 0 {
        return "    ".to_string();
    }

    let min_sp = *space_indents.iter().min().unwrap_or(&4);
    if min_sp == 2 {
        "  ".to_string()
    } else if min_sp == 3 {
        "   ".to_string()
    } else if min_sp == 8 {
        "        ".to_string()
    } else {
        "    ".to_string()
    }
}

/// Strip common leading indentation from `block` and re-indent every non-empty line
/// with `target_indent`. Preserves empty lines as truly empty (no trailing spaces).
///
/// Handles both:
/// - Uniformly indented blocks (all lines have >= common indent)
/// - Blocks copied starting at column > 0 where line 0 has 0 leading spaces while
///   lines 1..N carry the original file indentation (common when callers pass slices
///   starting directly at a node's `start_byte`).
pub fn reindent_block(block: &str, target_indent: &str) -> String {
    let lf = block.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = lf.split('\n').collect();

    let non_empty: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| (i, *l))
        .collect();

    if non_empty.is_empty() {
        return String::new();
    }

    let leading_ws =
        |s: &str| -> usize { s.bytes().take_while(|&b| b == b' ' || b == b'\t').count() };

    let first_ws = leading_ws(non_empty[0].1);
    let rest_min_ws = non_empty[1..]
        .iter()
        .map(|(_, l)| leading_ws(l))
        .min()
        .unwrap_or(0);

    // Detect the "hanging first line" pattern:
    // line 0 has 0 indent, there are subsequent lines, and the last non-empty line
    // (typically `}` or closing statement) is indented identically to the minimum of lines 1..
    let hanging_first_line = first_ws == 0
        && non_empty.len() > 1
        && rest_min_ws > 0
        && leading_ws(non_empty.last().unwrap().1) == rest_min_ws
        && non_empty
            .last()
            .unwrap()
            .1
            .trim()
            .starts_with(['}', ']', ')']);

    let common_indent = if hanging_first_line {
        0
    } else {
        non_empty
            .iter()
            .map(|(_, l)| leading_ws(l))
            .min()
            .unwrap_or(0)
    };

    let mut out = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let strip = if hanging_first_line {
            if idx == non_empty[0].0 {
                0
            } else {
                rest_min_ws.min(leading_ws(line))
            }
        } else {
            common_indent.min(leading_ws(line))
        };
        let stripped = &line[strip..];
        let mut rebuilt = String::with_capacity(target_indent.len() + stripped.len());
        rebuilt.push_str(target_indent);
        rebuilt.push_str(stripped);
        out.push(rebuilt);
    }

    out.join("\n")
}

/// Remove uniform common indentation from a block (useful when displaying or nesting code).
pub fn dedent_block(block: &str) -> String {
    reindent_block(block, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_eol_accurately() {
        assert_eq!(detect_eol("a\nb\nc\n"), Eol::Lf);
        assert_eq!(detect_eol("a\r\nb\r\nc\r\n"), Eol::Crlf);
        assert_eq!(detect_eol("single line"), Eol::Lf);
    }

    #[test]
    fn detects_indent_units() {
        assert_eq!(detect_indent_unit("fn a() {\n  let x = 1;\n}\n"), "  ");
        assert_eq!(detect_indent_unit("fn a() {\n    let x = 1;\n}\n"), "    ");
        assert_eq!(detect_indent_unit("func a() {\n\treturn\n}\n"), "\t");
    }

    #[test]
    fn reindents_unindented_and_drifted_blocks() {
        let input = "  fn foo() {\n      let x = 1;\n  }";
        let out = reindent_block(input, "    ");
        assert_eq!(out, "    fn foo() {\n        let x = 1;\n    }");
    }

    #[test]
    fn reindents_hanging_first_line_block() {
        let input = "fn foo() {\n        let x = 1;\n    }";
        let out = reindent_block(input, "    ");
        assert_eq!(out, "    fn foo() {\n        let x = 1;\n    }");
    }

    #[test]
    fn preserves_blank_lines_without_trailing_spaces() {
        let input = "fn foo() {\n    let x = 1;\n\n    x\n}";
        let out = reindent_block(input, "    ");
        assert_eq!(
            out,
            "    fn foo() {\n        let x = 1;\n\n        x\n    }"
        );
    }
}

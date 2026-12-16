//! Markdown whitespace normalization and markdown-to-plain-text stripping.

use std::sync::LazyLock as Lazy;

use crate::citations::{LineKind, code_span_ranges, split_code};

/// Collapses and trims prose whitespace while preserving code lines.
pub(super) fn collapse_whitespace<'a>(
    lines: impl IntoIterator<Item = (&'a str, LineKind)>,
) -> String {
    let mut result = String::new();
    let mut blank_lines = 0;
    let mut content_end = 0;

    for (line, kind) in lines {
        let line = if matches!(kind, LineKind::Code) {
            line.lines().next().unwrap_or_default()
        } else {
            line.trim_end()
        };
        if matches!(kind, LineKind::Prose) && line.is_empty() {
            if result.is_empty() {
                continue;
            }
            blank_lines += 1;
            if blank_lines <= 2 {
                result.push('\n');
            }
        } else {
            blank_lines = 0;
            let line = if result.is_empty() && !matches!(kind, LineKind::Code) {
                line.trim_start()
            } else {
                line
            };
            result.push_str(line);
            content_end = result.len();
            result.push('\n');
        }
    }

    result.truncate(content_end);
    result
}

/// Strips Markdown formatting from prose while retaining fenced code as text.
pub(crate) fn strip_markdown(md: &str) -> String {
    strip_classified_markdown(&split_code(md).0)
        .into_iter()
        .map(|(line, _)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn strip_classified_markdown(lines: &[(&str, LineKind)]) -> Vec<(String, LineKind)> {
    let mut plain = Vec::new();
    let mut prose = String::new();
    for (line, kind) in lines {
        match kind {
            LineKind::Prose => prose.push_str(line),
            LineKind::Fence => {
                strip_prose(&prose, &mut plain);
                prose.clear();
            }
            LineKind::Code => {
                plain.extend(line.lines().map(|line| (line.to_owned(), LineKind::Code)))
            }
        }
    }
    strip_prose(&prose, &mut plain);
    plain
}

pub(super) fn strip_prose(md: &str, lines: &mut Vec<(String, LineKind)>) {
    use regex::Regex;
    use std::sync::LazyLock as Lazy;

    static BOLD_RE: Lazy<Regex> = static_regex!(r"\*\*([^*]+)\*\*");
    static ITALIC_RE: Lazy<Regex> = static_regex!(r"\*([^*]+)\*");
    static HEADING_RE: Lazy<Regex> = static_regex!(r"(?m)^#{1,6}\s+");
    // Table separator rows: | --- | --- | (with optional colons for alignment)
    static TABLE_SEP_RE: Lazy<Regex> = static_regex!(r"^\|\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|$");

    let s = strip_links(md);
    let s = BOLD_RE.replace_all(&s, "$1");
    let s = ITALIC_RE.replace_all(&s, "$1");
    let s = strip_inline_code_delimiters(&s);
    let s = HEADING_RE.replace_all(&s, "");

    for line in s.lines() {
        let trimmed = line.trim();

        // Skip table separator rows (| --- | --- |)
        if TABLE_SEP_RE.is_match(trimmed) {
            continue;
        }

        // Convert table data rows: strip leading/trailing pipes, replace inner pipes with tabs.
        // Require at least 2 chars so the slice `[1..len-1]` stays non-empty on single-pipe rows
        // (which aren't real tables anyway); a lone `|` previously panicked at `begin <= end`.
        if trimmed.len() >= 2 && trimmed.starts_with('|') && trimmed.ends_with('|') {
            let inner = &trimmed[1..trimmed.len() - 1];
            let cells: Vec<&str> = inner.split('|').map(|c| c.trim()).collect();
            lines.push((cells.join("\t"), LineKind::Prose));
            continue;
        }

        lines.push((line.to_owned(), LineKind::Prose));
    }
}

fn strip_links(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    while let Some(open) = rest.find('[') {
        let before = &rest[..open];
        match link_at(&rest[open..]) {
            Some((text, len)) => {
                out.push_str(before.strip_suffix('!').unwrap_or(before));
                out.push_str(&strip_links(text));
                rest = &rest[open + len..];
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = &rest[open + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn link_at(s: &str) -> Option<(&str, usize)> {
    let close = balanced(s, b'[', b']')?;
    let target = &s[close + 1..];
    if !target.starts_with('(') {
        return None;
    }
    let end = balanced(target, b'(', b')')?;
    Some((&s[1..close], close + 2 + end))
}

fn balanced(s: &str, open: u8, close: u8) -> Option<usize> {
    const MAX_NESTING: usize = 8;
    let mut depth = 0;
    for (i, b) in s.bytes().enumerate() {
        if b == open {
            depth += 1;
            if depth > MAX_NESTING {
                return None;
            }
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        } else if b == b'\n' {
            return None;
        }
    }
    None
}

/// Removes matched inline code delimiters and their optional padding.
pub(super) fn strip_inline_code_delimiters(markdown: &str) -> String {
    static PARAGRAPH_BREAK_RE: Lazy<regex::Regex> = static_regex!(r"\r?\n(?:[ \t]*\r?\n)+");

    let mut plain = String::with_capacity(markdown.len());
    let mut start = 0;
    for separator in PARAGRAPH_BREAK_RE.find_iter(markdown) {
        strip_paragraph_code_delimiters(&markdown[start..separator.start()], &mut plain);
        plain.push_str(separator.as_str());
        start = separator.end();
    }
    strip_paragraph_code_delimiters(&markdown[start..], &mut plain);
    plain
}

pub(super) fn strip_paragraph_code_delimiters(markdown: &str, plain: &mut String) {
    let mut copied = 0;
    for (start, end) in code_span_ranges(markdown.as_bytes()) {
        let width = markdown.as_bytes()[start..end]
            .iter()
            .take_while(|&&b| b == b'`')
            .count();
        let content = &markdown[start + width..end - width];
        let unpadded = content
            .strip_prefix(' ')
            .and_then(|s| s.strip_suffix(' '))
            .filter(|s| !s.trim_matches(' ').is_empty());
        plain.push_str(&markdown[copied..start]);
        plain.push_str(unpadded.unwrap_or(content));
        copied = end;
    }
    plain.push_str(&markdown[copied..]);
}

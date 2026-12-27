use std::fmt::Write as _;

use crate::types::ExtractionResult;

const MAX_HEADER_FIELD_CHARS: usize = 300;
const MAX_URL_HEADER_CHARS: usize = 512;

fn sanitize_header_field(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut pending_space = false;

    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if chars >= max_chars {
                break;
            }
            out.push(' ');
            chars += 1;
            pending_space = false;
        }
        if chars >= max_chars {
            break;
        }
        out.push(ch);
        chars += 1;
    }

    out
}

pub(crate) fn build_metadata_header(
    out: &mut String,
    result: &ExtractionResult,
    url: Option<&str>,
) {
    let meta = &result.metadata;

    let effective_url = url.or(meta.url.as_deref());
    if let Some(u) = effective_url {
        let clean = sanitize_header_field(u, MAX_URL_HEADER_CHARS);
        if !clean.is_empty() {
            let _ = writeln!(out, "> URL: {clean}");
        }
    }
    if let Some(t) = &meta.title {
        let clean = sanitize_header_field(t, MAX_HEADER_FIELD_CHARS);
        if !clean.is_empty() {
            let _ = writeln!(out, "> Title: {clean}");
        }
    }
    if let Some(d) = &meta.description {
        let clean = sanitize_header_field(d, MAX_HEADER_FIELD_CHARS);
        if !clean.is_empty() {
            let _ = writeln!(out, "> Description: {clean}");
        }
    }
    if let Some(a) = &meta.author {
        let clean = sanitize_header_field(a, MAX_HEADER_FIELD_CHARS);
        if !clean.is_empty() {
            let _ = writeln!(out, "> Author: {clean}");
        }
    }
    if let Some(d) = &meta.published_date {
        let clean = sanitize_header_field(d, MAX_HEADER_FIELD_CHARS);
        if !clean.is_empty() {
            let _ = writeln!(out, "> Published: {clean}");
        }
    }
    if let Some(l) = &meta.language {
        let clean = sanitize_header_field(l, MAX_HEADER_FIELD_CHARS);
        if !clean.is_empty() {
            let _ = writeln!(out, "> Language: {clean}");
        }
    }
    if meta.word_count > 0 {
        let _ = writeln!(out, "> Word count: {}", meta.word_count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_header_collapses_newlines_and_caps_length() {
        let mut result =
            crate::extract("<html><body><p>Hello world</p></body></html>", None).expect("extract");
        result.metadata.title = Some("Real Title\n# Injected Heading".into());
        result.metadata.description = Some(format!("First line\n\n## Forged\n{}", "a".repeat(500)));
        let mut out = String::new();
        build_metadata_header(&mut out, &result, Some("https://example.com\n# Bad"));
        for line in out.lines() {
            assert!(line.starts_with("> "), "escaped header quote: {line}");
        }
        let desc_line = out
            .lines()
            .find(|l| l.starts_with("> Description: "))
            .unwrap();
        assert!(desc_line.chars().count() <= "> Description: ".len() + MAX_HEADER_FIELD_CHARS);
    }
}

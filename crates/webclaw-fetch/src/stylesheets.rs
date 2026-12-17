//! External stylesheet enrichment for brand extraction.
//!
//! Fetches linked `<link rel="stylesheet" href="...">` resources through a
//! [`FetchClient`] (inheriting SSRF DNS pinning, timeouts, and body size caps)
//! with bounded concurrency, and injects them as `<style>` blocks before
//! `</head>` using UTF-8-safe ASCII case-insensitive scanning.

use std::sync::LazyLock;

use futures_util::stream::{self, StreamExt};
use regex::Regex;
use url::Url;

use crate::FetchClient;

const MAX_STYLESHEETS: usize = 10;
const STYLESHEET_CONCURRENCY: usize = 4;
const MAX_STYLESHEET_BYTES: usize = 2_000_000;

static STYLESHEET_LINK_RE: LazyLock<Regex> = static_regex!(
    r#"(?i)<link[^>]+rel=["']stylesheet["'][^>]+href=["']([^"']+)["']|<link[^>]+href=["']([^"']+)["'][^>]+rel=["']stylesheet["']"#
);

/// Extract up to `MAX_STYLESHEETS` (10) resolved external stylesheet URLs from HTML.
pub fn extract_stylesheet_urls(html: &str, base_url: &str) -> Vec<String> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    STYLESHEET_LINK_RE
        .captures_iter(html)
        .filter_map(|cap| {
            let raw_href = cap.get(1).or_else(|| cap.get(2))?.as_str();
            let decoded_href = crate::extractors::common::html_decode(raw_href);
            let resolved = base.join(&decoded_href).ok()?;
            matches!(resolved.scheme(), "http" | "https").then(|| resolved.to_string())
        })
        .take(MAX_STYLESHEETS)
        .collect()
}

/// Zero-allocation ASCII case-insensitive search for `needle` in `haystack`.
/// Because every matched byte is ASCII, the returned offset is always a valid
/// UTF-8 char boundary in `haystack`.
fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Inject `extra_css` before `</head>` (ASCII case-insensitive), or prepend it
/// when no closing head tag is present.
fn inject_styles(html: &str, extra_css: &str) -> String {
    if extra_css.is_empty() {
        return html.to_string();
    }
    if let Some(pos) = find_ascii_case_insensitive(html, "</head>") {
        let mut enriched = String::with_capacity(html.len() + extra_css.len());
        enriched.push_str(&html[..pos]);
        enriched.push_str(extra_css);
        enriched.push_str(&html[pos..]);
        enriched
    } else {
        format!("{extra_css}{html}")
    }
}

/// Fetch external stylesheets referenced in `html` through `client` and inject
/// them as inline `<style>` blocks so `webclaw_core::brand::extract_brand` can
/// inspect external CSS rules.
pub async fn enrich_html_with_stylesheets(
    client: &FetchClient,
    html: &str,
    base_url: &str,
) -> String {
    let hrefs = extract_stylesheet_urls(html, base_url);
    if hrefs.is_empty() {
        return html.to_string();
    }

    let css_blocks: Vec<String> = stream::iter(hrefs)
        .map(|href| async move {
            let fetched = client.fetch(&href).await.ok()?;
            if !(200..300).contains(&fetched.status) {
                return None;
            }
            let body = fetched.html;
            if body.len() >= MAX_STYLESHEET_BYTES || body.trim_start().starts_with("<!") {
                return None;
            }
            Some(body)
        })
        .buffered(STYLESHEET_CONCURRENCY)
        .filter_map(|opt| async move { opt })
        .collect()
        .await;

    if css_blocks.is_empty() {
        return html.to_string();
    }

    let mut extra_css = String::new();
    for body in css_blocks {
        extra_css.push_str("\n<style>\n");
        extra_css.push_str(&body);
        extra_css.push_str("\n</style>\n");
    }

    inject_styles(html, &extra_css)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_styles_handles_unicode_case_length_changes() {
        // 'İ' (2 bytes) lowercases to "i\u{307}" (3 bytes), 'ẞ' (3 bytes) to "ß" (2 bytes),
        // 'K' (3 bytes) to "k" (1 byte). Slicing with `html.to_lowercase().find()` panicked!
        let html = "<html><head><title>İstanbul ẞ Kelvin</title></HEAD><body>hi</body></html>";
        let out = inject_styles(html, "<style>body{color:red}</style>");
        assert!(out.contains("<style>body{color:red}</style></HEAD>"));
        assert!(out.contains("İstanbul ẞ Kelvin"));
    }

    #[test]
    fn extract_stylesheet_urls_resolves_and_filters_schemes() {
        let html = r#"
            <link rel="stylesheet" href="/a.css">
            <link href="https://cdn.example.com/b.css?v=1&amp;theme=dark" rel="stylesheet">
            <link rel="stylesheet" href="javascript:alert(1)">
            <link rel="icon" href="/favicon.ico">
        "#;
        let urls = extract_stylesheet_urls(html, "https://example.com/blog/post");
        assert_eq!(
            urls,
            vec![
                "https://example.com/a.css".to_string(),
                "https://cdn.example.com/b.css?v=1&theme=dark".to_string(),
            ]
        );
    }
}

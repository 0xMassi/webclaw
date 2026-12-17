//! Instagram post structured extractor.
//!
//! Uses Instagram's public embed endpoint
//! `/p/{shortcode}/embed/captioned/` which returns SSR HTML with the
//! full caption, author username, and thumbnail. No auth required.
//! The same endpoint serves reels and IGTV under `/reel/{code}` and
//! `/tv/{code}` URLs (we accept all three).

use serde_json::{Value, json};

use super::ExtractorInfo;
use super::common::collapse_whitespace;
use super::common::host_of;
use super::common::html_decode;
use crate::error::FetchError;
use crate::fetcher::Fetcher;

pub const INFO: ExtractorInfo = ExtractorInfo {
    name: "instagram_post",
    label: "Instagram post",
    description: "Returns full caption, author username, thumbnail, and post type (post / reel / tv) via Instagram's public embed.",
    url_patterns: &[
        "https://www.instagram.com/p/{shortcode}/",
        "https://www.instagram.com/reel/{shortcode}/",
        "https://www.instagram.com/tv/{shortcode}/",
    ],
};

pub fn matches(url: &str) -> bool {
    let host = host_of(url);
    if !matches!(host, "www.instagram.com" | "instagram.com") {
        return false;
    }
    parse_shortcode(url).is_some()
}

pub async fn extract(client: &dyn Fetcher, url: &str) -> Result<Value, FetchError> {
    let (kind, shortcode) = parse_shortcode(url).ok_or_else(|| {
        FetchError::Build(format!(
            "instagram_post: cannot parse shortcode from '{url}'"
        ))
    })?;

    // Instagram serves the same embed HTML for posts/reels/tv under /p/.
    let embed_url = format!("https://www.instagram.com/p/{shortcode}/embed/captioned/");
    let resp = client.fetch(&embed_url).await?;
    if resp.status != 200 {
        return Err(FetchError::Build(format!(
            "instagram embed returned status {} for {shortcode}",
            resp.status
        )));
    }

    let html = &resp.html;
    let username = parse_username(html);
    let caption = parse_caption(html);
    let thumbnail = parse_thumbnail(html);

    Ok(json!({
        "url":               url,
        "embed_url":         embed_url,
        "shortcode":         shortcode,
        "kind":              kind,
        "data_completeness": "embed",
        "author_username":   username,
        "caption":           caption,
        "thumbnail_url":     thumbnail,
        "canonical_url":     format!("https://www.instagram.com/{}/{shortcode}/", path_segment_for(kind)),
    }))
}

// ---------------------------------------------------------------------------
// URL parsing
// ---------------------------------------------------------------------------

/// Returns `(kind, shortcode)` where kind ∈ {`post`, `reel`, `tv`}.
fn parse_shortcode(url: &str) -> Option<(&'static str, String)> {
    let path = url.split("://").nth(1)?.split_once('/').map(|(_, p)| p)?;
    let stripped = path.split(['?', '#']).next()?.trim_end_matches('/');
    let mut segs = stripped.split('/').filter(|s| !s.is_empty());
    let first = segs.next()?;
    let kind = match first {
        "p" => "post",
        "reel" | "reels" => "reel",
        "tv" => "tv",
        _ => return None,
    };
    let shortcode = segs.next()?;
    if shortcode.is_empty() {
        return None;
    }
    Some((kind, shortcode.to_string()))
}

fn path_segment_for(kind: &str) -> &'static str {
    match kind {
        "reel" => "reel",
        "tv" => "tv",
        _ => "p",
    }
}

// ---------------------------------------------------------------------------
// HTML scraping
// ---------------------------------------------------------------------------

/// Username appears as the anchor text inside `<a class="CaptionUsername">`.
fn parse_username(html: &str) -> Option<String> {
    let re = cached_regex!(r#"(?s)class="CaptionUsername"[^>]*>([^<]+)<"#);
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| html_decode(m.as_str().trim()))
}

/// Caption sits inside `<div class="Caption">` after the username anchor.
/// We grab the whole Caption block and strip out the username link, time
/// node, and any trailing "Photo by" / "View ... on Instagram" boilerplate.
fn parse_caption(html: &str) -> Option<String> {
    let outer = cached_regex!(r#"(?s)<div\s+class="Caption"[^>]*>(.*?)</div>"#);
    let block = outer.captures(html)?.get(1)?.as_str();

    // Strip everything wrapped in <a class="CaptionUsername">...</a>.
    let user_re = cached_regex!(r#"(?s)<a[^>]*class="CaptionUsername"[^>]*>.*?</a>"#);
    let stripped = user_re.replace_all(block, "");

    // Then strip anything remaining tagged.
    let tag_re = cached_regex!(r"<[^>]+>");
    let text = tag_re.replace_all(&stripped, " ");

    let cleaned = collapse_whitespace(&html_decode(text.trim()));
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Thumbnail is the `<img class="EmbeddedMediaImage">` inside the embed
/// (or the og:image as fallback).
fn parse_thumbnail(html: &str) -> Option<String> {
    let img_re =
        cached_regex!(r#"(?s)<img[^>]+class="[^"]*EmbeddedMediaImage[^"]*"[^>]+src="([^"]+)""#);
    if let Some(m) = img_re.captures(html).and_then(|c| c.get(1)) {
        return Some(html_decode(m.as_str()));
    }
    let og_re = cached_regex!(r#"(?i)<meta[^>]+property="og:image"[^>]+content="([^"]+)""#);
    og_re
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| html_decode(m.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_post_reel_tv_urls() {
        assert!(matches("https://www.instagram.com/p/DT-RICMjeK5/"));
        assert!(matches(
            "https://www.instagram.com/p/DT-RICMjeK5/?img_index=1"
        ));
        assert!(matches("https://www.instagram.com/reel/abc123/"));
        assert!(matches("https://www.instagram.com/tv/abc123/"));
        assert!(!matches("https://www.instagram.com/ticketswave"));
        assert!(!matches("https://www.instagram.com/"));
        assert!(!matches("https://example.com/p/abc/"));
    }

    #[test]
    fn parse_shortcode_reads_each_kind() {
        assert_eq!(
            parse_shortcode("https://www.instagram.com/p/DT-RICMjeK5/?img_index=1"),
            Some(("post", "DT-RICMjeK5".into()))
        );
        assert_eq!(
            parse_shortcode("https://www.instagram.com/reel/abc123/"),
            Some(("reel", "abc123".into()))
        );
        assert_eq!(
            parse_shortcode("https://www.instagram.com/tv/abc123"),
            Some(("tv", "abc123".into()))
        );
    }

    #[test]
    fn parse_username_pulls_anchor_text() {
        let html = r#"<a class="CaptionUsername" href="...">ticketswave</a>"#;
        assert_eq!(parse_username(html).as_deref(), Some("ticketswave"));
    }

    #[test]
    fn parse_caption_strips_username_anchor() {
        let html = r#"<div class="Caption"><a class="CaptionUsername" href="...">ticketswave</a> Some caption text here</div>"#;
        assert_eq!(
            parse_caption(html).as_deref(),
            Some("Some caption text here")
        );
    }
}

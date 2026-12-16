//! Brand name, logo, favicon, and OG image extraction from the HTML DOM.

use scraper::{Html, Selector};
use url::Url;

use super::LogoVariant;

pub(super) fn find_logo(doc: &Html, base_url: Option<&Url>) -> Option<String> {
    if let Some(url) = find_logo_in_scope(doc, base_url, "header img, nav img") {
        return Some(url);
    }

    // Strategy 2: <a href="/"> containing an <img> (homepage link with image)
    for el in doc.select(selector!("a[href='/'] img, a[href] img")) {
        // Check if parent <a> links to homepage
        if let Some(parent) = el.parent().and_then(|p| p.value().as_element()) {
            let href = parent.attr("href").unwrap_or("");
            if (href == "/" || href.ends_with(".com") || href.ends_with(".com/"))
                && let Some(src) = el.value().attr("src")
            {
                return Some(resolve_url(src, base_url));
            }
        }
    }

    None
}

pub(super) fn find_logo_in_scope(
    doc: &Html,
    base_url: Option<&Url>,
    selector_str: &str,
) -> Option<String> {
    let selector = Selector::parse(selector_str).ok()?;
    for el in doc.select(&selector) {
        let class = el.value().attr("class").unwrap_or("");
        let id = el.value().attr("id").unwrap_or("");
        let alt = el.value().attr("alt").unwrap_or("");
        let src = el.value().attr("src")?;
        if contains_ci(class, "logo") || contains_ci(id, "logo") || contains_ci(alt, "logo") {
            return Some(resolve_url(src, base_url));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Favicon detection
// ---------------------------------------------------------------------------

pub(super) fn find_favicon(doc: &Html, base_url: Option<&Url>) -> Option<String> {
    doc.select(selector!("link[rel]"))
        .find(|el| {
            el.value()
                .attr("rel")
                .is_some_and(|r| r.to_lowercase().contains("icon"))
        })
        .and_then(|el| el.value().attr("href"))
        .map(|href| resolve_url(href, base_url))
}

// ---------------------------------------------------------------------------
// Brand name extraction
// ---------------------------------------------------------------------------

/// Extract brand name from metadata, with fallback chain:
/// 1. og:site_name
/// 2. <meta name="application-name">
/// 3. <title> (cleaned up — strip " - Home", " | Official", etc.)
pub(super) fn extract_brand_name(doc: &Html) -> Option<String> {
    // og:site_name
    for el in doc.select(selector!("meta[property='og:site_name']")) {
        if let Some(content) = el.value().attr("content") {
            let name = content.trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }

    // application-name
    for el in doc.select(selector!("meta[name='application-name']")) {
        if let Some(content) = el.value().attr("content") {
            let name = content.trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }

    // <title> with cleanup
    for el in doc.select(selector!("title")) {
        let title: String = el.text().collect();
        let title = title.trim();
        if !title.is_empty() {
            return Some(clean_title_to_brand(title));
        }
    }

    None
}

/// Clean a page <title> to extract just the brand name.
/// "Akari Corporation - Home" → "Akari Corporation"
/// "Products | Vercel" → "Vercel" (take the shorter part)
pub(super) fn clean_title_to_brand(title: &str) -> String {
    // Split on common separators
    for sep in [" | ", " - ", " — ", " · ", " :: ", " // "] {
        if let Some(pos) = title.find(sep) {
            let left = title[..pos].trim();
            let right = title[pos + sep.len()..].trim();
            // Common suffixes that indicate the left part is the page name, not the brand
            let page_suffixes = ["home", "homepage", "official", "welcome"];
            if page_suffixes
                .iter()
                .any(|s| left.to_lowercase().ends_with(s))
            {
                return left.to_string();
            }
            if page_suffixes
                .iter()
                .any(|s| right.to_lowercase().ends_with(s))
            {
                return left.to_string();
            }
            // Take the shorter part (brand names tend to be shorter than page titles)
            if right.len() < left.len() && right.len() >= 2 {
                return right.to_string();
            }
            return left.to_string();
        }
    }
    title.to_string()
}

// ---------------------------------------------------------------------------
// Multi-logo detection
// ---------------------------------------------------------------------------

/// Find ALL logo variants from the page.
pub(super) fn find_all_logos(doc: &Html, base_url: Option<&Url>) -> Vec<LogoVariant> {
    let mut logos = Vec::new();
    let mut seen_urls: std::collections::HashSet<String> = std::collections::HashSet::new();

    let mut add = |url: String, kind: &str| {
        if !url.is_empty() && seen_urls.insert(url.clone()) {
            logos.push(LogoVariant {
                url,
                kind: kind.to_string(),
            });
        }
    };

    // Favicons (rel="icon", rel="shortcut icon")
    for el in doc.select(selector!("link[rel]")) {
        let rel = el.value().attr("rel").unwrap_or("").to_lowercase();
        if let Some(href) = el.value().attr("href")
            && rel.contains("icon")
            && !rel.contains("apple")
        {
            add(resolve_url(href, base_url), "favicon");
        }
    }

    // Apple touch icons
    for el in doc.select(selector!("link[rel='apple-touch-icon']")) {
        if let Some(href) = el.value().attr("href") {
            add(resolve_url(href, base_url), "apple-touch-icon");
        }
    }
    for el in doc.select(selector!("link[rel='apple-touch-icon-precomposed']")) {
        if let Some(href) = el.value().attr("href") {
            add(resolve_url(href, base_url), "apple-touch-icon");
        }
    }

    // Logo images in header/nav first. Product/customer logo grids elsewhere
    // are common on SaaS sites and should not become the primary brand signal.
    for el in doc.select(selector!("header img, nav img")) {
        let class = el.value().attr("class").unwrap_or("");
        let id = el.value().attr("id").unwrap_or("");
        let alt = el.value().attr("alt").unwrap_or("");
        if (contains_ci(class, "logo") || contains_ci(id, "logo") || contains_ci(alt, "logo"))
            && let Some(src) = el.value().attr("src")
        {
            add(resolve_url(src, base_url), "logo");
        }
    }

    // Inline SVGs that look like logos (in header/nav, with viewBox)
    for el in doc.select(selector!(
        "header svg[viewBox], nav svg[viewBox], a svg[viewBox]"
    )) {
        // We can't return SVG content as a URL, but we can note it exists
        if logos.iter().all(|l| l.kind != "svg") {
            // Try to find if the SVG is wrapped in a link to homepage
            if let Some(parent) = el.parent().and_then(|p| p.value().as_element())
                && parent
                    .attr("href")
                    .is_some_and(|h| h == "/" || h.ends_with(".com") || h.ends_with(".com/"))
            {
                logos.push(LogoVariant {
                    url: "(inline-svg)".to_string(),
                    kind: "svg".to_string(),
                });
            }
        }
    }

    logos
}

/// Find Open Graph image.
pub(super) fn find_og_image(doc: &Html, base_url: Option<&Url>) -> Option<String> {
    for el in doc.select(selector!("meta[property='og:image']")) {
        if let Some(content) = el.value().attr("content") {
            let url = content.trim();
            if !url.is_empty() {
                return Some(resolve_url(url, base_url));
            }
        }
    }
    // Twitter card image as fallback
    for el in doc.select(selector!("meta[name='twitter:image']")) {
        if let Some(content) = el.value().attr("content") {
            let url = content.trim();
            if !url.is_empty() {
                return Some(resolve_url(url, base_url));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(super) fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

pub(super) fn resolve_url(src: &str, base_url: Option<&Url>) -> String {
    match base_url {
        Some(base) => base
            .join(src)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| src.to_string()),
        None => src.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

//! Brand name, logo, favicon, and OG image extraction from the HTML DOM.

use std::fmt::Write as _;

use scraper::{ElementRef, Html};
use url::Url;

use crate::text::{contains_ascii_ci, ends_with_ascii_ci};

use super::LogoVariant;

pub(super) fn find_logo(doc: &Html, base_url: Option<&Url>) -> Option<String> {
    for el in doc.select(selector!("header img, nav img")) {
        let class = el.value().attr("class").unwrap_or("");
        let id = el.value().attr("id").unwrap_or("");
        let alt = el.value().attr("alt").unwrap_or("");
        let Some(src) = el.value().attr("src") else {
            continue;
        };
        if contains_ascii_ci(class, "logo")
            || contains_ascii_ci(id, "logo")
            || contains_ascii_ci(alt, "logo")
        {
            return Some(resolve_url(src, base_url));
        }
    }

    for el in doc.select(selector!("a[href='/'] img, a[href] img")) {
        if let Some(parent) = el.parent().and_then(|p| p.value().as_element()) {
            let href = parent.attr("href").unwrap_or("");
            if (href == "/" || href.ends_with(".com") || href.ends_with(".com/"))
                && let Some(src) = el.value().attr("src")
            {
                return Some(resolve_url(src, base_url));
            }
        }
    }

    inline_svg_logo(doc, base_url)
}

const MAX_INLINE_SVG_LOGO_BYTES: usize = 32 * 1024;

fn inline_svg_logo(doc: &Html, base_url: Option<&Url>) -> Option<String> {
    for svg in doc.select(selector!(
        "header svg[viewBox], nav svg[viewBox], a svg[viewBox]"
    )) {
        let mut ancestors = svg.ancestors().filter_map(ElementRef::wrap);
        let Some(link) = ancestors.clone().take(3).find(|e| e.value().name() == "a") else {
            continue;
        };
        let in_chrome = ancestors.any(|e| matches!(e.value().name(), "header" | "nav"));
        let says_logo = [svg, link].iter().any(|e| {
            e.value()
                .attrs()
                .any(|(k, v)| !matches!(k, "href" | "d") && contains_ascii_ci(v, "logo"))
        });
        let home = link
            .value()
            .attr("href")
            .is_some_and(|h| is_home_link(h, base_url));
        if !(home || in_chrome && says_logo) {
            continue;
        }
        let markup = svg.html();
        if markup.len() <= MAX_INLINE_SVG_LOGO_BYTES {
            return Some(svg_data_uri(&markup));
        }
    }
    None
}

fn is_home_link(href: &str, base_url: Option<&Url>) -> bool {
    let href = href.trim();
    let path = match base_url.map(|base| (base, base.join(href))) {
        Some((base, Ok(url))) if url.host_str() == base.host_str() => url.path().to_string(),
        Some(_) => return false,
        None => href.to_string(),
    };
    if !path.starts_with('/') || path.starts_with("//") {
        return false;
    }
    let path = path.trim_matches('/');
    path.is_empty() || is_locale(path)
}

fn is_locale(segment: &str) -> bool {
    let two_letters = |s: &str| s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic());
    match segment.split_once(['-', '_']) {
        Some((language, region)) => two_letters(language) && two_letters(region),
        None => two_letters(segment),
    }
}

fn svg_data_uri(markup: &str) -> String {
    let markup = if markup.contains("xmlns=") {
        markup.to_string()
    } else {
        markup.replacen("<svg", r#"<svg xmlns="http://www.w3.org/2000/svg""#, 1)
    };
    let mut uri = String::from("data:image/svg+xml,");
    for b in markup.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~!$&'()*+,;=:@/".contains(&b) {
            uri.push(b as char);
        } else {
            let _ = write!(uri, "%{b:02X}");
        }
    }
    uri
}

// ---------------------------------------------------------------------------
// Favicon detection
// ---------------------------------------------------------------------------

pub(super) fn find_favicon(doc: &Html, base_url: Option<&Url>) -> Option<String> {
    doc.select(selector!("link[rel]"))
        .find(|el| {
            el.value()
                .attr("rel")
                .is_some_and(|r| contains_ascii_ci(r, "icon"))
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
            if page_suffixes.iter().any(|s| ends_with_ascii_ci(left, s)) {
                return left.to_string();
            }
            if page_suffixes.iter().any(|s| ends_with_ascii_ci(right, s)) {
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

    for el in doc.select(selector!("link[rel]")) {
        let rel = el.value().attr("rel").unwrap_or("");
        if let Some(href) = el.value().attr("href")
            && contains_ascii_ci(rel, "icon")
            && !contains_ascii_ci(rel, "apple")
        {
            add(resolve_url(href, base_url), "favicon");
        }
    }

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

    for el in doc.select(selector!("header img, nav img")) {
        let class = el.value().attr("class").unwrap_or("");
        let id = el.value().attr("id").unwrap_or("");
        let alt = el.value().attr("alt").unwrap_or("");
        if (contains_ascii_ci(class, "logo")
            || contains_ascii_ci(id, "logo")
            || contains_ascii_ci(alt, "logo"))
            && let Some(src) = el.value().attr("src")
        {
            add(resolve_url(src, base_url), "logo");
        }
    }

    if let Some(uri) = inline_svg_logo(doc, base_url) {
        add(uri, "svg");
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

//! Font family extraction from CSS declarations, shorthand rules, and Google Fonts URLs.

use std::collections::HashMap;

use super::{CssDecl, FONT_SHORTHAND_FAMILY};

/// Extract a font family name from a font file URL.
/// e.g., `/fonts/Inter-Variable.woff2` → "Inter"
pub(super) fn extract_font_name_from_url(url: &str) -> Option<String> {
    let filename = url.rsplit('/').next()?;
    let stem = filename.split('.').next()?;
    let clean = stem
        .split('-')
        .take_while(|part| {
            !matches!(
                part.to_lowercase().as_str(),
                "regular"
                    | "bold"
                    | "italic"
                    | "light"
                    | "medium"
                    | "semibold"
                    | "variable"
                    | "subset"
                    | "latin"
                    | "cyrillic"
                    | "woff"
                    | "woff2"
            )
        })
        .enumerate()
        .filter(|(i, part)| *i == 0 || !is_build_hash(part))
        .map(|(_, part)| part)
        .collect::<Vec<_>>()
        .join(" ");

    if clean.is_empty() || clean.len() < 2 {
        None
    } else {
        Some(clean)
    }
}

fn is_build_hash(part: &str) -> bool {
    part.len() >= 6
        && part
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && part.chars().any(|c| c.is_ascii_digit())
        && part.chars().any(|c| c.is_ascii_lowercase())
}

pub(super) fn extract_google_fonts_from_url(url: &str) -> Vec<String> {
    let query = url.split_once('?').map_or(url, |(_, q)| q);
    url::form_urlencoded::parse(query.as_bytes())
        .filter(|(key, _)| key == "family")
        .filter_map(|(_, family)| {
            let name = family.split(':').next().unwrap_or("").trim();
            (!name.is_empty()).then(|| name.to_string())
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Color extraction
// ---------------------------------------------------------------------------

/// Generic font families that aren't brand-specific.
pub(super) const GENERIC_FONTS: &[&str] = &[
    "serif",
    "sans-serif",
    "monospace",
    "cursive",
    "fantasy",
    "system-ui",
    "ui-serif",
    "ui-sans-serif",
    "ui-monospace",
    "ui-rounded",
    "emoji",
    "math",
    "fangsong",
    "inherit",
    "initial",
    "unset",
    "revert",
    "arial",
    "times",
    "times new roman",
    "courier new",
    "georgia",
    "menlo",
    "monaco",
    "consolas",
    "liberation mono",
    "sf mono",
    "sfmono-regular",
    "source code pro",
    "apple color emoji",
    "segoe ui",
    "segoe ui emoji",
    "segoe ui symbol",
    "noto color emoji",
    "blinkmacsystemfont",
    "-apple-system",
];

pub(super) fn extract_fonts(decls: &[CssDecl], brand_name: Option<&str>) -> Vec<String> {
    let mut freq: HashMap<String, usize> = HashMap::new();
    let brand = brand_name.unwrap_or("").to_ascii_lowercase();

    for decl in decls {
        if decl.property != "font-family" && decl.property != "font" {
            continue;
        }

        // For shorthand `font:`, extract only the family tail after the
        // size/line-height token. The previous implementation treated values
        // like `500 12px Roboto` as a font family, which polluted `/v1/brand`
        // output with CSS declarations instead of usable family names.
        let family_str = if decl.property == "font" {
            match parse_font_shorthand_family(&decl.value) {
                Some(family) => family,
                None => continue,
            }
        } else {
            decl.value.clone()
        };

        for font in split_font_families(&family_str) {
            let lower = font.to_lowercase();
            if !GENERIC_FONTS.contains(&lower.as_str())
                && !is_junk_font_name(&lower)
                && !is_third_party_auth_font(&lower, &brand)
            {
                *freq.entry(font).or_insert(0) += 1;
            }
        }
    }

    let mut fonts: Vec<(String, usize)> = freq.into_iter().collect();
    fonts.sort_by_key(|f| std::cmp::Reverse(f.1));
    fonts.into_iter().map(|(name, _)| name).collect()
}

pub(super) fn is_third_party_auth_font(name: &str, brand_name: &str) -> bool {
    !brand_name.contains("google") && name.contains("google sans")
}

pub(super) fn parse_font_shorthand_family(value: &str) -> Option<String> {
    let caps = FONT_SHORTHAND_FAMILY.captures(value)?;
    let mut family = caps.get(1)?.as_str().trim().to_string();

    // Drop the optional slash line-height residue if it was not consumed due
    // to unusual whitespace, then leave comma-separated family names intact.
    if let Some(stripped) = family.strip_prefix('/') {
        family = stripped
            .split_once(' ')
            .map(|(_, rest)| rest)
            .unwrap_or("")
            .trim()
            .to_string();
    }

    if family.is_empty() {
        None
    } else {
        Some(family)
    }
}

pub(super) fn is_junk_font_name(name: &str) -> bool {
    if name.starts_with("var(") {
        return true;
    }
    if name.len() >= 8 && name.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    if name
        .split_whitespace()
        .next()
        .is_some_and(|part| part.len() >= 8 && part.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return true;
    }
    if name.len() < 3 {
        return true;
    }
    if name.contains("katex")
        || name.contains("open dyslexic")
        || name.contains("opendyslexic")
        || name.contains("math")
        || name.contains("fraktur")
        || name.contains("caligraphic")
        || name.contains("typewriter")
        || name.contains("glyph")
        || name.contains("icon")
        || name.contains("emoji")
        || name.contains("symbol")
    {
        return true;
    }
    if name.contains([
        '!', '/', '"', '&', '?', '=', '%', '$', '(', ')', '{', '}', '[', ']', '<', '>', '\n',
    ]) || name.contains("font-family")
        || name.contains("' ")
        || name.contains("px ")
        || name.contains("rem ")
        || name.contains("em ")
    {
        return true;
    }
    if name.starts_with('_') || name.starts_with("--") {
        return true;
    }
    false
}

pub(super) fn split_font_families(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| {
            unescape_css(s.trim())
                .trim_matches(|c: char| c == '"' || c == '\'' || c == '\\' || c.is_whitespace())
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn unescape_css(value: &str) -> String {
    if !value.contains('\\') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 {
            match chars.peek() {
                Some(h) if h.is_ascii_hexdigit() => {
                    hex.push(*h);
                    chars.next();
                }
                _ => break,
            }
        }
        if hex.is_empty() {
            match chars.next() {
                Some('\n') | None => out.push('\\'),
                Some(other) => out.push(other),
            }
            continue;
        }
        if chars.peek().is_some_and(|w| w.is_whitespace()) {
            chars.next();
        }
        let decoded = u32::from_str_radix(&hex, 16)
            .ok()
            .filter(|&cp| cp != 0)
            .and_then(char::from_u32)
            .unwrap_or('\u{FFFD}');
        out.push(decoded);
    }
    out
}

// ---------------------------------------------------------------------------
// Logo detection
// ---------------------------------------------------------------------------

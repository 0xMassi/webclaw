//! Font family extraction from CSS declarations, shorthand rules, and Google Fonts URLs.

use std::collections::HashMap;

use super::{CssDecl, FONT_SHORTHAND_FAMILY};

/// Extract a font family name from a font file URL.
/// e.g., `/fonts/Inter-Variable.woff2` → "Inter"
pub(super) fn extract_font_name_from_url(url: &str) -> Option<String> {
    let filename = url.rsplit('/').next()?;
    let stem = filename.split('.').next()?;
    // Clean up common suffixes: -Regular, -Bold, -Variable, -subset, etc.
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
        .collect::<Vec<_>>()
        .join(" ");

    if clean.is_empty() || clean.len() < 2 {
        None
    } else {
        Some(clean)
    }
}

/// Extract font family names from a Google Fonts CSS URL.
/// e.g., `https://fonts.googleapis.com/css2?family=Inter:wght@400;700&family=Roboto+Mono`
pub(super) fn extract_google_fonts_from_url(url: &str) -> Vec<String> {
    let mut fonts = Vec::new();
    for part in url.split('&') {
        let family = if let Some(rest) = part.strip_prefix("family=") {
            rest
        } else if let Some(rest) = part.split("family=").nth(1) {
            rest
        } else {
            continue;
        };
        // Take everything before `:` (weight/style specs)
        let name = family.split(':').next().unwrap_or(family);
        // Replace + with space
        let clean = name.replace('+', " ");
        if !clean.is_empty() {
            fonts.push(clean);
        }
    }
    fonts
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

/// Filter out junk font names: CSS variables, hex hashes (Next.js font optimization),
/// single-character names, and other non-human-readable values.
pub(super) fn is_junk_font_name(name: &str) -> bool {
    // CSS variable references: var(--font-mono)
    if name.starts_with("var(") {
        return true;
    }
    // Hex hash strings (Next.js font optimization): "5b01f339abf2f1a5"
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
    // Too short to be a real font name
    if name.len() < 3 {
        return true;
    }
    // Third-party rendering libraries and icon fonts overwhelm app shells
    // like claude.com/openai.com but are not product typography.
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
    // Malformed shorthand leftovers and CSS-internal values.
    if name.contains(')')
        || name.contains('!')
        || name.contains('/')
        || name.contains("px ")
        || name.contains("rem ")
        || name.contains("em ")
    {
        return true;
    }
    // Starts with underscore or double dash (CSS internals)
    if name.starts_with('_') || name.starts_with("--") {
        return true;
    }
    false
}

/// Split a font-family CSS value into individual font names.
/// Handles both quoted and unquoted names.
pub(super) fn split_font_families(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| {
            s.trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// Logo detection
// ---------------------------------------------------------------------------

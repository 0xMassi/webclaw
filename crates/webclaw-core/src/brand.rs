/// Brand identity extraction from HTML.
/// Pure DOM/CSS analysis: extracts colors, fonts, logo, and favicon
/// from style blocks, inline styles, and semantic HTML patterns.
/// No network calls, no LLM — WASM-safe.
use std::sync::LazyLock as Lazy;

use regex::Regex;
use scraper::Html;
use serde::Serialize;
use url::Url;

use crate::llm::decode_html_entities;

mod colors;
mod fonts;
mod media;

use colors::extract_colors;
use fonts::{extract_font_name_from_url, extract_fonts, extract_google_fonts_from_url};
use media::{extract_brand_name, find_all_logos, find_favicon, find_logo, find_og_image};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct BrandColor {
    pub hex: String,
    pub usage: ColorUsage,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Hash)]
pub enum ColorUsage {
    Primary,
    Secondary,
    Background,
    Text,
    Accent,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogoVariant {
    pub url: String,
    pub kind: String, // "favicon", "apple-touch-icon", "logo", "og-image", "svg"
}

#[derive(Debug, Clone, Serialize)]
pub struct BrandIdentity {
    /// Brand name extracted from og:site_name, application-name, or `<title>`.
    pub name: Option<String>,
    pub colors: Vec<BrandColor>,
    pub fonts: Vec<String>,
    /// All discovered logo variants (favicon, apple-touch-icon, og:image, etc.)
    pub logos: Vec<LogoVariant>,
    /// Primary logo URL (best guess).
    pub logo_url: Option<String>,
    pub favicon_url: Option<String>,
    /// Open Graph image (background/hero image).
    pub og_image: Option<String>,
}

// ---------------------------------------------------------------------------
// Regex patterns (compiled once)
// ---------------------------------------------------------------------------

/// Matches CSS declarations with a property and value, e.g. `color: #fff;`
static CSS_DECL: Lazy<Regex> = static_regex!(r"(?i)([\w-]+)\s*:\s*([^;}{]+)");

/// Matches hex colors: #RGB or #RRGGBB
static HEX_COLOR: Lazy<Regex> = static_regex!(r"#([0-9a-fA-F]{3})\b|#([0-9a-fA-F]{6})\b");

/// Matches rgb(r, g, b)
static RGB_COLOR: Lazy<Regex> =
    static_regex!(r"(?i)rgb\(\s*(\d{1,3})\s*,\s*(\d{1,3})\s*,\s*(\d{1,3})\s*\)");

/// Matches rgba(r, g, b, a)
static RGBA_COLOR: Lazy<Regex> =
    static_regex!(r"(?i)rgba\(\s*(\d{1,3})\s*,\s*(\d{1,3})\s*,\s*(\d{1,3})\s*,\s*[\d.]+\s*\)");

/// Matches hsl(h, s%, l%)
static HSL_COLOR: Lazy<Regex> = static_regex!(
    r"(?i)hsla?\(\s*(\d{1,3})\s*,\s*(\d{1,3})%\s*,\s*(\d{1,3})%\s*(?:,\s*[\d.]+\s*)?\)"
);

/// Matches the family tail of CSS `font:` shorthand after size/line-height.
static FONT_SHORTHAND_FAMILY: Lazy<Regex> = static_regex!(
    r#"(?ix)
        (?:^|\s)
        (?:xx-small|x-small|small|medium|large|x-large|xx-large|larger|smaller|\d*\.?\d+(?:px|rem|em|pt|pc|in|cm|mm|%|vw|vh|vmin|vmax))
        (?:\s*/\s*[^\s,]+)?
        \s+
        (.+)$
    "#
);

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Extract brand identity from raw HTML.
///
/// `html` -- raw HTML string
/// `url`  -- optional base URL for resolving relative paths
pub fn extract_brand(html: &str, url: Option<&str>) -> BrandIdentity {
    let doc = Html::parse_document(html);
    let base_url = url.and_then(|u| Url::parse(u).ok());

    let name = extract_brand_name(&doc);
    let css_sources = collect_css(&doc);
    let colors = extract_colors(&css_sources, name.as_deref());
    let fonts = extract_fonts(&css_sources, name.as_deref());
    let logo_url = find_logo(&doc, base_url.as_ref());
    let favicon_url = find_favicon(&doc, base_url.as_ref());
    let logos = find_all_logos(&doc, base_url.as_ref());
    let og_image = find_og_image(&doc, base_url.as_ref());

    BrandIdentity {
        name,
        colors,
        fonts,
        logos,
        logo_url,
        favicon_url,
        og_image,
    }
}

// ---------------------------------------------------------------------------
// CSS collection
// ---------------------------------------------------------------------------

/// A CSS declaration with its property context and raw value.
struct CssDecl {
    property: String,
    value: String,
}

fn collect_css(doc: &Html) -> Vec<CssDecl> {
    let mut decls = Vec::new();

    for el in doc.select(selector!("style")) {
        let text = decode_html_entities(&el.text().collect::<String>());
        parse_declarations(&text, &mut decls);
        parse_css_variables(&text, &mut decls);
    }

    for el in doc.select(selector!("[style]")) {
        if let Some(style) = el.value().attr("style") {
            parse_declarations(style, &mut decls);
            parse_css_variables(style, &mut decls);
        }
    }

    for el in doc.select(selector!("[class]")) {
        if let Some(class) = el.value().attr("class") {
            parse_tailwind_colors(class, &mut decls);
        }
    }

    for el in doc.select(selector!("meta[name='theme-color']")) {
        if let Some(content) = el.value().attr("content") {
            decls.push(CssDecl {
                property: "background-color".to_string(),
                value: content.to_string(),
            });
        }
    }

    for el in doc.select(selector!("link[rel='preload'][as='font']")) {
        if let Some(href) = el.value().attr("href")
            && let Some(font_name) = extract_font_name_from_url(href)
        {
            decls.push(CssDecl {
                property: "font-family".to_string(),
                value: format!("\"{}\"", font_name),
            });
        }
    }

    for el in doc.select(selector!("link[rel='stylesheet']")) {
        if let Some(href) = el.value().attr("href")
            && (href.contains("fonts.googleapis.com") || href.contains("fonts.bunny.net"))
        {
            for font in extract_google_fonts_from_url(href) {
                decls.push(CssDecl {
                    property: "font-family".to_string(),
                    value: format!("\"{}\"", font),
                });
            }
        }
    }

    decls
}

fn parse_declarations(css_text: &str, out: &mut Vec<CssDecl>) {
    for cap in CSS_DECL.captures_iter(css_text) {
        let property = cap[1].to_ascii_lowercase();
        let value = cap[2].trim().to_string();
        out.push(CssDecl { property, value });
    }
}

/// Extract CSS custom properties that look like color values.
/// e.g., `--primary: #3b82f6;` or `--brand-bg: rgb(30, 41, 59);`
static CSS_VAR: Lazy<Regex> = static_regex!(r"(?i)--([\w-]+)\s*:\s*([^;}{]+)");

fn parse_css_variables(css_text: &str, out: &mut Vec<CssDecl>) {
    for cap in CSS_VAR.captures_iter(css_text) {
        let var_name = cap[1].to_ascii_lowercase();
        let value = cap[2].trim().to_string();

        // Only keep vars that contain a color value
        if HEX_COLOR.is_match(&value)
            || RGB_COLOR.is_match(&value)
            || RGBA_COLOR.is_match(&value)
            || HSL_COLOR.is_match(&value)
        {
            // Classify by variable name
            let property = if var_name.contains("background") || var_name.contains("bg") {
                "background-color"
            } else if var_name.contains("text")
                || var_name.contains("foreground")
                || var_name.contains("fg")
            {
                "color"
            } else if var_name.contains("border") || var_name.contains("accent") {
                "border-color"
            } else {
                "color"
            };
            out.push(CssDecl {
                property: property.to_string(),
                value,
            });
        }
    }
}

/// Extract Tailwind arbitrary color values from class strings.
/// e.g., `bg-[#1a1a2e]`, `text-[#e94560]`, `border-[rgb(255,0,0)]`
static TW_COLOR: Lazy<Regex> =
    static_regex!(r"(?:bg|text|border|ring|outline|shadow|accent|fill|stroke)-\[([^\]]+)\]");

fn parse_tailwind_colors(class: &str, out: &mut Vec<CssDecl>) {
    for cap in TW_COLOR.captures_iter(class) {
        let value = &cap[1];
        if HEX_COLOR.is_match(value)
            || RGB_COLOR.is_match(value)
            || RGBA_COLOR.is_match(value)
            || HSL_COLOR.is_match(value)
        {
            // Classify by prefix
            let Some(full) = cap.get(0).map(|m| m.as_str()) else {
                continue;
            };
            let property = if full.starts_with("bg-") {
                "background-color"
            } else if full.starts_with("text-") {
                "color"
            } else if full.starts_with("border-") {
                "border-color"
            } else {
                "color"
            };
            out.push(CssDecl {
                property: property.to_string(),
                value: value.to_string(),
            });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hex_colors() {
        let html = r#"<html><head><style>
            .header { background-color: #3498db; }
            .text { color: #2c3e50; }
            .border { border-color: #e74c3c; }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        assert!(!brand.colors.is_empty(), "should extract colors");

        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#3498DB"), "should find header bg color");
        assert!(hexes.contains(&"#2C3E50"), "should find text color");
        assert!(hexes.contains(&"#E74C3C"), "should find border color");

        // Verify usage classification
        let bg = brand.colors.iter().find(|c| c.hex == "#3498DB").unwrap();
        assert_eq!(bg.usage, ColorUsage::Background);

        let text = brand.colors.iter().find(|c| c.hex == "#2C3E50").unwrap();
        assert_eq!(text.usage, ColorUsage::Text);

        let accent = brand.colors.iter().find(|c| c.hex == "#E74C3C").unwrap();
        assert_eq!(accent.usage, ColorUsage::Accent);
    }

    #[test]
    fn test_short_hex_expansion() {
        let html = r#"<html><head><style>
            .x { color: #f00; }
            .y { background-color: #0af; }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#FF0000"), "#f00 should expand to #FF0000");
        assert!(hexes.contains(&"#00AAFF"), "#0af should expand to #00AAFF");
    }

    #[test]
    fn test_rgb_colors() {
        let html = r#"<html><head><style>
            .btn { background-color: rgb(52, 152, 219); }
            .link { color: rgba(231, 76, 60, 0.8); }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#3498DB"), "rgb(52,152,219) -> #3498DB");
        assert!(hexes.contains(&"#E74C3C"), "rgba(231,76,60,0.8) -> #E74C3C");
    }

    #[test]
    fn test_hsl_colors() {
        let html = r#"<html><head><style>
            .x { color: hsl(0, 100%, 50%); }
            .y { background-color: hsla(240, 100%, 50%, 0.5); }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#FF0000"), "hsl(0,100%,50%) -> #FF0000");
        assert!(hexes.contains(&"#0000FF"), "hsla(240,100%,50%) -> #0000FF");
    }

    #[test]
    fn test_boring_colors_filtered() {
        let html = r#"<html><head><style>
            body { background-color: #ffffff; color: #000000; }
            .gray { color: #cccccc; }
            .brand { color: #3498db; }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(!hexes.contains(&"#FFFFFF"), "white should be filtered");
        assert!(!hexes.contains(&"#000000"), "black should be filtered");
        assert!(
            !hexes.contains(&"#CCCCCC"),
            "common gray should be filtered"
        );
        assert!(hexes.contains(&"#3498DB"), "brand color should survive");
    }

    #[test]
    fn test_google_oauth_palette_does_not_overwhelm_non_google_brand() {
        let html = r#"<html><head>
            <meta property="og:site_name" content="Claude">
            <style>
                .google-button { color: #1A73E8; background: #4285F4; border-color: #5F6368; }
                .google-icon { color: #202124; background: #E8EAED; }
                :root { --brand-accent: #D97757; --brand-text: #DC6038; }
            </style>
        </head><body></body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(!hexes.contains(&"#1A73E8"));
        assert!(!hexes.contains(&"#4285F4"));
        assert!(hexes.contains(&"#D97757"));
        assert!(hexes.contains(&"#DC6038"));
    }

    #[test]
    fn test_font_extraction() {
        let html = r#"<html><head><style>
            body { font-family: "Inter", "Helvetica Neue", sans-serif; }
            code { font-family: 'Fira Code', monospace; }
            h1 { font-family: Inter, sans-serif; }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        assert!(
            brand.fonts.contains(&"Inter".to_string()),
            "should find Inter"
        );
        assert!(
            brand.fonts.contains(&"Helvetica Neue".to_string()),
            "should find Helvetica Neue"
        );
        assert!(
            brand.fonts.contains(&"Fira Code".to_string()),
            "should find Fira Code"
        );
        // Generic families should be excluded
        assert!(!brand.fonts.contains(&"sans-serif".to_string()));
        assert!(!brand.fonts.contains(&"monospace".to_string()));
    }

    #[test]
    fn test_font_ordering_by_frequency() {
        let html = r#"<html><head><style>
            body { font-family: "Inter", sans-serif; }
            p { font-family: "Inter", sans-serif; }
            h1 { font-family: "Inter", sans-serif; }
            code { font-family: "Fira Code", monospace; }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        assert!(!brand.fonts.is_empty());
        assert_eq!(
            brand.fonts[0], "Inter",
            "most frequent font should be first"
        );
    }

    #[test]
    fn test_font_shorthand_is_normalized_and_noise_filtered() {
        let html = r#"<html><head><style>
            body { font: 500 12px "Roboto", Arial, sans-serif; }
            h1 { font: 1.21em/1.2 KaTeX_Main; }
            .hash { font-family: "9d9927955a95a20d s", "OpenAI Sans", sans-serif; }
            .bad { font-family: "Noto Color Emoji\")", "Segoe UI Emoji"; }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        assert!(brand.fonts.contains(&"Roboto".to_string()));
        assert!(brand.fonts.contains(&"OpenAI Sans".to_string()));
        assert!(!brand.fonts.iter().any(|f| f.contains("12px")));
        assert!(!brand.fonts.iter().any(|f| f.contains("KaTeX")));
        assert!(!brand.fonts.iter().any(|f| f.contains("Emoji")));
        assert!(!brand.fonts.iter().any(|f| f.contains("9d9927955a95a20d")));
    }

    #[test]
    fn test_logo_by_class() {
        let html = r#"<html><body>
            <header>
                <img class="site-logo" src="/images/logo.png" alt="Company">
                <img src="/images/banner.jpg" alt="Banner">
            </header>
        </body></html>"#;

        let brand = extract_brand(html, Some("https://example.com"));
        assert_eq!(
            brand.logo_url.as_deref(),
            Some("https://example.com/images/logo.png")
        );
    }

    #[test]
    fn test_logo_by_id() {
        let html = r#"<html><body>
            <header>
                <img id="main-logo" src="/logo.svg" alt="Brand">
            </header>
        </body></html>"#;

        let brand = extract_brand(html, Some("https://example.com"));
        assert_eq!(
            brand.logo_url.as_deref(),
            Some("https://example.com/logo.svg")
        );
    }

    #[test]
    fn test_logo_by_alt() {
        let html = r#"<html><body>
            <header>
                <img src="/brand-logo.png" alt="Acme Corp Logo">
            </header>
        </body></html>"#;

        let brand = extract_brand(html, Some("https://acme.com"));
        assert_eq!(
            brand.logo_url.as_deref(),
            Some("https://acme.com/brand-logo.png")
        );
    }

    #[test]
    fn inline_svg_home_logo_becomes_data_uri() {
        let html = r##"<html><body><header><nav>
            <a href="/it" aria-label="Pagina iniziale"><svg viewBox="0 0 60 25" fill="#031323" aria-label="Logo Stripe"><path d="M0 0h60v25z"/></svg></a>
            </nav></header>
            <main><a href="/customers/x"><svg viewBox="0 0 9 9" aria-label="Customer logo"></svg></a></main>
        </body></html>"##;
        let brand = extract_brand(html, Some("https://stripe.com/it"));
        let logo = brand.logo_url.expect("inline svg logo");
        assert!(logo.starts_with("data:image/svg+xml,%3Csvg"), "{logo}");
        assert!(
            logo.contains("xmlns") && logo.contains("Logo%20Stripe"),
            "{logo}"
        );
        assert!(brand.logos.iter().any(|l| l.kind == "svg" && l.url == logo));
    }

    #[test]
    fn inline_svg_outside_chrome_needs_home_link() {
        let html = r#"<main><a href="/customers/x"><svg viewBox="0 0 9 9" aria-label="Acme logo"></svg></a>
            <a href="https://twitter.com/"><svg viewBox="0 0 9 9"></svg></a></main>"#;
        let brand = extract_brand(html, Some("https://example.com"));
        assert_eq!(brand.logo_url, None);
        assert!(brand.logos.is_empty());
    }

    #[test]
    fn inline_svg_section_links_are_not_home() {
        for (href, home) in [
            ("/", true),
            ("/it", true),
            ("/en-ca/", true),
            ("https://example.com", true),
            ("/blog", false),
            ("/shop", false),
            ("https://other.com/", false),
        ] {
            let html =
                format!(r#"<main><a href="{href}"><svg viewBox="0 0 9 9"></svg></a></main>"#);
            let brand = extract_brand(&html, Some("https://example.com/x"));
            assert_eq!(brand.logo_url.is_some(), home, "{href}");
        }
    }

    #[test]
    fn test_body_logo_grid_does_not_become_primary_brand_logo() {
        let html = r#"<html><body>
            <main>
                <section class="customers">
                    <img class="customer-logo" src="/logos/runway.svg" alt="Runway logo">
                    <img class="customer-logo" src="/logos/zapier.svg" alt="Zapier logo">
                </section>
            </main>
        </body></html>"#;

        let brand = extract_brand(html, Some("https://example.com"));
        assert_eq!(brand.logo_url, None);
        assert!(brand.logos.is_empty());
    }

    #[test]
    fn test_header_logo_is_still_primary_logo() {
        let html = r#"<html><body>
            <header>
                <img class="brand-logo" src="/logo.svg" alt="Acme logo">
            </header>
            <main>
                <img class="customer-logo" src="/logos/customer.svg" alt="Customer logo">
            </main>
        </body></html>"#;

        let brand = extract_brand(html, Some("https://example.com"));
        assert_eq!(
            brand.logo_url.as_deref(),
            Some("https://example.com/logo.svg")
        );
        assert_eq!(brand.logos.len(), 1);
        assert_eq!(brand.logos[0].url, "https://example.com/logo.svg");
    }

    #[test]
    fn test_favicon() {
        let html = r#"<html><head>
            <link rel="icon" href="/favicon.ico">
        </head><body></body></html>"#;

        let brand = extract_brand(html, Some("https://example.com"));
        assert_eq!(
            brand.favicon_url.as_deref(),
            Some("https://example.com/favicon.ico")
        );
    }

    #[test]
    fn test_favicon_shortcut_icon() {
        let html = r#"<html><head>
            <link rel="shortcut icon" href="/img/fav.png">
        </head><body></body></html>"#;

        let brand = extract_brand(html, Some("https://example.com"));
        assert_eq!(
            brand.favicon_url.as_deref(),
            Some("https://example.com/img/fav.png")
        );
    }

    #[test]
    fn test_full_brand() {
        let html = r#"
        <html>
        <head>
            <link rel="icon" href="/favicon.ico">
            <style>
                body {
                    font-family: "Roboto", "Open Sans", sans-serif;
                    background-color: #f5f5f5;
                    color: #2d3436;
                }
                .header { background-color: #6c5ce7; }
                .btn-primary { background-color: #6c5ce7; color: #ffeaa7; }
                .btn-secondary { background-color: #00b894; }
                a { color: #0984e3; }
                .border { border-color: #dfe6e9; }
                code { font-family: "JetBrains Mono", monospace; }
            </style>
        </head>
        <body>
            <header class="header">
                <a href="/"><img class="logo" src="/images/logo.svg" alt="Brand"></a>
                <nav>
                    <a href="/about">About</a>
                </nav>
            </header>
            <main>
                <h1>Welcome</h1>
                <p>Hello world</p>
            </main>
        </body>
        </html>"#;

        let brand = extract_brand(html, Some("https://example.com"));

        // Colors
        assert!(!brand.colors.is_empty(), "should extract colors");
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#6C5CE7"), "should find primary purple");
        assert!(hexes.contains(&"#0984E3"), "should find link blue");
        assert!(hexes.contains(&"#00B894"), "should find secondary green");
        // #f5f5f5 is a boring gray, should be filtered
        assert!(
            !hexes.contains(&"#F5F5F5"),
            "boring gray should be filtered"
        );

        // Fonts
        assert!(brand.fonts.contains(&"Roboto".to_string()));
        assert!(brand.fonts.contains(&"Open Sans".to_string()));
        assert!(brand.fonts.contains(&"JetBrains Mono".to_string()));
        assert!(!brand.fonts.contains(&"sans-serif".to_string()));
        assert!(!brand.fonts.contains(&"monospace".to_string()));

        // Logo
        assert_eq!(
            brand.logo_url.as_deref(),
            Some("https://example.com/images/logo.svg")
        );

        // Favicon
        assert_eq!(
            brand.favicon_url.as_deref(),
            Some("https://example.com/favicon.ico")
        );
    }

    #[test]
    fn test_inline_styles() {
        let html = r#"<html><body>
            <div style="background-color: #e74c3c; color: #ecf0f1;">Content</div>
            <span style="font-family: 'Poppins', sans-serif;">Text</span>
        </body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#E74C3C"), "should find inline bg color");
        assert!(hexes.contains(&"#ECF0F1"), "should find inline text color");
        assert!(brand.fonts.contains(&"Poppins".to_string()));
    }

    #[test]
    fn test_no_logo_or_favicon() {
        let html = r#"<html><head></head><body><p>Simple page</p></body></html>"#;
        let brand = extract_brand(html, None);
        assert!(brand.logo_url.is_none());
        assert!(brand.favicon_url.is_none());
    }

    #[test]
    fn test_empty_html() {
        let brand = extract_brand("", None);
        assert!(brand.colors.is_empty());
        assert!(brand.fonts.is_empty());
        assert!(brand.logo_url.is_none());
        assert!(brand.favicon_url.is_none());
    }

    #[test]
    fn test_css_custom_properties() {
        let html = r#"<html><head><style>
            :root {
                --primary: #3b82f6;
                --bg-dark: rgb(15, 23, 42);
                --accent: hsl(340, 82%, 52%);
                --spacing: 1rem; /* not a color */
            }
        </style></head><body></body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#3B82F6"), "should find --primary");
        assert!(hexes.contains(&"#0F172A"), "should find --bg-dark");
        assert!(
            brand.colors.len() >= 3,
            "should find at least 3 colors from vars"
        );
    }

    #[test]
    fn test_tailwind_arbitrary_colors() {
        let html = r#"<html><body>
            <div class="bg-[#1a1a2e] text-[#e94560]">Content</div>
            <span class="border-[rgb(255,107,107)]">Border</span>
        </body></html>"#;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#1A1A2E"), "should find bg-[#1a1a2e]");
        assert!(hexes.contains(&"#E94560"), "should find text-[#e94560]");
        assert!(
            hexes.contains(&"#FF6B6B"),
            "should find border-[rgb(255,107,107)]"
        );
    }

    #[test]
    fn test_theme_color_meta() {
        let html = r##"<html><head>
            <meta name="theme-color" content="#6366f1">
        </head><body></body></html>"##;

        let brand = extract_brand(html, None);
        let hexes: Vec<&str> = brand.colors.iter().map(|c| c.hex.as_str()).collect();
        assert!(hexes.contains(&"#6366F1"), "should find theme-color");
    }

    #[test]
    fn test_google_fonts_url() {
        let html = r#"<html><head>
            <link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Inter:wght@400;700&family=Roboto+Mono:wght@400">
        </head><body></body></html>"#;

        let brand = extract_brand(html, None);
        assert!(
            brand.fonts.contains(&"Inter".to_string()),
            "should find Inter from Google Fonts URL"
        );
        assert!(
            brand.fonts.contains(&"Roboto Mono".to_string()),
            "should find Roboto Mono from Google Fonts URL"
        );
    }

    #[test]
    fn test_font_preload() {
        let html = r#"<html><head>
            <link rel="preload" as="font" href="/fonts/Geist-Variable.woff2" crossorigin>
            <link rel="preload" as="font" href="/fonts/GeistMono-Regular.woff2" crossorigin>
        </head><body></body></html>"#;

        let brand = extract_brand(html, None);
        assert!(
            brand.fonts.iter().any(|f| f.contains("Geist")),
            "should find Geist from preload"
        );
    }

    #[test]
    fn test_extract_font_name_from_url() {
        assert_eq!(
            extract_font_name_from_url("/fonts/Inter-Variable.woff2"),
            Some("Inter".to_string())
        );
        assert_eq!(
            extract_font_name_from_url("/fonts/Geist-Regular.woff2"),
            Some("Geist".to_string())
        );
        assert_eq!(
            extract_font_name_from_url("/fonts/JetBrainsMono-Bold.woff2"),
            Some("JetBrainsMono".to_string())
        );
        assert_eq!(
            extract_font_name_from_url("/assets/Sohne-lxja1gkt.woff2"),
            Some("Sohne".into())
        );
        assert_eq!(
            extract_font_name_from_url("/assets/Source-Serif4.woff2"),
            Some("Source Serif4".into())
        );
    }

    #[test]
    fn test_google_fonts_from_url() {
        let fonts = extract_google_fonts_from_url(
            "https://fonts.googleapis.com/css2?family=Inter:wght@400;700&family=Roboto+Mono:wght@400",
        );
        assert!(fonts.contains(&"Inter".to_string()));
        assert!(fonts.contains(&"Roboto Mono".to_string()));
    }

    #[test]
    fn test_max_10_colors() {
        // Generate HTML with 15 distinct colors
        let colors: Vec<String> = (0..15)
            .map(|i| {
                format!(
                    ".c{i} {{ color: #{:02X}{:02X}{:02X}; }}",
                    10 + i * 15,
                    20 + i * 10,
                    30 + i * 5
                )
            })
            .collect();
        let html = format!(
            "<html><head><style>{}</style></head><body></body></html>",
            colors.join("\n")
        );

        let brand = extract_brand(&html, None);
        assert!(brand.colors.len() <= 10, "should cap at 10 colors");
    }

    #[test]
    fn test_find_logo_skips_header_img_without_src() {
        let html = r#"
            <html><body>
                <header>
                    <img class="lazy-avatar" data-src="/avatar.png" />
                    <img class="site-logo" src="/images/logo.svg" alt="Acme" />
                </header>
            </body></html>
        "#;
        let brand = extract_brand(html, Some("https://acme.example"));
        assert_eq!(
            brand.logo_url.as_deref(),
            Some("https://acme.example/images/logo.svg")
        );
    }

    #[test]
    fn fonts_decode_entity_escaped_style_blocks() {
        let html = r#"<html><head><style>body{font-family:&quot;Inter&quot;,sans-serif}h1{font-family:Source Sans\ 3}</style></head><body><h1>x</h1></body></html>"#;
        let brand = extract_brand(html, None);
        let mut fonts = brand.fonts.clone();
        fonts.sort();
        assert_eq!(
            fonts,
            vec!["Inter".to_string(), "Source Sans 3".to_string()]
        );
    }

    #[test]
    fn font_names_unescape_css_and_trim_stray_quotes() {
        use fonts::split_font_families;
        assert_eq!(
            split_font_families(r"Source Sans\ 3"),
            vec!["Source Sans 3"]
        );
        assert_eq!(
            split_font_families(r"S\f6hne, serif"),
            vec!["Söhne", "serif"]
        );
        assert_eq!(split_font_families(r"S\0000f6 hne"), vec!["Söhne"]);
        assert_eq!(split_font_families("\"Inter"), vec!["Inter"]);
        assert_eq!(split_font_families("'Inter\\'"), vec!["Inter"]);
    }

    #[test]
    fn font_names_reject_entity_and_url_fragments() {
        use fonts::is_junk_font_name;
        for junk in [
            "&quot",
            "&#x27",
            "css2?family=inter",
            "700&subset=latin",
            "lato%3a400",
            "font-family: inter",
            "inter' sans",
            "a{b}",
        ] {
            assert!(is_junk_font_name(junk), "{junk} should be junk");
        }
        assert!(!is_junk_font_name("source sans 3"));
        assert!(!is_junk_font_name("söhne"));
    }

    #[test]
    fn google_fonts_url_decodes_percent_encoded_families() {
        let fonts = extract_google_fonts_from_url(
            "https://fonts.googleapis.com/css?family=Lato%3A400%2C700&subset=latin",
        );
        assert_eq!(fonts, vec!["Lato".to_string()]);
    }
}

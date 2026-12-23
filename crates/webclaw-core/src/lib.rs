//! webclaw-core: Pure HTML content extraction engine for LLMs.
//!
//! Takes raw HTML + optional URL, returns structured content
//! (metadata, markdown, plain text, links, images, code blocks).
//! Zero network dependencies — WASM-compatible by design.
#![cfg_attr(
    not(test),
    deny(clippy::exit, clippy::panic, clippy::unwrap_used, clippy::expect_used)
)]

#[macro_use]
mod macros;

pub mod brand;
pub mod cancel;
pub mod chunk;
pub mod citations;
pub(crate) mod data_island;
pub mod diff;
pub mod domain;
pub mod endpoints;
pub mod error;
pub mod extractor;
pub mod find;
pub mod focus;
#[cfg(all(feature = "quickjs", not(target_arch = "wasm32")))]
pub mod js_eval;
pub mod llm;
pub mod markdown;
pub mod metadata;
pub(crate) mod noise;
pub mod quality;
pub mod reddit;
pub mod select;
pub mod structured_data;
pub mod tables;
pub(crate) mod text;
pub mod types;
pub mod xpath;
pub mod youtube;

pub use brand::BrandIdentity;
pub use cancel::CancelToken;
pub use chunk::{Chunk, chunk};
pub use citations::{to_citations, to_citations_after};
pub use data_island::has_embedded_data_island;
pub use diff::{ChangeStatus, ContentDiff, MetadataChange};
pub use domain::DomainType;
pub use error::ExtractError;
pub use find::{
    FindError, FindExample, FoundElement, SimilarSet, TextMatch, find_similar, find_text,
};
pub use focus::{PageWords, Question, Relevance, focus, focus_extraction};
pub use llm::to_llm_text;
pub use quality::is_consent_wall;
pub use select::{SelectError, select, select_records};
pub use tables::{Table, tables};
pub use types::{
    CodeBlock, Content, DomainData, ExtractionOptions, ExtractionResult, Image, Link, Metadata,
};
pub use xpath::{select_xpath, select_xpath_records};

use std::sync::atomic::{AtomicBool, Ordering};

use scraper::Html;
use url::Url;

static INLINE_JS_ENABLED: AtomicBool = AtomicBool::new(true);

/// Enable or disable inline QuickJS evaluation during HTML extraction.
///
/// Enabled by default when the `quickjs` feature is compiled in; server builds
/// should disable it unless operators explicitly opt in.
pub fn set_inline_js_enabled(enabled: bool) {
    INLINE_JS_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Returns whether inline QuickJS evaluation is active for this process.
pub fn inline_js_enabled() -> bool {
    cfg!(all(feature = "quickjs", not(target_arch = "wasm32")))
        && INLINE_JS_ENABLED.load(Ordering::Relaxed)
}

/// Extract structured content from raw HTML.
///
/// `html` — raw HTML string to parse
/// `url`  — optional source URL, used for resolving relative links and domain detection
pub fn extract(html: &str, url: Option<&str>) -> Result<ExtractionResult, ExtractError> {
    extract_with_options(html, url, &ExtractionOptions::default())
}

/// Extract structured content from raw HTML with configurable options.
///
/// `html`    — raw HTML string to parse
/// `url`     — optional source URL, used for resolving relative links and domain detection
/// `options` — controls include/exclude selectors, main content mode, and raw HTML output
///
/// On native targets, spawns extraction on a thread with an 8 MB stack to
/// handle deeply nested HTML (e.g., Express.co.uk live blogs) without
/// overflowing the default 1-2 MB main-thread stack on Windows.
///
/// On `wasm32`, threads are unavailable (`std::thread::spawn` panics at
/// runtime), so extraction runs inline on the caller's stack.
#[cfg(windows)]
pub fn extract_with_options(
    html: &str,
    url: Option<&str>,
    options: &ExtractionOptions,
) -> Result<ExtractionResult, ExtractError> {
    // The default main-thread stack on Windows is 1 MB, which can overflow
    // on deeply nested pages. Use a scoped 8 MB worker thread that borrows
    // `html` without cloning it.
    const STACK_SIZE: usize = 8 * 1024 * 1024; // 8 MB

    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK_SIZE)
            .spawn_scoped(scope, || extract_with_options_inner(html, url, options))
            .map_err(|_| ExtractError::NoContent)?
            .join()
            .unwrap_or(Err(ExtractError::NoContent))
    })
}

/// Unix (8 MB default stack) and WASM (no threads) run extraction directly on
/// the caller's stack with zero thread-spawn or clone overhead.
#[cfg(not(windows))]
pub fn extract_with_options(
    html: &str,
    url: Option<&str>,
    options: &ExtractionOptions,
) -> Result<ExtractionResult, ExtractError> {
    extract_with_options_inner(html, url, options)
}

fn extract_with_options_inner(
    html: &str,
    url: Option<&str>,
    options: &ExtractionOptions,
) -> Result<ExtractionResult, ExtractError> {
    let _scope = cancel::enter(options.cancel.clone());
    if cancel::requested() {
        return Err(ExtractError::Cancelled);
    }
    let result = extract_uncancelled(html, url, options);
    if cancel::requested() {
        return Err(ExtractError::Cancelled);
    }
    result
}

fn extract_uncancelled(
    html: &str,
    url: Option<&str>,
    options: &ExtractionOptions,
) -> Result<ExtractionResult, ExtractError> {
    if html.is_empty() {
        return Err(ExtractError::NoContent);
    }

    let has_selectors =
        !options.include_selectors.is_empty() || !options.exclude_selectors.is_empty();

    if let Some(u) = url
        && reddit::is_reddit_url(u)
    {
        if let Some(result) = reddit::try_extract(html, u) {
            return Ok(result);
        }
        if u.contains("/comments/") {
            return Err(ExtractError::NoContent);
        }
    }

    if let Some(u) = url
        && !has_selectors
        && !options.only_main_content
        && youtube::is_youtube_url(u)
        && let Some(yt_md) = youtube::try_extract(html)
    {
        let doc = cancel::parse_document(html);
        let mut meta = metadata::extract(&doc, url);
        meta.word_count = extractor::word_count(&yt_md);

        let plain_text = yt_md
            .lines()
            .filter(|l| !l.starts_with('#') && !l.starts_with("**"))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();

        let domain_data = Some(DomainData {
            domain_type: DomainType::Social,
        });

        let structured_data = structured_data::extract_json_ld(html);

        return Ok(ExtractionResult {
            metadata: meta,
            content: Content {
                markdown: yt_md,
                plain_text,
                links: Vec::new(),
                images: Vec::new(),
                code_blocks: Vec::new(),
                raw_html: None,
            },
            domain_data,
            structured_data,
        });
    }

    let base_url = url
        .map(|u| Url::parse(u).map_err(|_| ExtractError::InvalidUrl(u.to_string())))
        .transpose()?;

    let mut doc = cancel::parse_document(html);
    noise::strip_hidden(&mut doc);

    let mut meta = metadata::extract(&doc, url);

    let mut content = extractor::extract_content(&doc, base_url.as_ref(), options);
    let pt_wc = extractor::word_count(&content.plain_text);
    let md_wc = extractor::word_count(&content.markdown);
    meta.word_count = pt_wc.max(md_wc);

    let scoped = !options.include_selectors.is_empty()
        || (options.only_main_content && extractor::has_main_content(&doc));

    if meta.word_count < 200 && !scoped {
        let body_opts = ExtractionOptions {
            include_selectors: vec!["body".to_string()],
            exclude_selectors: options.exclude_selectors.clone(),
            only_main_content: false,
            include_raw_html: false,
            cancel: options.cancel.clone(),
        };
        let body_content = extractor::extract_content(&doc, base_url.as_ref(), &body_opts);
        let body_wc = extractor::word_count(&body_content.plain_text)
            .max(extractor::word_count(&body_content.markdown));
        if body_wc > meta.word_count * 2 && body_wc > 50 {
            content = body_content;
            meta.word_count = body_wc;
        }
    }

    // Parse embedded structured data once and share it with `data_island` so
    // large __NEXT_DATA__ / __NUXT_DATA__ / JSON-LD blobs are never parsed twice.
    let mut structured_data = structured_data::extract_json_ld(html);
    structured_data.extend(structured_data::extract_next_data(html));
    structured_data.extend(structured_data::extract_nuxt_data(html));
    structured_data.extend(structured_data::extract_remix_context(html));
    structured_data.extend(structured_data::extract_inline_state(html));
    structured_data.extend(structured_data::extract_sveltekit(html));
    structured_data.extend(structured_data::extract_data_page(&doc));
    structured_data.extend(structured_data::extract_product_meta(&doc));
    structured_data.extend(structured_data::extract_magento_gallery(&doc));

    if !scoped
        && !has_selectors
        && let Some(island_md) = data_island::try_extract_with_structured(
            &doc,
            html,
            meta.word_count,
            &content.markdown,
            &structured_data,
        )
    {
        if !content.markdown.is_empty() {
            content.markdown.push_str("\n\n");
        }
        content.markdown.push_str(&island_md);
        meta.word_count = extractor::word_count(&content.markdown);
    }

    #[cfg(all(feature = "quickjs", not(target_arch = "wasm32")))]
    if !scoped
        && !has_selectors
        && meta.word_count < data_island::SPARSE_THRESHOLD
        && inline_js_enabled()
        && js_eval::has_js_candidate_data(html)
    {
        let blobs = js_eval::extract_js_data_from_doc(&doc);
        if !blobs.is_empty() {
            let js_text = js_eval::extract_readable_text(&blobs);
            if !js_text.is_empty() {
                let existing_lower = content.markdown.to_lowercase();
                let fresh: Vec<&str> = js_text
                    .split("\n\n")
                    .filter(|p| {
                        let t = p.trim();
                        !t.is_empty()
                            && t != "## Additional Content"
                            && !existing_lower.contains(&t.to_lowercase())
                    })
                    .collect();
                if !fresh.is_empty() {
                    if !content.markdown.is_empty() {
                        content.markdown.push_str("\n\n");
                    }
                    content.markdown.push_str("## Additional Content\n\n");
                    content.markdown.push_str(&fresh.join("\n\n"));
                    meta.word_count = extractor::word_count(&content.markdown);
                }
            }
        }
    }

    if !scoped && !has_selectors && !extractor::has_main_content(&doc) && meta.word_count < 20 {
        let mut recovered = Vec::new();
        static MINIMAL_FALLBACK_SEL: std::sync::LazyLock<scraper::Selector> =
            static_selector!("header h1, header p, footer p");
        for el in doc.select(&MINIMAL_FALLBACK_SEL) {
            if noise::is_consent(el)
                || el
                    .ancestors()
                    .filter_map(scraper::ElementRef::wrap)
                    .any(noise::is_consent)
            {
                continue;
            }
            let text = el
                .text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let wc = extractor::word_count(&text);
            if (2..=40).contains(&wc)
                && !content.markdown.contains(&text)
                && !recovered.contains(&text)
            {
                recovered.push(text);
            }
            if recovered.len() >= 5 {
                break;
            }
        }
        if !recovered.is_empty() {
            if !content.markdown.is_empty() {
                content.markdown.push_str("\n\n");
            }
            content.markdown.push_str(&recovered.join("\n\n"));
            meta.word_count = extractor::word_count(&content.markdown);
        }
    }

    if !scoped
        && !has_selectors
        && !content.markdown.is_empty()
        && let Some(ref title) = meta.title
        && should_prepend_title_heading(title, &content.markdown)
    {
        let clean_title = escape_heading_title(title);
        content.markdown = format!("# {clean_title}\n\n{}", content.markdown);
        meta.word_count = extractor::word_count(&content.markdown);
    }

    content.plain_text = markdown::strip_markdown(&content.markdown);

    let domain_type = domain::detect(url, html);
    let domain_data = Some(DomainData { domain_type });

    Ok(ExtractionResult {
        metadata: meta,
        content,
        domain_data,
        structured_data,
    })
}

/// Every link a reader can follow on the page, for crawlers: `<a href>` and
/// image-map `<area href>` targets resolved against `base_url`, http(s) only, fragments removed,
/// deduplicated, in document order. Links inside elements a browser does not
/// render (`hidden`, `display:none`, `<template>`) are left out.
pub fn page_links(html: &str, base_url: &str) -> Vec<String> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let mut doc = Html::parse_document(html);
    noise::strip_hidden(&mut doc);
    let mut seen = std::collections::HashSet::new();
    doc.select(&ANCHORS)
        .filter_map(|a| a.value().attr("href"))
        .filter_map(|href| base.join(href.trim()).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .filter_map(|mut u| {
            u.set_fragment(None);
            let link = u.to_string();
            seen.insert(link.clone()).then_some(link)
        })
        .collect()
}

static ANCHORS: std::sync::LazyLock<scraper::Selector> = static_selector!("a[href], area[href]");

/// A link on a page with the words a reader sees on and around it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Anchor {
    /// Absolute target without its fragment.
    pub href: String,
    /// The link text.
    pub text: String,
    /// The start of the paragraph, list item, table cell or heading that
    /// holds the link.
    pub context: String,
}

const ANCHOR_CONTEXT_CHARS: usize = 300;
const ANCHOR_CONTEXT_LINKS: usize = 10_000;

/// The links [`page_links`] would take, each with its text and surrounding
/// words: one entry per distinct target, text and context, so a target
/// linked from several places can come more than once. Past the first
/// 10,000 links of a page, each new target comes once, without text or
/// context.
pub fn page_anchors(html: &str, base_url: &str) -> Vec<Anchor> {
    const BLOCKS: &[&str] = &[
        "p",
        "li",
        "td",
        "th",
        "dd",
        "dt",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "blockquote",
        "figcaption",
        "caption",
        "summary",
    ];
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let mut doc = Html::parse_document(html);
    noise::strip_hidden(&mut doc);
    let mut anchors = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut targets = std::collections::HashSet::new();
    let mut contexts: std::collections::HashMap<ego_tree::NodeId, String> =
        std::collections::HashMap::new();
    for (n, a) in doc.select(&ANCHORS).enumerate() {
        let Some(mut url) = a
            .value()
            .attr("href")
            .and_then(|href| base.join(href.trim()).ok())
        else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        url.set_fragment(None);
        let href = url.to_string();
        if n >= ANCHOR_CONTEXT_LINKS {
            if targets.insert(href.clone()) {
                anchors.push(Anchor {
                    href,
                    ..Default::default()
                });
            }
            continue;
        }
        targets.insert(href.clone());
        let anchor = Anchor {
            href,
            text: match a.value().name() {
                "area" => squash(a.value().attr("alt").into_iter()),
                _ => squash(a.text()),
            },
            context: a
                .ancestors()
                .filter_map(scraper::ElementRef::wrap)
                .find(|e| BLOCKS.contains(&e.value().name()))
                .map(|e| {
                    contexts
                        .entry(e.id())
                        .or_insert_with(|| {
                            let mut words = String::new();
                            block_words(*e, &mut words);
                            words.trim_end().to_string()
                        })
                        .clone()
                })
                .unwrap_or_default(),
        };
        if seen.insert(anchor.clone()) {
            anchors.push(anchor);
        }
    }
    anchors
}

fn block_words(node: ego_tree::NodeRef<'_, scraper::Node>, out: &mut String) {
    let mut stack = vec![node.children()];
    while let Some(children) = stack.last_mut() {
        let Some(child) = children.next() else {
            stack.pop();
            continue;
        };
        if out.len() >= ANCHOR_CONTEXT_CHARS {
            return;
        }
        match child.value() {
            scraper::Node::Text(text) => push_words(out, text),
            scraper::Node::Element(e) if matches!(e.name(), "ul" | "ol" | "dl" | "table") => {}
            _ => stack.push(child.children()),
        }
    }
}

fn squash<'a>(text: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for piece in text {
        push_words(&mut out, piece);
    }
    out.trim_end().to_string()
}

fn push_words(out: &mut String, text: &str) {
    if text.starts_with(char::is_whitespace) && !out.is_empty() && !out.ends_with(' ') {
        out.push(' ');
    }
    for (i, word) in text.split_whitespace().enumerate() {
        if out.len() >= ANCHOR_CONTEXT_CHARS {
            return;
        }
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    if text.ends_with(char::is_whitespace) && !out.is_empty() && !out.ends_with(' ') {
        out.push(' ');
    }
}

/// Decide whether `<title>` should be prepended as `# Title` when the extracted
/// body has no top-level H1 heading (e.g. table-based sites like Hacker News or
/// pages whose only title lives in `<title>` / a stripped top bar).
fn escape_heading_title(title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut escaped = String::with_capacity(collapsed.len());
    for ch in collapsed.chars() {
        if matches!(ch, '\\' | '#' | '[' | ']' | '<' | '>') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn should_prepend_title_heading(title: &str, markdown: &str) -> bool {
    let clean: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.len() < 2 || clean.len() > 160 {
        return false;
    }
    let lower = clean.to_lowercase();
    if matches!(
        lower.as_str(),
        "untitled"
            | "loading"
            | "loading..."
            | "just a moment..."
            | "attention required!"
            | "access denied"
            | "404"
            | "404 not found"
            | "not found"
            | "error"
            | "home"
            | "index"
    ) {
        return false;
    }
    if markdown.lines().any(|line| line.starts_with("# ")) {
        return false;
    }
    let lead_end = markdown
        .char_indices()
        .nth(300)
        .map_or(markdown.len(), |(idx, _)| idx);
    !markdown[..lead_end].to_lowercase().contains(&lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deeply_nested_anchor_context_does_not_overflow_the_stack() {
        let html = format!("<p>{}<a href=\"/x\">x</a></p>", "<span>".repeat(200_000));
        assert_eq!(page_anchors(&html, "https://e.com/").len(), 1);
    }

    #[test]
    fn page_links_takes_every_visible_anchor() {
        let html = r##"<html><body><nav><a href="/login">Log in</a></nav>
            <main><a href="docs/intro#top">Intro</a><a href="/login">Again</a>
            <a href="mailto:a@b.c">Mail</a><a href="javascript:void(0)">JS</a>
            <a href="https://other.test/x">Other</a></main>
            <div style="display:none"><a href="/trap">Trap</a></div></body></html>"##;
        assert_eq!(
            page_links(html, "https://example.com/start/"),
            vec![
                "https://example.com/login",
                "https://example.com/start/docs/intro",
                "https://other.test/x",
            ]
        );
    }

    #[test]
    fn image_map_areas_are_links() {
        let html = "<map name=nav><area shape=rect coords='0,0,9,9' href='books.html' alt='Books'>\
            <area shape=default nohref></map><img usemap='#nav' src=nav.gif>\
            <a href='/faq.html'>FAQ</a>";
        assert_eq!(
            page_links(html, "https://example.com/"),
            [
                "https://example.com/books.html",
                "https://example.com/faq.html"
            ]
        );
        assert_eq!(
            page_anchors(html, "https://example.com/")[0],
            Anchor {
                href: "https://example.com/books.html".into(),
                text: "Books".into(),
                context: String::new(),
            }
        );
    }

    #[test]
    fn page_anchors_carry_text_and_the_block_around_each_link() {
        let html = r##"<html><body><nav><ul><li><a href="/tutorial/">Tutorial</a></li></ul></nav>
            <main><p>Sorting is covered in the <a href="/howto/sorting.html#key">sorting guide</a>.</p>
            <p>See also <a href="/tutorial/">the tutorial</a>.</p></main></body></html>"##;
        let anchors = page_anchors(html, "https://example.com/");
        let seen: Vec<(&str, &str, &str)> = anchors
            .iter()
            .map(|a| (a.href.as_str(), a.text.as_str(), a.context.as_str()))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("https://example.com/tutorial/", "Tutorial", "Tutorial"),
                (
                    "https://example.com/howto/sorting.html",
                    "sorting guide",
                    "Sorting is covered in the sorting guide."
                ),
                (
                    "https://example.com/tutorial/",
                    "the tutorial",
                    "See also the tutorial."
                ),
            ]
        );
    }

    #[test]
    fn repeated_identical_links_come_once() {
        let html = format!("<p>{}</p>", "<a href='/x'>x</a>".repeat(20_000));
        assert_eq!(page_anchors(&html, "https://example.com/").len(), 1);
    }

    #[test]
    fn links_past_the_cap_keep_their_target_without_context() {
        let links: String = (0..ANCHOR_CONTEXT_LINKS + 5)
            .map(|k| format!("<li><a href='/p{k}'>Page {k}</a></li>"))
            .collect();
        let anchors = page_anchors(&format!("<ul>{links}</ul>"), "https://example.com/");
        assert_eq!(anchors.len(), ANCHOR_CONTEXT_LINKS + 5);
        assert_eq!(anchors[0].context, "Page 0");
        let last = &anchors[ANCHOR_CONTEXT_LINKS + 4];
        assert_eq!(
            last.href,
            format!("https://example.com/p{}", ANCHOR_CONTEXT_LINKS + 4)
        );
        assert!(last.text.is_empty() && last.context.is_empty());
    }

    #[test]
    fn anchor_context_leaves_out_nested_lists() {
        let html = "<ul><li><a href='/howto/'>HOWTOs</a> for common tasks<ul><li><a href='/howto/sorting'>Sorting</a></li></ul></li></ul>";
        let anchors = page_anchors(html, "https://example.com/");
        assert_eq!(anchors[0].context, "HOWTOs for common tasks");
        assert_eq!(anchors[1].context, "Sorting");
    }

    #[test]
    fn anchor_context_stops_near_its_cap() {
        let long = "word ".repeat(400);
        let html = format!("<p><a href='/a'>A</a> {long}</p>");
        let anchors = page_anchors(&html, "https://example.com/");
        assert!(anchors[0].context.len() < ANCHOR_CONTEXT_CHARS + 10);
    }

    #[test]
    fn full_extraction_pipeline() {
        let html = r#"
        <html lang="en">
        <head>
            <title>Rust is Great</title>
            <meta name="description" content="An article about Rust">
            <meta name="author" content="Bob">
        </head>
        <body>
            <nav><a href="/">Home</a> | <a href="/about">About</a></nav>
            <article>
                <h1>Why Rust is Great</h1>
                <p>Rust gives you <strong>memory safety</strong> without a garbage collector.
                This is achieved through its <em>ownership system</em>.</p>
                <p>Here is an example:</p>
                <pre><code class="language-rust">fn main() {
    println!("Hello, world!");
}</code></pre>
                <p>Learn more at <a href="https://rust-lang.org">rust-lang.org</a>.</p>
            </article>
            <footer>Copyright 2025</footer>
        </body>
        </html>"#;

        let result = extract(html, Some("https://blog.example.com/rust")).unwrap();

        // Metadata
        assert_eq!(result.metadata.title.as_deref(), Some("Rust is Great"));
        assert_eq!(
            result.metadata.description.as_deref(),
            Some("An article about Rust")
        );
        assert_eq!(result.metadata.author.as_deref(), Some("Bob"));
        assert_eq!(result.metadata.language.as_deref(), Some("en"));
        assert!(result.metadata.word_count > 0);

        // Content
        assert!(result.content.markdown.contains("# Why Rust is Great"));
        assert!(result.content.markdown.contains("**memory safety**"));
        assert!(result.content.markdown.contains("```rust"));
        assert!(
            result
                .content
                .links
                .iter()
                .any(|l| l.href == "https://rust-lang.org")
        );
        assert!(!result.content.code_blocks.is_empty());

        // raw_html not populated by default
        assert!(result.content.raw_html.is_none());

        // Domain — blog.example.com has <article> tag
        let dd = result.domain_data.unwrap();
        assert_eq!(dd.domain_type, DomainType::Article);
    }

    #[test]
    fn invalid_url_returns_error() {
        let result = extract("<html></html>", Some("not a url"));
        assert!(matches!(result, Err(ExtractError::InvalidUrl(_))));
    }

    #[test]
    fn empty_html_returns_error() {
        let result = extract("", None);
        assert!(matches!(result, Err(ExtractError::NoContent)));
    }

    #[test]
    fn no_url_is_fine() {
        let result = extract("<html><body><p>Hello</p></body></html>", None);
        assert!(result.is_ok());
    }

    #[test]
    fn serializes_to_json() {
        let result = extract("<html><body><p>Test</p></body></html>", None).unwrap();
        let json = serde_json::to_string_pretty(&result).unwrap();
        assert!(json.contains("metadata"));
        assert!(json.contains("content"));
        // raw_html should be absent (skip_serializing_if)
        assert!(!json.contains("raw_html"));
    }

    #[test]
    fn youtube_extraction_produces_structured_markdown() {
        let html = r#"
        <html><head><title>Rust in 100 Seconds - YouTube</title></head>
        <body>
        <script>
        var ytInitialPlayerResponse = {"videoDetails":{"title":"Rust in 100 Seconds","author":"Fireship","viewCount":"5432100","shortDescription":"Learn Rust in 100 seconds. A mass of web developers are mass adopting Rust.","lengthSeconds":"120"},"microformat":{"playerMicroformatRenderer":{"uploadDate":"2023-01-15"}}};
        </script>
        </body></html>
        "#;

        let result = extract(html, Some("https://www.youtube.com/watch?v=5C_HPTJg5ek")).unwrap();

        assert!(result.content.markdown.contains("# Rust in 100 Seconds"));
        assert!(result.content.markdown.contains("**Channel:** Fireship"));
        assert!(result.content.markdown.contains("2:00"));
        assert!(
            result
                .content
                .markdown
                .contains("Learn Rust in 100 seconds")
        );

        // Should be detected as Social domain
        let dd = result.domain_data.unwrap();
        assert_eq!(dd.domain_type, DomainType::Social);
    }

    #[test]
    fn youtube_url_without_player_response_falls_through() {
        // If ytInitialPlayerResponse is missing, fall through to normal extraction
        let html = r#"<html><body><article><h1>Some YouTube Page</h1><p>Content here for testing.</p></article></body></html>"#;
        let result = extract(html, Some("https://www.youtube.com/watch?v=abc123")).unwrap();

        // Should still extract something via normal pipeline
        assert!(result.content.markdown.contains("Some YouTube Page"));
    }

    // --- ExtractionOptions tests ---

    #[test]
    fn test_exclude_selectors() {
        let html = r#"<html><body>
            <nav>Navigation stuff</nav>
            <article><h1>Title</h1><p>Real content here.</p></article>
            <footer>Footer stuff</footer>
        </body></html>"#;

        let options = ExtractionOptions {
            exclude_selectors: vec!["nav".into(), "footer".into()],
            ..Default::default()
        };
        let result = extract_with_options(html, None, &options).unwrap();

        assert!(result.content.markdown.contains("Real content"));
        assert!(
            !result.content.markdown.contains("Navigation stuff"),
            "nav should be excluded"
        );
        assert!(
            !result.content.markdown.contains("Footer stuff"),
            "footer should be excluded"
        );
    }

    #[test]
    fn test_include_selectors() {
        let html = r#"<html><body>
            <nav>Navigation stuff</nav>
            <article><h1>Title</h1><p>Real content here.</p></article>
            <div class="sidebar">Sidebar junk</div>
            <footer>Footer stuff</footer>
        </body></html>"#;

        let options = ExtractionOptions {
            include_selectors: vec!["article".into()],
            ..Default::default()
        };
        let result = extract_with_options(html, None, &options).unwrap();

        assert!(result.content.markdown.contains("Title"));
        assert!(result.content.markdown.contains("Real content"));
        assert!(
            !result.content.markdown.contains("Navigation stuff"),
            "nav should not be included"
        );
        assert!(
            !result.content.markdown.contains("Sidebar junk"),
            "sidebar should not be included"
        );
        assert!(
            !result.content.markdown.contains("Footer stuff"),
            "footer should not be included"
        );
    }

    #[test]
    fn test_include_and_exclude() {
        let html = r#"<html><body>
            <article>
                <h1>Title</h1>
                <p>Real content here.</p>
                <div class="sidebar">Sidebar inside article</div>
            </article>
            <footer>Footer stuff</footer>
        </body></html>"#;

        let options = ExtractionOptions {
            include_selectors: vec!["article".into()],
            exclude_selectors: vec![".sidebar".into()],
            ..Default::default()
        };
        let result = extract_with_options(html, None, &options).unwrap();

        assert!(result.content.markdown.contains("Title"));
        assert!(result.content.markdown.contains("Real content"));
        assert!(
            !result.content.markdown.contains("Sidebar inside article"),
            "sidebar inside article should be excluded"
        );
        assert!(
            !result.content.markdown.contains("Footer stuff"),
            "footer should not be included"
        );
    }

    #[test]
    fn test_only_main_content() {
        let html = r#"<html><body>
            <nav>Navigation</nav>
            <div class="hero"><h1>Big Hero</h1></div>
            <article><h2>Article Title</h2><p>Article content that is long enough to be real.</p></article>
            <div class="sidebar">Sidebar</div>
            <footer>Footer</footer>
        </body></html>"#;

        let options = ExtractionOptions {
            only_main_content: true,
            ..Default::default()
        };
        let result = extract_with_options(html, None, &options).unwrap();

        assert!(
            result.content.markdown.contains("Article Title"),
            "article content should be present"
        );
        assert!(
            result.content.markdown.contains("Article content"),
            "article body should be present"
        );
        // only_main_content picks the article/main element directly, so hero and sidebar
        // should not be in the output
        assert!(
            !result.content.markdown.contains("Sidebar"),
            "sidebar should not be in only_main_content output"
        );
    }

    #[test]
    fn include_selector_keeps_a_selected_landmark() {
        let html = r#"<html><body>
            <main><p>Main body text that is long enough to count as content.</p></main>
            <aside><h3>Sidebar note</h3><p>Aside text the reader asked for.</p>
                <nav><a href="/x">Inner nav</a></nav></aside>
            <div class="sidebar"><p>Classed sidebar text.</p></div>
        </body></html>"#;
        let options = ExtractionOptions {
            include_selectors: vec!["aside".into(), ".sidebar p".into()],
            ..Default::default()
        };
        let md = extract_with_options(html, None, &options)
            .unwrap()
            .content
            .markdown;
        assert!(md.contains("Sidebar note"), "{md}");
        assert!(md.contains("Aside text the reader asked for."), "{md}");
        assert!(md.contains("Classed sidebar text."), "{md}");
        assert!(!md.contains("Inner nav"), "{md}");
        assert!(!md.contains("Main body text"), "{md}");
    }

    #[test]
    fn relative_links_in_stripped_regions_survive_without_base_url() {
        let html = r##"<html><body>
            <header><nav><a href="/home">Home</a> <a href="#top">Top</a>
                <a href="javascript:void(0)">Menu</a></nav></header>
            <main><p>Body text that is long enough to count as the main content.</p>
                <a href="page.html">Inline</a></main>
            <footer><a href="/privacy">Privacy policy</a></footer>
        </body></html>"##;
        let options = ExtractionOptions {
            include_selectors: vec!["body".into()],
            ..Default::default()
        };
        let hrefs = |url: Option<&str>| -> Vec<String> {
            extract_with_options(html, url, &options)
                .unwrap()
                .content
                .links
                .into_iter()
                .map(|l| l.href)
                .collect()
        };
        let local = hrefs(None);
        for href in ["/home", "page.html", "/privacy"] {
            assert!(local.iter().any(|h| h == href), "{href} in {local:?}");
        }
        assert!(
            !local
                .iter()
                .any(|h| h == "#top" || h.starts_with("javascript:"))
        );
        let hosted = hrefs(Some("https://example.com/a/"));
        assert!(!hosted.iter().any(|h| h.contains('#')), "{hosted:?}");
        assert!(hosted.iter().any(|h| h == "https://example.com/home"));
        assert!(hosted.iter().any(|h| h == "https://example.com/privacy"));
    }

    #[test]
    fn test_include_raw_html() {
        let html = r#"<html><body>
            <article><h1>Title</h1><p>Content here.</p></article>
        </body></html>"#;

        let options = ExtractionOptions {
            include_raw_html: true,
            cancel: None,
            ..Default::default()
        };
        let result = extract_with_options(html, None, &options).unwrap();

        assert!(
            result.content.raw_html.is_some(),
            "raw_html should be populated"
        );
        let raw = result.content.raw_html.unwrap();
        assert!(
            raw.contains("<article>"),
            "raw_html should contain article tag"
        );
        assert!(raw.contains("<h1>Title</h1>"), "raw_html should contain h1");
    }

    #[test]
    fn test_invalid_selectors() {
        let html = r#"<html><body>
            <article><h1>Title</h1><p>Content here.</p></article>
        </body></html>"#;

        // Invalid selectors should be gracefully skipped
        let options = ExtractionOptions {
            include_selectors: vec!["[invalid[[[".into(), "article".into()],
            exclude_selectors: vec![">>>bad".into()],
            ..Default::default()
        };
        let result = extract_with_options(html, None, &options).unwrap();

        assert!(
            result.content.markdown.contains("Title"),
            "valid selectors should still work"
        );
        assert!(
            result.content.markdown.contains("Content here"),
            "extraction should proceed despite invalid selectors"
        );
    }

    #[test]
    fn test_backward_compat() {
        let html = r#"<html><body>
            <article><h1>Title</h1><p>Content here.</p></article>
        </body></html>"#;

        let result_old = extract(html, None).unwrap();
        let result_new = extract_with_options(html, None, &ExtractionOptions::default()).unwrap();

        assert_eq!(result_old.content.markdown, result_new.content.markdown);
        assert_eq!(result_old.content.plain_text, result_new.content.plain_text);
        assert_eq!(
            result_old.content.links.len(),
            result_new.content.links.len()
        );
    }

    #[test]
    fn test_empty_options() {
        let html = r#"<html><body>
            <article><h1>Title</h1><p>Content here.</p></article>
        </body></html>"#;

        let result_extract = extract(html, None).unwrap();
        let result_options =
            extract_with_options(html, None, &ExtractionOptions::default()).unwrap();

        assert_eq!(
            result_extract.content.markdown, result_options.content.markdown,
            "default ExtractionOptions should produce identical results to extract()"
        );
    }

    #[test]
    fn test_raw_html_not_in_json_when_none() {
        let result = extract("<html><body><p>Test</p></body></html>", None).unwrap();
        let json = serde_json::to_string(&result).unwrap();
        assert!(
            !json.contains("raw_html"),
            "raw_html should be absent from JSON when None"
        );
    }

    #[test]
    fn express_live_blog_no_stack_overflow() {
        // Real-world Express.co.uk live blog that previously caused stack overflow
        let html = include_str!("../testdata/express_test.html");
        let result = extract(
            html,
            Some(
                "https://www.express.co.uk/news/world/2189934/iran-live-donald-trump-uae-dubai-kuwait-attacks",
            ),
        );
        assert!(
            result.is_ok(),
            "Should not stack overflow on Express.co.uk live blog"
        );
        let result = result.unwrap();
        assert!(
            result.metadata.word_count > 100,
            "Should extract meaningful content, got {} words",
            result.metadata.word_count
        );
    }

    #[test]
    fn deeply_nested_html_no_stack_overflow() {
        // Simulate deeply nested HTML like Express.co.uk live blogs
        let depth = 500;
        let mut html = String::from("<html><body>");
        for _ in 0..depth {
            html.push_str("<div><span>");
        }
        html.push_str("<p>Deep content here</p>");
        for _ in 0..depth {
            html.push_str("</span></div>");
        }
        html.push_str("</body></html>");

        let result = extract(&html, None);
        assert!(
            result.is_ok(),
            "Should not stack overflow on deeply nested HTML"
        );
        let result = result.unwrap();
        assert!(
            result.content.markdown.contains("Deep content"),
            "Should extract content from deep nesting"
        );
    }

    #[test]
    fn wasm_direct_call_path_extracts_content() {
        // On wasm32 `extract_with_options` runs `extract_with_options_inner`
        // inline (no thread spawn). Exercise that exact entry point here so
        // the WASM path stays covered on native CI, and assert it produces
        // the same content as the public threaded entry point.
        let html = r#"
        <html lang="en">
        <head><title>WASM Path</title></head>
        <body><article><h1>Heading</h1><p>WASM-safe extraction body content.</p></article></body>
        </html>"#;
        let opts = ExtractionOptions::default();

        let inner = extract_with_options_inner(html, Some("https://example.com"), &opts)
            .expect("inner extraction (wasm path) should succeed");
        assert!(
            inner
                .content
                .markdown
                .contains("WASM-safe extraction body content"),
            "wasm direct-call path should extract body, got: {}",
            inner.content.markdown
        );

        let threaded = extract_with_options(html, Some("https://example.com"), &opts)
            .expect("threaded extraction should succeed");
        assert_eq!(
            inner.content.markdown, threaded.content.markdown,
            "wasm path and threaded path must produce identical content"
        );
    }

    #[test]
    fn inline_js_toggle_gates_quickjs_evaluation() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                set_inline_js_enabled(true);
            }
        }
        let _reset = Reset;
        let html = r#"<html><body><p>Static copy.</p><script>
            window.__PRELOADED_STATE__ = {
                article: { description: "Dynamic script payload that should only appear when inline JS is allowed." }
            };
        </script></body></html>"#;

        set_inline_js_enabled(false);
        assert!(!inline_js_enabled());
        let disabled = extract(html, None).unwrap();
        assert!(!disabled.content.markdown.contains("Dynamic script payload"));

        set_inline_js_enabled(true);
        let enabled = extract(html, None).unwrap();
        #[cfg(all(feature = "quickjs", not(target_arch = "wasm32")))]
        {
            assert!(inline_js_enabled());
            assert!(enabled.content.markdown.contains("Dynamic script payload"));
        }
        #[cfg(not(all(feature = "quickjs", not(target_arch = "wasm32"))))]
        {
            assert!(!inline_js_enabled());
            assert!(!enabled.content.markdown.contains("Dynamic script payload"));
        }
    }

    #[test]
    fn escape_heading_title_escapes_markdown_syntax() {
        assert_eq!(
            escape_heading_title("Hello [link](https://x.test) #tag <script>"),
            "Hello \\[link\\](https://x.test) \\#tag \\<script\\>"
        );
    }
}

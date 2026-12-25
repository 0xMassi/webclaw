/// Readability-style content extraction.
/// Strips noise (nav, ads, sidebars), scores remaining nodes by text density
/// and structural signals, then converts the best candidate to markdown.
use std::collections::HashSet;
use std::sync::LazyLock as Lazy;

use ego_tree::NodeId;
use scraper::selector::ToCss;
use scraper::{ElementRef, Html, Node, Selector};
use tracing::{debug, warn};
use url::Url;

use crate::markdown;
use crate::noise;
use crate::types::{Content, ExtractionOptions};

mod recovery;
mod scoring;

#[cfg(test)]
use recovery::find_content_position;
use recovery::{
    is_inside_overlay, recover_announcements, recover_footer_cta, recover_footer_sitemap,
    recover_hero_paragraph, recover_section_headings,
};
use scoring::find_best_node;

const MAX_NOSCRIPT_FALLBACKS: usize = 5;
const MAX_SCRATCH_BYTES: usize = 4 << 20;
const MIN_FRAGMENT_BYTES: usize = 1024;

static BODY_SELECTOR: Lazy<Selector> = static_selector!("body");
static H1_SELECTOR: Lazy<Selector> = static_selector!("h1");

static MAIN_CONTENT_SELECTOR: Lazy<Selector> = static_selector!("article, main, [role='main']");
static MAIN_SELECTOR: Lazy<Selector> = static_selector!("main, [role='main']");
static ARTICLE_SELECTOR: Lazy<Selector> = static_selector!("article");

pub(crate) fn has_main_content(doc: &Html) -> bool {
    doc.select(&MAIN_CONTENT_SELECTOR).next().is_some()
}

fn visible_text_len(element: ElementRef<'_>, exclude: &HashSet<NodeId>) -> usize {
    if exclude.contains(&element.id()) {
        return 0;
    }
    let mut total = 0usize;
    let mut stack = vec![*element];
    while let Some(node) = stack.pop() {
        if crate::cancel::requested() {
            return total;
        }
        if let Some(text) = node.value().as_text() {
            total = total.saturating_add(text.len());
            continue;
        }
        for child in node.children() {
            if !exclude.contains(&child.id()) {
                stack.push(child);
            }
        }
    }
    total
}

fn main_content_node<'a>(doc: &'a Html, exclude: &HashSet<NodeId>) -> Option<ElementRef<'a>> {
    if let Some(main) = doc
        .select(&MAIN_SELECTOR)
        .find(|el| !exclude.contains(&el.id()))
    {
        return Some(main);
    }
    let articles: Vec<ElementRef<'a>> = doc
        .select(&ARTICLE_SELECTOR)
        .filter(|el| !exclude.contains(&el.id()))
        .collect();
    let sizes: Vec<usize> = articles
        .iter()
        .map(|a| visible_text_len(*a, exclude))
        .collect();
    let total: usize = sizes.iter().sum();
    if let Some((idx, &largest)) = sizes.iter().enumerate().max_by_key(|(_, s)| **s)
        && total > 0
        && largest * 5 >= total * 3
    {
        return Some(articles[idx]);
    }
    let (first, rest) = articles.split_first()?;
    Some(rest.iter().copied().fold(*first, |common, article| {
        std::iter::once(*common)
            .chain(common.ancestors())
            .filter_map(ElementRef::wrap)
            .find(|candidate| {
                std::iter::once(*article)
                    .chain(article.ancestors())
                    .any(|node| node.id() == candidate.id())
            })
            .unwrap_or(common)
    }))
}

static NOSCRIPT_SELECTOR: std::sync::LazyLock<Selector> = static_selector!("noscript");

#[cfg(test)]
thread_local! {
    static DOCUMENT_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn convert_selected(
    doc: &Html,
    element: ElementRef<'_>,
    base_url: Option<&Url>,
    exclude: &HashSet<NodeId>,
    parsed_excludes: &[Selector],
    keep_root: bool,
) -> (String, String, markdown::ConvertedAssets) {
    let scratch = &mut None;
    convert_selected_with(
        doc,
        element,
        base_url,
        exclude,
        parsed_excludes,
        keep_root,
        scratch,
    )
}

fn convert_selected_with(
    doc: &Html,
    element: ElementRef<'_>,
    base_url: Option<&Url>,
    exclude: &HashSet<NodeId>,
    parsed_excludes: &[Selector],
    keep_root: bool,
    scratch: &mut Option<(Html, usize)>,
) -> (String, String, markdown::ConvertedAssets) {
    let mut result = markdown::convert_tree(element, base_url, exclude, keep_root);
    if word_count(&result.0) >= 30 || exclude.contains(&element.id()) {
        return result;
    }
    for fallback in element
        .select(&NOSCRIPT_SELECTOR)
        .take(MAX_NOSCRIPT_FALLBACKS)
    {
        if exclude.contains(&fallback.id()) || noise::is_noise_descendant(fallback) {
            continue;
        }
        let Some(candidate) =
            decode_noscript_fallback(doc, fallback, base_url, parsed_excludes, scratch)
        else {
            continue;
        };
        let words = word_count(&candidate.0);
        if words >= 5 && words > word_count(&result.0) {
            result = candidate;
        }
    }
    result
}

fn decode_noscript_fallback(
    doc: &Html,
    fallback: ElementRef<'_>,
    base_url: Option<&Url>,
    parsed_excludes: &[Selector],
    scratch: &mut Option<(Html, usize)>,
) -> Option<(String, String, markdown::ConvertedAssets)> {
    let html = if fallback.child_elements().next().is_none() {
        fallback.text().collect::<String>()
    } else {
        fallback.inner_html()
    };
    let (mut decoded, used) = scratch
        .take()
        .filter(|(_, used)| *used < MAX_SCRATCH_BYTES)
        .unwrap_or_else(|| {
            #[cfg(test)]
            DOCUMENT_COPIES.set(DOCUMENT_COPIES.get() + 1);
            (doc.clone(), 0)
        });
    let id = fallback.id();
    let fragment = Html::parse_fragment(&html);
    let tree = &mut decoded.tree;
    let original_id = tree.orphan(Node::Fragment).id();
    let wrapper_id = tree.extend_tree(fragment.tree).first_child()?.id();
    tree.get_mut(original_id)?.reparent_from_id_append(id);
    tree.get_mut(id)?.reparent_from_id_append(wrapper_id);
    let decoded_fallback = ElementRef::wrap(decoded.tree.get(id)?)?;
    let decoded_exclude =
        build_exclude_set_from_fallback(&decoded, decoded_fallback, parsed_excludes);
    if let Node::Element(element) = decoded.tree.get_mut(id)?.value() {
        element.name.local = "section".into();
    }
    let decoded_fallback = ElementRef::wrap(decoded.tree.get(id)?)?;
    let converted = markdown::convert(decoded_fallback, base_url, &decoded_exclude);
    let tree = &mut decoded.tree;
    if let Node::Element(element) = tree.get_mut(id)?.value() {
        element.name.local = "noscript".into();
    }
    tree.get_mut(wrapper_id)?.reparent_from_id_append(id);
    tree.get_mut(id)?.reparent_from_id_append(original_id);
    *scratch = Some((decoded, used + html.len().max(MIN_FRAGMENT_BYTES)));
    Some(converted)
}

fn build_exclude_set_from_fallback(
    doc: &Html,
    fallback: ElementRef<'_>,
    selectors: &[Selector],
) -> HashSet<NodeId> {
    let needs_whole_page = |s: &Selector| {
        let css = s.to_css_string();
        [":has(", ":nth-", "-of-type"]
            .iter()
            .any(|part| css.contains(part))
    };
    if selectors.iter().any(needs_whole_page) {
        return build_exclude_set_from_selectors(doc, selectors);
    }
    let mut exclude = HashSet::new();
    for el in fallback.descendent_elements() {
        if !exclude.contains(&el.id()) && selectors.iter().any(|s| s.matches(&el)) {
            exclude.extend(el.descendants().map(|node| node.id()));
        }
    }
    exclude
}

const MAX_SELECTORS: usize = 100;

/// Parse exclude CSS selectors up to `MAX_SELECTORS`, logging once if truncated.
fn parse_exclude_selectors(selectors: &[String]) -> Vec<Selector> {
    if selectors.len() > MAX_SELECTORS {
        warn!(
            "too many CSS selectors ({}, max {}), truncating",
            selectors.len(),
            MAX_SELECTORS
        );
    }
    parse_selectors(&selectors[..selectors.len().min(MAX_SELECTORS)])
}

fn build_exclude_set_from_selectors(doc: &Html, selectors: &[Selector]) -> HashSet<NodeId> {
    let mut exclude = HashSet::new();
    for selector in selectors {
        for el in doc.select(selector) {
            // Add the element itself and all descendants
            exclude.insert(el.id());
            for descendant in el.descendants() {
                if let Some(child_el) = ElementRef::wrap(descendant) {
                    exclude.insert(child_el.id());
                }
            }
        }
    }
    exclude
}

/// Parse CSS selector strings into Selectors, skipping invalid ones.
fn parse_selectors(strings: &[String]) -> Vec<Selector> {
    strings
        .iter()
        .filter_map(|s| {
            Selector::parse(s)
                .map_err(|_| warn!(selector = s.as_str(), "invalid CSS selector, skipping"))
                .ok()
        })
        .collect()
}

/// Extract the main content from a parsed HTML document with options.
pub fn extract_content(doc: &Html, base_url: Option<&Url>, options: &ExtractionOptions) -> Content {
    let parsed_excludes = parse_exclude_selectors(&options.exclude_selectors);
    let exclude = build_exclude_set_from_selectors(doc, &parsed_excludes);

    // Path 1: Include selectors — skip scoring, extract only matching elements
    if !options.include_selectors.is_empty() {
        return extract_with_include(
            doc,
            base_url,
            &options.include_selectors,
            &exclude,
            &parsed_excludes,
            options,
        );
    }

    let best = options
        .only_main_content
        .then(|| main_content_node(doc, &exclude))
        .flatten()
        .or_else(|| find_best_node(doc));

    let (content_element, mut markdown, _plain_text, mut assets) = if let Some(node) = best {
        debug!(tag = node.value().name(), "selected content node");
        let (md, pt, a) = convert_selected(doc, node, base_url, &exclude, &parsed_excludes, false);
        (Some(node), md, pt, a)
    } else {
        debug!("no strong candidate, falling back to body");
        if let Some(body) = doc.select(&BODY_SELECTOR).next() {
            let (md, pt, a) =
                convert_selected(doc, body, base_url, &exclude, &parsed_excludes, false);
            (Some(body), md, pt, a)
        } else {
            let root = doc.root_element();
            let (md, pt, a) =
                convert_selected(doc, root, base_url, &exclude, &parsed_excludes, false);
            (Some(root), md, pt, a)
        }
    };

    {
        // Recovery reads whole subtrees, so remove excluded nodes from a private
        // recovery document. Unrelated exclusions must not disable useful recovery.
        let filtered;
        let doc = if exclude.is_empty() {
            doc
        } else {
            let mut copy = doc.clone();
            for id in &exclude {
                if let Some(mut node) = copy.tree.get_mut(*id) {
                    node.detach();
                }
            }
            filtered = copy;
            &filtered
        };
        // The best content node often excludes the page's primary H1 (e.g., in a
        // hero/banner section). If the document has an H1 and its text isn't already
        // in the markdown, prepend it so the output always starts with the title.
        if let Some(h1) = doc.select(&H1_SELECTOR).find(|h1| {
            !is_inside_overlay(*h1)
                && (!options.only_main_content
                    || content_element.is_some_and(|selected| {
                        h1.ancestors()
                            .any(|ancestor| ancestor.id() == selected.id())
                    }))
        }) {
            let h1_text = h1
                .text()
                .collect::<String>()
                .trim()
                .trim_end_matches(|c: char| !c.is_alphanumeric())
                .trim()
                .to_string();
            if !h1_text.is_empty() && !markdown.contains(&h1_text) {
                markdown = format!("# {h1_text}\n\n{markdown}");
                // Recover hero paragraph: H1 was outside the content node (noise-stripped),
                // so adjacent tagline/mission paragraphs are also lost. Recover them.
                if !options.only_main_content {
                    recover_hero_paragraph(h1, &mut markdown);
                }
            }
        }

        if !options.only_main_content {
            // Recover announcement banners (role="region" with announcement-like aria-label).
            // These are often stripped by class-based noise filters ("banner" class) but
            // contain genuinely important content like product announcements.
            recover_announcements(doc, base_url, &mut markdown, &mut assets.links);

            // Recover section headings that were stripped because their wrapper had a
            // noise class (e.g., <div class="section-header">). If an <h2> is missing
            // from the markdown but nearby content from the same section IS present,
            // the heading was likely a false-positive noise strip.
            recover_section_headings(doc, &mut markdown);

            // Recover prominent CTA links from the footer (e.g., documentation links).
            // The footer tag is noise, but "call to action" sections inside it often
            // contain high-value links and headings worth capturing.
            recover_footer_cta(doc, base_url, &mut markdown, &mut assets.links);

            // Recover structured site navigation from footer (product/service listings).
            // Many homepages have organized footer sitemaps (Products, Solutions, etc.)
            // that are genuinely useful for LLM consumption.
            recover_footer_sitemap(doc, base_url, &mut markdown, &mut assets.links);
        }
    }

    let raw_html = if options.include_raw_html {
        content_element.map(|el| el.html())
    } else {
        None
    };

    let plain_text = markdown::strip_markdown(&markdown);
    Content {
        markdown,
        plain_text,
        links: assets.links,
        images: assets.images,
        code_blocks: assets.code_blocks,
        raw_html,
    }
}

/// Extract content using include selectors. Each matching element is converted
/// to markdown and the results are concatenated.
fn extract_with_include(
    doc: &Html,
    base_url: Option<&Url>,
    include_selectors: &[String],
    exclude: &HashSet<NodeId>,
    parsed_excludes: &[Selector],
    options: &ExtractionOptions,
) -> Content {
    let selectors = parse_selectors(include_selectors);
    let mut scratch = None;

    let mut all_md = String::new();
    let mut all_plain = String::new();
    let mut all_links = Vec::new();
    let mut all_images = Vec::new();
    let mut all_code_blocks = Vec::new();
    let mut all_raw_html = if options.include_raw_html {
        Some(String::new())
    } else {
        None
    };

    for selector in &selectors {
        for el in doc.select(selector) {
            if exclude.contains(&el.id()) {
                continue;
            }

            let (md, plain, assets) = convert_selected_with(
                doc,
                el,
                base_url,
                exclude,
                parsed_excludes,
                true,
                &mut scratch,
            );

            if !md.is_empty() {
                if !all_md.is_empty() {
                    all_md.push_str("\n\n");
                }
                all_md.push_str(&md);
            }
            if !plain.is_empty() {
                if !all_plain.is_empty() {
                    all_plain.push('\n');
                }
                all_plain.push_str(&plain);
            }

            all_links.extend(assets.links);
            all_images.extend(assets.images);
            all_code_blocks.extend(assets.code_blocks);

            if let Some(ref mut raw) = all_raw_html {
                raw.push_str(&el.html());
            }
        }
    }

    Content {
        markdown: all_md,
        plain_text: all_plain,
        links: all_links,
        images: all_images,
        code_blocks: all_code_blocks,
        raw_html: all_raw_html,
    }
}

#[inline]
fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
    )
}

/// Count words in text (for word_count metadata).
///
/// Whitespace-separated Latin/alphabetic tokens count as one word each, while
/// CJK/Kana/Hangul characters (which are written without spaces) each count as
/// one word so non-English pages do not undercount.
pub fn word_count(text: &str) -> usize {
    let mut count = 0;
    for token in text.split_whitespace() {
        let mut in_non_cjk = false;
        for ch in token.chars() {
            if is_cjk_char(ch) {
                if in_non_cjk {
                    count += 1;
                    in_non_cjk = false;
                }
                count += 1;
            } else {
                in_non_cjk = true;
            }
        }
        if in_non_cjk {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn include(selector: &str, exclude: &[&str]) -> ExtractionOptions {
        ExtractionOptions {
            include_selectors: vec![selector.into()],
            exclude_selectors: exclude.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn noscript_fallbacks_share_one_copy_of_the_page() {
        let cards: String = (0..200)
            .map(|i| format!("<li><noscript><img src=/{i}.jpg alt=Shirt></noscript>Card {i}</li>"))
            .collect();
        let doc = Html::parse_document(&format!("<ul>{cards}</ul>"));
        DOCUMENT_COPIES.set(0);
        let content = extract_content(&doc, None, &include("li", &[]));
        assert!(content.markdown.ends_with("Card 199"));
        assert_eq!(DOCUMENT_COPIES.get(), 1);
    }

    #[test]
    fn noscript_fallbacks_do_not_see_each_other() {
        let card = "<li><noscript><p>Five plain words of text</p><p class=omit>Gone</p></noscript>";
        let doc = Html::parse_document(&format!("<ul>{}</ul>", card.repeat(3)));
        for exclude in [
            &[".omit"][..],
            &["noscript > .omit"],
            &[".omit", "li:has(p) + li", "section p"],
        ] {
            let content = extract_content(&doc, None, &include("li", exclude));
            assert_eq!(
                content.markdown,
                ["Five plain words of text"; 3].join("\n\n"),
                "{exclude:?}"
            );
        }
    }

    #[test]
    fn repeated_large_noscript_does_not_pile_up_in_the_copy() {
        let html = format!(
            "{}<noscript><img src=/a.png alt={}></noscript>",
            "<div>".repeat(10),
            "x".repeat(1 << 20)
        );
        let doc = Html::parse_document(&html);
        DOCUMENT_COPIES.set(0);
        extract_content(&doc, None, &include("div", &[]));
        assert_eq!(DOCUMENT_COPIES.get(), 3);
    }

    #[test]
    fn main_content_recovers_only_scoped_titles_and_respects_exclusions() {
        let doc = Html::parse_document(
            "<html><body><header><h1>Outside site title</h1></header><main><header><h1>Variables and Mutability</h1></header><p>Variables retain their values unless declared mutable.</p></main><footer>Footer navigation</footer></body></html>",
        );
        let options = ExtractionOptions {
            only_main_content: true,
            ..Default::default()
        };
        let result = extract_content(&doc, None, &options);
        assert!(result.markdown.contains("# Variables and Mutability"));
        assert!(result.plain_text.contains("Variables and Mutability"));
        assert!(!result.markdown.contains("Footer navigation"));
        assert!(!result.markdown.contains("Outside site title"));
        let excluded = ExtractionOptions {
            exclude_selectors: vec!["h1".into()],
            ..options
        };
        assert!(
            !extract_content(&doc, None, &excluded)
                .markdown
                .contains("Variables and Mutability")
        );
    }

    #[test]
    fn main_content_keeps_image_only_listings_whole() {
        let doc = Html::parse_document(
            r#"<html><body><nav><a href="/">Home</a></nav><ul>
            <li><article><a href="/a"><img src="/a.jpg" alt=""></a></article></li>
            <li><article><a href="/b"><img src="/b.jpg" alt=""></a></article></li>
            </ul></body></html>"#,
        );
        let node = main_content_node(&doc, &HashSet::new()).unwrap();
        assert_eq!(node.value().name(), "ul");
    }

    #[test]
    fn main_content_ignores_excluded_text_when_sizing_articles() {
        let ad = "Sponsored offer text that the caller asked to exclude. ".repeat(60);
        let html = format!(
            r#"<html><body><div>
            <article class="a"><p>Short item one.</p><div class="ad">{ad}</div></article>
            <article class="b"><p>Short item two.</p></article>
            </div></body></html>"#
        );
        let doc = Html::parse_document(&html);
        let ad_selector = Selector::parse(".ad").unwrap();
        let exclude: HashSet<NodeId> = doc.select(&ad_selector).map(|el| el.id()).collect();
        let node = main_content_node(&doc, &exclude).unwrap();
        assert_eq!(node.value().name(), "div");
    }

    #[test]
    fn main_content_prefers_a_dominant_article_over_related_cards() {
        let body = "The full story text keeps going with real reporting. ".repeat(40);
        let html = format!(
            r#"<html><body><nav><a href="/">Home</a></nav><div>
            <article class="post"><h1>Main story</h1><p>{body}</p></article>
            <aside><article class="card"><a href="/x">Related one</a></article>
            <article class="card"><a href="/y">Related two</a></article></aside>
            </div></body></html>"#
        );
        let doc = Html::parse_document(&html);
        let node = main_content_node(&doc, &HashSet::new()).unwrap();
        assert_eq!(node.value().attr("class"), Some("post"));
    }

    #[test]
    fn main_content_keeps_every_sibling_article_on_listing_pages() {
        let doc = Html::parse_document(
            r#"<html><body>
            <header><nav><a href="/">Books to Scrape home</a></nav></header>
            <div class="row">
              <aside class="sidebar"><ul><li><a href="/travel">Travel category</a></li></ul></aside>
              <div class="col"><section><ol class="row">
                <li><article class="product_pod"><h3><a href="/a">A Light in the Attic</a></h3><p class="price_color">£51.77</p></article></li>
                <li><article class="product_pod"><h3><a href="/b">Tipping the Velvet</a></h3><p class="price_color">£53.74</p></article></li>
                <li><article class="product_pod"><h3><a href="/c">Soumission</a></h3><p class="price_color">£50.10</p></article></li>
              </ol></section></div>
            </div>
            </body></html>"#,
        );
        let options = ExtractionOptions {
            only_main_content: true,
            ..Default::default()
        };
        let markdown = extract_content(&doc, None, &options).markdown;
        for item in ["A Light in the Attic", "Tipping the Velvet", "Soumission"] {
            assert!(markdown.contains(item), "missing {item}: {markdown}");
        }
        assert!(!markdown.contains("Books to Scrape home"));
        assert!(!markdown.contains("Travel category"));

        let excluded = ExtractionOptions {
            exclude_selectors: vec!["li:first-child article".into()],
            ..options.clone()
        };
        let markdown = extract_content(&doc, None, &excluded).markdown;
        assert!(!markdown.contains("A Light in the Attic"));
        assert!(markdown.contains("Soumission"));
    }

    #[test]
    fn main_content_prefers_main_over_articles_and_keeps_single_article() {
        let options = ExtractionOptions {
            only_main_content: true,
            ..Default::default()
        };
        let doc = Html::parse_document(
            "<body><article><p>Promo teaser outside main</p></article><main><p>Primary body text</p></main></body>",
        );
        let markdown = extract_content(&doc, None, &options).markdown;
        assert!(markdown.contains("Primary body text"));
        assert!(!markdown.contains("Promo teaser"));

        let doc = Html::parse_document(
            "<body><div><p>Outside wrapper text</p><article><p>Only article text</p></article></div></body>",
        );
        let markdown = extract_content(&doc, None, &options).markdown;
        assert!(markdown.contains("Only article text"));
        assert!(!markdown.contains("Outside wrapper text"));
    }

    #[test]
    fn heading_permalink_text_survives_noise_filter() {
        let doc = Html::parse_document(
            "<main><h2 id='variables'><a class='header' href='#variables'>Variables and Mutability</a></h2><p>Variables retain their values unless declared mutable.</p><a class='header' href='/'>Site navigation</a><h3><a class='header cookie' href='#cookie'>Cookie overlay</a></h3></main>",
        );
        for main in [false, true] {
            let options = ExtractionOptions {
                only_main_content: main,
                ..Default::default()
            };
            let result = extract_content(&doc, None, &options);
            assert!(result.markdown.contains("Variables and Mutability"));
            assert!(!result.markdown.contains("Site navigation"));
            if main {
                assert!(!result.markdown.contains("Cookie overlay"));
            }
            let excluded = ExtractionOptions {
                exclude_selectors: vec!["a.header".into()],
                ..options
            };
            assert!(
                !extract_content(&doc, None, &excluded)
                    .markdown
                    .contains("Variables and Mutability")
            );
        }
    }

    fn parse(html: &str) -> Html {
        Html::parse_document(html)
    }

    /// Regression: issue #16 — `find_content_position` used to advance
    /// `search_from` by 1 byte after an image-syntax rejection, which landed
    /// mid-char on multi-byte UTF-8 input (Cyrillic, CJK, accented Latin, emoji)
    /// and panicked on the next `markdown[search_from..]` slice.
    #[test]
    fn find_content_position_does_not_panic_on_multibyte_rejected_match() {
        // `needle` appears first inside image syntax (must be rejected), then
        // again as plain content after a block of Cyrillic prose. The bump
        // from the rejected match used to land inside 'Ч'.
        let markdown =
            "![alt needle text](/img.png) Наша история Brûler d'Amour. needle text appears here.";
        let pos = find_content_position(markdown, "needle text");
        assert!(pos.is_some(), "second occurrence should be found");
        assert!(
            markdown.is_char_boundary(pos.unwrap()),
            "returned offset must be a char boundary"
        );
    }

    #[test]
    fn find_content_position_survives_all_rejected_in_cyrillic() {
        // Every occurrence of `needle` sits inside image syntax, so the
        // function must walk the whole string rejecting each one. With the
        // `+1` bug this panicked the first time `search_from` crossed a
        // 2-byte char. With the fix it should return None cleanly.
        let markdown = "Наша история ![foo needle bar](a.png) Ещё текст ![needle](b.png) Конец 'Ч'";
        assert_eq!(find_content_position(markdown, "needle"), None);
    }

    #[test]
    fn find_content_position_is_linear_in_rejected_matches() {
        let markdown = format!("![{}](x.png)", "needle ".repeat(60_000));
        let start = std::time::Instant::now();
        assert_eq!(find_content_position(&markdown, "needle"), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    /// Helper: extract with default options (backward-compatible).
    fn extract_default(doc: &Html, base_url: Option<&Url>) -> Content {
        extract_content(doc, base_url, &ExtractionOptions::default())
    }

    #[test]
    fn picks_article_over_nav() {
        let html = r##"
        <html>
        <body>
            <nav><ul><li><a href="/">Home</a></li><li><a href="/about">About</a></li></ul></nav>
            <article>
                <h1>Real Article</h1>
                <p>This is the main content of the page. It contains several paragraphs
                of text that make it clearly the main content area.</p>
                <p>Another paragraph with useful information for the reader.</p>
                <p>And a third paragraph to make it really obvious this is content.</p>
            </article>
            <aside class="sidebar">
                <h3>Related Links</h3>
                <ul><li><a href="/1">Link 1</a></li></ul>
            </aside>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);
        assert!(content.markdown.contains("Real Article"));
        assert!(content.markdown.contains("main content"));
    }

    #[test]
    fn falls_back_to_body() {
        let html = r##"<html><body><p>Simple page with just a paragraph.</p></body></html>"##;
        let doc = parse(html);
        let content = extract_default(&doc, None);
        assert!(content.plain_text.contains("Simple page"));
    }

    #[test]
    fn word_count_works() {
        assert_eq!(word_count("hello world foo bar"), 4);
        assert_eq!(word_count(""), 0);
        assert_eq!(word_count("  spaces  everywhere  "), 2);
    }

    #[test]
    fn prefers_content_class() {
        let html = r##"
        <html>
        <body>
            <div class="header"><p>Site header with some branding text content here</p></div>
            <div class="content">
                <h1>Main Content</h1>
                <p>This is the primary content of the page that readers want to see.
                It has multiple sentences and meaningful paragraphs.</p>
                <p>Second paragraph with additional details and context for the article.</p>
                <p>Third paragraph because real articles have substantial text.</p>
            </div>
            <div class="footer"><p>Footer stuff with copyright and legal text here</p></div>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);
        assert!(content.markdown.contains("Main Content"));
    }

    /// Simulates a Wikipedia-like page where the best content node (article/main)
    /// contains a nav sidebar as a child. The markdown converter must strip it.
    #[test]
    fn wikipedia_like_nav_sidebar_stripped() {
        let html = r##"
        <html>
        <body>
            <article>
                <h1>Rust (programming language)</h1>
                <nav class="sidebar-toc">
                    <h2>Contents</h2>
                    <ul>
                        <li><a href="#history">History</a></li>
                        <li><a href="#syntax">Syntax</a></li>
                        <li><a href="#features">Features</a></li>
                    </ul>
                </nav>
                <aside class="infobox">
                    <p>Developer: Mozilla Research</p>
                    <p>First appeared: 2010</p>
                </aside>
                <p>Rust is a multi-paradigm programming language focused on performance
                and safety, especially safe concurrency. It accomplishes these goals
                without a garbage collector.</p>
                <p>Rust was originally designed by Graydon Hoare at Mozilla Research,
                with contributions from several other developers.</p>
                <p>The language grew out of a personal project begun in 2006 by Mozilla
                employee Graydon Hoare, who stated that it was possibly named after
                the rust family of fungi.</p>
            </article>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        // Article content preserved
        assert!(content.markdown.contains("Rust (programming language)"));
        assert!(
            content
                .markdown
                .contains("multi-paradigm programming language")
        );
        assert!(content.markdown.contains("Graydon Hoare"));

        // Nav sidebar stripped
        assert!(
            !content.markdown.contains("Contents"),
            "TOC nav heading leaked"
        );
        assert!(
            !content.markdown.contains("#history"),
            "TOC nav link leaked"
        );

        // Aside infobox stripped
        assert!(
            !content.markdown.contains("First appeared"),
            "infobox aside leaked"
        );
    }

    /// When the best node is a large div that happens to contain script tags,
    /// the JS code must not appear in the markdown.
    #[test]
    fn script_inside_content_node_stripped() {
        let html = r##"
        <html>
        <body>
            <main>
                <h1>Interactive Article</h1>
                <p>This article has some embedded JavaScript for interactivity.
                The content itself is what we want to extract, not the code.</p>
                <script>
                    window.__NEXT_DATA__ = {"props":{"pageProps":{"article":{"id":123}}}};
                    document.addEventListener('DOMContentLoaded', function() {
                        initializeApp();
                    });
                </script>
                <p>The article continues with more useful information for readers
                who want to learn about the topic.</p>
                <style>.highlight { background: yellow; }</style>
            </main>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        assert!(content.markdown.contains("Interactive Article"));
        assert!(content.markdown.contains("embedded JavaScript"));
        assert!(content.markdown.contains("continues with more"));
        assert!(
            !content.markdown.contains("NEXT_DATA"),
            "script content leaked"
        );
        assert!(
            !content.markdown.contains("initializeApp"),
            "JS function call leaked"
        );
        assert!(
            !content.markdown.contains("background: yellow"),
            "CSS leaked"
        );
    }

    /// Full-page simulation: header, nav, main content, footer.
    /// Only the main content should survive.
    #[test]
    fn full_page_noise_stripped() {
        let html = r##"
        <html>
        <body>
            <header>
                <div class="logo">MySite</div>
                <nav>
                    <a href="/">Home</a>
                    <a href="/blog">Blog</a>
                    <a href="/about">About</a>
                </nav>
            </header>
            <main>
                <article>
                    <h1>How to Write Clean Code</h1>
                    <p>Writing clean code is an essential skill for every developer.
                    It makes your codebase easier to maintain and understand.</p>
                    <p>In this article, we will explore several principles that can
                    help you write better, more readable code.</p>
                    <p>The first principle is to use meaningful variable names that
                    clearly describe what the variable holds.</p>
                </article>
            </main>
            <footer>
                <p>Copyright 2025 MySite</p>
                <a href="/privacy">Privacy</a>
                <a href="/terms">Terms</a>
            </footer>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        assert!(content.markdown.contains("How to Write Clean Code"));
        assert!(content.markdown.contains("meaningful variable names"));
        assert!(
            !content.markdown.contains("MySite"),
            "header/footer branding leaked"
        );
        assert!(!content.markdown.contains("Privacy"), "footer link leaked");
        assert!(!content.markdown.contains("Blog"), "nav link leaked");
    }

    /// H1 in a hero/banner section outside the main content node should be
    /// captured and prepended to the markdown output.
    #[test]
    fn h1_outside_content_node_captured() {
        let html = r##"
        <html>
        <body>
            <div class="hero-banner">
                <h1>The Ultimate Guide to Async Rust</h1>
                <p class="subtitle">Everything you need to know</p>
            </div>
            <article>
                <p>Asynchronous programming in Rust is powered by the async/await
                syntax and the Future trait. This guide covers all the fundamentals
                you need to get started with async Rust.</p>
                <p>We will explore tokio, the most popular async runtime, and show
                you how to build concurrent applications efficiently.</p>
                <p>By the end of this guide you will understand how to write
                performant async code that handles thousands of connections.</p>
            </article>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        // H1 must appear in markdown even though it's outside <article>
        assert!(
            content
                .markdown
                .contains("The Ultimate Guide to Async Rust"),
            "H1 from hero banner missing from output"
        );
        // Should be prepended as a heading
        assert!(
            content
                .markdown
                .starts_with("# The Ultimate Guide to Async Rust"),
            "H1 should be prepended as markdown heading"
        );
        // Article content still present
        assert!(content.markdown.contains("async/await"));
        assert!(content.markdown.contains("tokio"));
    }

    /// Announcement banners with role="region" and aria-label="Announcement"
    /// should be recovered even though their class contains "banner" (noise).
    #[test]
    fn announcement_banner_recovered() {
        let html = r##"
        <html>
        <body>
            <div class="announcement-banner" role="region" aria-label="Announcement">
                <p>Big news! We are joining forces with Acme Corp -
                read more in <a href="https://example.com/blog">our blog</a></p>
            </div>
            <header><nav><a href="/">Home</a></nav></header>
            <article>
                <h1>Our Product</h1>
                <p>We build amazing tools for developers that simplify
                complex workflows and boost productivity every day.</p>
                <p>Our platform handles millions of requests per second
                with low latency and high reliability.</p>
            </article>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, Some(&Url::parse("https://example.com").unwrap()));

        assert!(
            content.markdown.contains("joining forces with Acme Corp"),
            "Announcement banner text missing from output"
        );
        assert!(
            content.markdown.contains("Our Product"),
            "Main content missing"
        );
        // The announcement link should be captured
        assert!(
            content
                .links
                .iter()
                .any(|l| l.href.contains("example.com/blog")),
            "Announcement link not captured"
        );
    }

    /// Section headings inside <div class="...header"> wrappers should be
    /// recovered when sibling content from the same section is in the output.
    #[test]
    fn section_heading_in_header_class_recovered() {
        let html = r##"
        <html>
        <body>
            <div class="page-wrapper">
                <section class="features">
                    <div class="section-header">
                        <h2>Built for scale</h2>
                    </div>
                    <div class="feature-grid">
                        <p>Handle thousands of concurrent requests with
                        intelligent load balancing and automatic failover.</p>
                        <p>Deploy globally with edge locations in every
                        major region for minimal latency.</p>
                    </div>
                </section>
            </div>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        assert!(
            content.markdown.contains("## Built for scale"),
            "Section heading should be recovered: {}",
            content.markdown
        );
        assert!(
            content.markdown.contains("concurrent requests"),
            "Section content missing"
        );
    }

    /// Eyebrow text (short tagline above a section heading) should be
    /// recovered when it's inside the same noise-stripped wrapper as the <h2>.
    #[test]
    fn eyebrow_text_recovered() {
        let html = r##"
        <html>
        <body>
            <div class="page-wrapper">
                <section class="users-section">
                    <div class="section-header">
                        <p class="eyebrow">the platform for builders</p>
                        <h2>Loved by developers worldwide</h2>
                    </div>
                    <div class="grid">
                        <p>Thousands of teams rely on our platform daily for
                        mission-critical applications and workflows.</p>
                    </div>
                </section>
            </div>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        assert!(
            content.markdown.contains("the platform for builders"),
            "Eyebrow text missing: {}",
            content.markdown
        );
        assert!(
            content.markdown.contains("Loved by developers worldwide"),
            "Section heading missing"
        );
    }

    /// Decorative route-style labels (starting with "/") should NOT be recovered
    /// as eyebrow text — they're design elements, not content.
    #[test]
    fn route_style_eyebrow_not_recovered() {
        let html = r##"
        <html>
        <body>
            <div class="page-wrapper">
                <section>
                    <div class="section-header">
                        <p class="eyebrow">/proof is in the numbers</p>
                        <h2>Trusted in production</h2>
                    </div>
                    <div class="grid">
                        <p>Our platform handles millions of requests per second
                        with low latency and high reliability.</p>
                    </div>
                </section>
            </div>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        // With exact class matching, "section-header" is NOT noise
        // (only exact "header" class would be). The eyebrow text is now
        // preserved, which is correct — it's content, not navigation.
        assert!(
            content.markdown.contains("Trusted in production"),
            "Section heading should be recovered"
        );
        assert!(
            content.markdown.contains("Our platform"),
            "Grid content should be present"
        );
    }

    /// Footer CTA links to documentation URLs should be recovered.
    #[test]
    fn footer_cta_link_recovered() {
        let html = r##"
        <html>
        <body>
            <article>
                <h1>Our Platform</h1>
                <p>Build powerful applications with our comprehensive API
                and developer tools that handle millions of requests.</p>
                <p>Get started in minutes with our quickstart guide and
                extensive documentation for every feature.</p>
            </article>
            <footer>
                <h2>Start building today</h2>
                <a href="https://docs.example.com">Explore API Docs</a>
                <a href="https://app.example.com">Try it free</a>
                <a href="/privacy">Privacy</a>
                <a href="/terms">Terms</a>
            </footer>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, Some(&Url::parse("https://example.com").unwrap()));

        assert!(
            content.markdown.contains("Start building today"),
            "Footer CTA heading missing: {}",
            content.markdown
        );
        assert!(
            content.markdown.contains("Explore API Docs"),
            "Footer CTA link missing"
        );
        // Non-doc footer links should NOT be recovered
        assert!(
            !content.markdown.contains("Privacy"),
            "Generic footer nav leaked"
        );
        assert!(
            !content.markdown.contains("Terms"),
            "Generic footer nav leaked"
        );
    }

    /// Headings inside genuine noise (nav, aside) should NOT be recovered,
    /// even when sibling content exists in the output.
    #[test]
    fn heading_inside_nav_not_recovered() {
        let html = r##"
        <html>
        <body>
            <article>
                <h1>Programming Guide</h1>
                <nav class="table-of-contents">
                    <h2>Table of Contents</h2>
                    <ul>
                        <li><a href="#ch1">Chapter 1</a></li>
                        <li><a href="#ch2">Chapter 2</a></li>
                    </ul>
                </nav>
                <p>This comprehensive guide covers everything you need
                to know about modern programming practices.</p>
                <p>From basics to advanced topics, we will explore
                patterns and techniques used by professionals.</p>
            </article>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        assert!(
            !content.markdown.contains("Table of Contents"),
            "TOC heading from nav should not be recovered: {}",
            content.markdown
        );
        assert!(content.markdown.contains("comprehensive guide"));
    }

    /// Structured footer sitemaps (3+ categories with headings) should be
    /// recovered as a compact reference section.
    #[test]
    fn footer_sitemap_recovered() {
        let html = r##"
        <html>
        <body>
            <article>
                <h1>Our Company</h1>
                <p>We build tools that help developers create amazing applications
                faster and more efficiently than ever before.</p>
                <p>Join thousands of teams who trust our platform for their
                mission-critical workloads every single day.</p>
            </article>
            <footer>
                <div class="col">
                    <h3>Products</h3>
                    <a href="/product-a">Product A</a>
                    <a href="/product-b">Product B</a>
                    <a href="/product-c">Product C</a>
                </div>
                <div class="col">
                    <h3>Solutions</h3>
                    <a href="/enterprise">Enterprise</a>
                    <a href="/startup">Startup</a>
                    <a href="/education">Education</a>
                </div>
                <div class="col">
                    <h3>Resources</h3>
                    <a href="/blog">Blog</a>
                    <a href="/docs">Documentation</a>
                    <a href="/community">Community</a>
                </div>
            </footer>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, Some(&Url::parse("https://example.com").unwrap()));

        // Categories should be captured
        assert!(
            content.markdown.contains("Products"),
            "Footer sitemap Products missing: {}",
            content.markdown
        );
        assert!(
            content.markdown.contains("Product A"),
            "Footer sitemap link missing"
        );
        assert!(
            content.markdown.contains("Solutions"),
            "Footer sitemap Solutions missing"
        );
        assert!(
            content.markdown.contains("Resources"),
            "Footer sitemap Resources missing"
        );
        // Main content still present
        assert!(content.markdown.contains("Our Company"));
    }

    /// Footer sitemaps with fewer than 3 categories should NOT be recovered
    /// (not enough structure to be confident it's a sitemap).
    #[test]
    fn small_footer_not_treated_as_sitemap() {
        let html = r##"
        <html>
        <body>
            <article>
                <h1>Simple Page</h1>
                <p>This is a simple page with minimal footer structure that
                should not trigger sitemap recovery at all.</p>
                <p>The content here is what matters, not the footer links
                or navigation elements below the main content.</p>
            </article>
            <footer>
                <h3>Legal</h3>
                <a href="/privacy">Privacy</a>
                <a href="/terms">Terms</a>
            </footer>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, None);

        assert!(
            !content.markdown.contains("Legal"),
            "Small footer should not be treated as sitemap: {}",
            content.markdown
        );
    }

    /// Screen-reader-only footer headings (like "Footer") should not leak.
    #[test]
    fn sr_only_footer_heading_not_recovered() {
        let html = r##"
        <html>
        <body>
            <article>
                <h1>Our Platform</h1>
                <p>Build powerful applications with our comprehensive API
                and developer tools that handle millions of requests.</p>
                <p>Get started in minutes with our quickstart guide and
                extensive documentation for every feature.</p>
            </article>
            <footer>
                <h2 class="u-sr-only">Footer</h2>
                <a href="https://docs.example.com">Explore API Docs</a>
            </footer>
        </body>
        </html>"##;

        let doc = parse(html);
        let content = extract_default(&doc, Some(&Url::parse("https://example.com").unwrap()));

        assert!(
            !content.markdown.contains("## Footer"),
            "SR-only 'Footer' heading should not be recovered: {}",
            content.markdown
        );
    }
}

#[cfg(test)]
mod form_integration_tests {
    use super::*;

    #[test]
    fn aspnet_form_content_extraction() {
        let content = "x".repeat(600); // Ensure >500 chars
        let html = format!(
            r#"<html><body>
            <form method="post" action="./page.aspx" id="form1">
                <div class="wrapper">
                    <div class="header"><a href="/">Logo</a></div>
                    <div class="content">
                        <h2>Section</h2>
                        <h3>Question?</h3>
                        <p>{content}</p>
                    </div>
                </div>
            </form>
        </body></html>"#
        );
        let doc = Html::parse_document(&html);
        let opts = ExtractionOptions::default();
        let result = extract_content(&doc, None, &opts);
        assert!(
            result.markdown.contains("Section"),
            "h2 missing from markdown"
        );
        assert!(
            result.markdown.contains("Question"),
            "h3 missing from markdown"
        );
    }

    /// Simulate unclosed header div absorbing the content div.
    /// The header's noise class should NOT propagate to the absorbed content
    /// because the safety valve detects the header has >5000 chars (broken wrapper).
    #[test]
    fn unclosed_header_div_does_not_swallow_content() {
        let faq = "Lorem ipsum dolor sit amet. ".repeat(300); // ~8400 chars
        // The header div is intentionally NOT closed — the HTML parser makes
        // div.content a child of div.header. The safety valve (>5000 chars)
        // should prevent div.header from being treated as noise.
        let html = format!(
            r#"<html><body>
            <div class="wrapper">
                <div class="header"><a href="/">Logo</a>
                <div class="content">
                    <h2>FAQ Section</h2>
                    <h3>First question?</h3>
                    <p>{faq}</p>
                </div>
            </div>
        </body></html>"#
        );
        let doc = Html::parse_document(&html);
        let opts = ExtractionOptions::default();
        let result = extract_content(&doc, None, &opts);
        assert!(
            result.markdown.contains("FAQ Section"),
            "h2 missing: header swallowed content"
        );
        assert!(
            result.markdown.contains("First question"),
            "h3 missing: header swallowed content"
        );
    }

    #[test]
    fn visible_text_len_handles_deep_nesting_linearly_and_honors_cancel() {
        let depth = 500;
        let mut html = String::from("<html><body><article>");
        for _ in 0..depth {
            html.push_str("<div>");
        }
        html.push_str("deep text");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</article></body></html>");

        let doc = Html::parse_document(&html);
        let article = doc.select(&ARTICLE_SELECTOR).next().unwrap();
        let start = std::time::Instant::now();
        let len = visible_text_len(article, &HashSet::new());
        assert_eq!(len, "deep text".len());
        assert!(start.elapsed().as_millis() < 200);

        let token = crate::CancelToken::new();
        token.cancel();
        let _scope = crate::cancel::enter(Some(token));
        assert_eq!(visible_text_len(article, &HashSet::new()), 0);
    }
}

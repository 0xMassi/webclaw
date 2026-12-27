//! Post-extraction recovery of announcements, hero paragraphs, section headings,
//! footer CTAs, and structured footer sitemaps.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::LazyLock as Lazy;

use scraper::{ElementRef, Html, Selector};
use tracing::debug;
use url::Url;

use crate::markdown;
use crate::text::{contains_any_ascii_ci, contains_ascii_ci};
use crate::types::Link;

const MAX_RECOVERY_HEADINGS: usize = 100;
const MAX_EYEBROW_SIBLINGS: usize = 8;
const MAX_ANCHOR_CANDIDATES: usize = 200;
const MAX_FOOTER_HEADINGS: usize = 50;
const MAX_FOOTER_LINKS: usize = 500;

static H2_SELECTOR: Lazy<Selector> = static_selector!("h2");
static A_SELECTOR: Lazy<Selector> = static_selector!("a");
static ANNOUNCEMENT_SELECTOR: Lazy<Selector> = static_selector!("[role='region'][aria-label]");
static FOOTER_SELECTOR: Lazy<Selector> = static_selector!("footer");
static FOOTER_HEADING_SELECTOR: Lazy<Selector> = static_selector!("h2, h3, h4, h5, h6");

#[cfg(test)]
thread_local! {
    static SEARCHED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn search(haystack: &str, needle: &str) -> Option<usize> {
    let found = haystack.find(needle);
    #[cfg(test)]
    SEARCHED_BYTES.set(SEARCHED_BYTES.get() + found.unwrap_or(haystack.len()));
    found
}

pub(super) fn is_inside_overlay(element: ElementRef<'_>) -> bool {
    element.ancestors().filter_map(ElementRef::wrap).any(|el| {
        el.value().attr("role") == Some("dialog")
            || el.value().attr("aria-modal") == Some("true")
            || [el.value().attr("id"), el.value().attr("class")]
                .into_iter()
                .flatten()
                .any(|value| {
                    value.split_whitespace().any(|token| {
                        let token = token.to_ascii_lowercase();
                        matches!(
                            token.as_str(),
                            "cookie"
                                | "consent"
                                | "modal"
                                | "overlay"
                                | "modal-overlay"
                                | "modal-dialog"
                                | "popup"
                                | "cookie-banner"
                                | "cookie-consent"
                                | "consent-banner"
                        ) || ["onetrust-", "didomi-", "cookiebot"]
                            .iter()
                            .any(|prefix| token.starts_with(prefix))
                    })
                })
    })
}

/// Recover announcement banners that were stripped as noise.
/// Pattern: `<div role="region" aria-label="Announcement">` with short, meaningful text.
pub(super) fn recover_announcements(
    doc: &Html,
    base_url: Option<&Url>,
    markdown: &mut String,
    links: &mut Vec<Link>,
) {
    let mut recovered = String::new();
    let announcements = doc
        .select(&ANNOUNCEMENT_SELECTOR)
        .filter(|el| {
            el.value()
                .attr("aria-label")
                .is_some_and(|l| contains_ascii_ci(l, "announcement"))
        })
        .take(MAX_ANNOUNCEMENTS);
    for el in announcements {
        let text = el.text().collect::<String>();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() || markdown.contains(&text) || recovered.contains(&text) {
            continue;
        }

        let mut announcement = format!("> **{text}**");
        for a in el.select(&A_SELECTOR) {
            let link_text = a.text().collect::<String>().trim().to_string();
            let href = a
                .value()
                .attr("href")
                .map(|h| markdown::resolve_url(h, base_url))
                .unwrap_or_default();
            if !link_text.is_empty() && !href.is_empty() {
                links.push(Link {
                    text: link_text,
                    href,
                });
            }
        }
        announcement.push_str("\n\n");

        debug!("recovered announcement banner");
        recovered.insert_str(0, &announcement);
    }
    if !recovered.is_empty() {
        markdown.insert_str(0, &recovered);
    }
}

const MAX_ANNOUNCEMENTS: usize = 8;

pub(super) fn recover_hero_paragraph(h1: ElementRef<'_>, markdown: &mut String) {
    let mut node = h1.parent();
    let mut read = None;
    let mut from = 0;
    for _ in 0..4 {
        let Some(parent) = node else { break };
        if !parent.value().is_element() {
            node = parent.parent();
            continue;
        }

        let unread = std::iter::once(parent).chain(
            parent
                .children()
                .filter(|child| Some(child.id()) != read)
                .flat_map(|child| child.descendants()),
        );
        for descendant in unread {
            let Some(el) = ElementRef::wrap(descendant) else {
                continue;
            };
            if el.value().name() != "p" || is_inside_overlay(el) {
                continue;
            }
            let text = el
                .text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if text.len() < 40 || text.len() > 300 {
                continue;
            }
            if let Some(at) = search(&markdown[from..], &text) {
                from += at;
                continue;
            }
            if let Some(at) = search(markdown, &text) {
                from = at;
                continue;
            }
            debug!(text = text.as_str(), "recovered hero paragraph");
            let insert = format!("\n{text}\n");
            if let Some(pos) = markdown.find('\n') {
                markdown.insert_str(pos + 1, &insert);
            } else {
                markdown.push_str(&insert);
            }
            return;
        }
        read = Some(parent.id());
        node = parent.parent();
    }
}

pub(super) fn recover_section_headings(doc: &Html, markdown: &mut String) {
    let mut absent = HashSet::new();
    for h2 in doc.select(&H2_SELECTOR).take(MAX_RECOVERY_HEADINGS) {
        let h2_text = h2.text().collect::<String>().trim().to_string();
        if h2_text.is_empty() || find_content_position(markdown, &h2_text).is_some() {
            continue;
        }

        if is_inside_structural_noise(h2) {
            continue;
        }

        if let Some(pos) = find_sibling_anchor(h2, markdown, &mut absent) {
            debug!(
                heading = h2_text.as_str(),
                "recovered stripped section heading"
            );
            let line_start = markdown[..pos].rfind('\n').map_or(0, |p| p + 1);
            let insert_pos = walk_back_past_orphans(markdown, line_start);
            let heading_md = format!("## {h2_text}\n\n");
            markdown.insert_str(insert_pos, &heading_md);
            absent.retain(|text: &String| !heading_md.contains(text.as_str()));
        }
    }

    let mut plain_md = strip_md_formatting(markdown);
    for h2 in doc.select(&H2_SELECTOR).take(MAX_RECOVERY_HEADINGS) {
        let h2_text = h2.text().collect::<String>().trim().to_string();
        if h2_text.is_empty() || find_content_position(markdown, &h2_text).is_none() {
            continue;
        }

        let mut preceding: Vec<_> = h2
            .prev_siblings()
            .filter_map(ElementRef::wrap)
            .take(MAX_EYEBROW_SIBLINGS)
            .collect();
        preceding.reverse();
        for child_el in preceding {
            if child_el.value().name() != "p" {
                continue;
            }
            let p_text = child_el.text().collect::<String>().trim().to_string();
            if p_text.is_empty() || p_text.len() > 80 || p_text.starts_with('/') {
                continue;
            }
            if plain_md.contains(&p_text) {
                continue;
            }
            if let Some(pos) = find_content_position(markdown, &h2_text) {
                let line_start = markdown[..pos].rfind('\n').map_or(0, |p| p + 1);
                markdown.insert_str(line_start, &format!("*{p_text}*\n\n"));
                plain_md = strip_md_formatting(markdown);
                debug!(eyebrow = p_text.as_str(), "recovered eyebrow text");
            }
        }
    }
}

fn find_sibling_anchor(
    heading: ElementRef<'_>,
    markdown: &str,
    absent: &mut HashSet<String>,
) -> Option<usize> {
    let heading_text = heading.text().collect::<String>();
    let section = heading
        .ancestors()
        .filter_map(ElementRef::wrap)
        .find(|el| matches!(el.value().name(), "section" | "article" | "main" | "body"))?;
    let candidates = section
        .descendants()
        .filter_map(ElementRef::wrap)
        .filter(|el| matches!(el.value().name(), "p" | "h3" | "h4"))
        .take(MAX_ANCHOR_CANDIDATES);
    for el in candidates {
        let text = el
            .text()
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.len() <= 15 || heading_text.contains(&text) || absent.contains(&text) {
            continue;
        }
        if search(markdown, &text).is_none() {
            absent.insert(text);
        } else if let Some(pos) = find_content_position(markdown, &text) {
            return Some(pos);
        }
    }
    None
}

/// Recover CTA (call-to-action) links and headings from footer sections.
/// Many sites have a "hero" CTA block in the footer with documentation links
/// or signup prompts. These are valuable content, not navigational noise.
pub(super) fn recover_footer_cta(
    doc: &Html,
    base_url: Option<&Url>,
    markdown: &mut String,
    links: &mut Vec<Link>,
) {
    for footer in doc.select(&FOOTER_SELECTOR) {
        for h2 in footer.select(&H2_SELECTOR).take(MAX_FOOTER_HEADINGS) {
            let h2_text = h2.text().collect::<String>().trim().to_string();
            if h2_text.is_empty() || markdown.contains(&h2_text) {
                continue;
            }
            if h2_text.eq_ignore_ascii_case("footer")
                || h2_text.eq_ignore_ascii_case("navigation")
                || h2_text.eq_ignore_ascii_case("site map")
            {
                continue;
            }
            if let Some(class) = h2.value().attr("class")
                && contains_any_ascii_ci(class, &["sr-only", "visually-hidden", "screen-reader"])
            {
                continue;
            }

            debug!(heading = h2_text.as_str(), "recovered footer CTA heading");
            let _ = write!(markdown, "\n\n## {h2_text}\n\n");
        }

        for a in footer.select(&A_SELECTOR).take(MAX_FOOTER_LINKS) {
            let href = match a.value().attr("href") {
                Some(h) => markdown::resolve_url(h, base_url),
                None => continue,
            };
            let text = a.text().collect::<String>().trim().to_string();
            if text.is_empty() || href.is_empty() {
                continue;
            }

            let is_valuable_cta =
                contains_any_ascii_ci(&href, &["docs.", "/docs", "app.", "/app", "api."]);

            if is_valuable_cta && !markdown.contains(&text) {
                debug!(
                    text = text.as_str(),
                    href = href.as_str(),
                    "recovered footer CTA link"
                );
                let _ = write!(markdown, "[{text}]({href})\n\n");
                links.push(Link {
                    text: text.clone(),
                    href: href.clone(),
                });
            }
        }
    }
}

/// Recover structured site navigation from footer when it has organized
/// link categories (Products, Solutions, Resources, etc.). This captures
/// the site's offering structure — useful for LLM queries like "what does
/// this company offer?" Only fires when the footer has 3+ categories.
pub(super) fn recover_footer_sitemap(
    doc: &Html,
    base_url: Option<&Url>,
    markdown: &mut String,
    links: &mut Vec<Link>,
) {
    for footer in doc.select(&FOOTER_SELECTOR) {
        let mut categories: Vec<(String, Vec<(String, String)>)> = Vec::new();

        for heading in footer
            .select(&FOOTER_HEADING_SELECTOR)
            .take(MAX_FOOTER_HEADINGS)
        {
            let heading_text = heading.text().collect::<String>().trim().to_string();
            if heading_text.is_empty() || heading_text.len() > 50 {
                continue;
            }
            if heading_text.eq_ignore_ascii_case("footer") || markdown.contains(&heading_text) {
                continue;
            }

            let cat_links = collect_sibling_links(heading, base_url);
            if cat_links.len() >= 2 && cat_links.len() <= 20 {
                categories.push((heading_text, cat_links));
            }
        }

        if categories.len() < 3 {
            continue;
        }

        let mut sitemap = String::from("\n\n---\n\n");
        for (heading, cat_links) in &categories {
            let names: Vec<&str> = cat_links.iter().map(|(t, _)| t.as_str()).collect();
            let _ = writeln!(sitemap, "**{heading}**: {}", names.join(", "));

            for (text, href) in cat_links {
                links.push(Link {
                    text: text.clone(),
                    href: href.clone(),
                });
            }
        }

        debug!(categories = categories.len(), "recovered footer sitemap");
        markdown.push_str(&sitemap);
    }
}

/// Collect links from the same container as a heading element.
/// Walks up the DOM to find the nearest ancestor that contains <a> elements.
fn collect_sibling_links(heading: ElementRef<'_>, base_url: Option<&Url>) -> Vec<(String, String)> {
    let mut node = heading.parent();
    // Try up to 2 levels (parent, grandparent) to find a link container
    for _ in 0..2 {
        let Some(parent) = node else { break };
        let Some(parent_el) = ElementRef::wrap(parent) else {
            node = parent.parent();
            continue;
        };
        let a_elements: Vec<_> = parent_el.select(&A_SELECTOR).collect();
        if a_elements.len() >= 2 {
            return a_elements
                .into_iter()
                .filter_map(|a| {
                    let text = a.text().collect::<String>().trim().to_string();
                    let href = a
                        .value()
                        .attr("href")
                        .map(|h| markdown::resolve_url(h, base_url));
                    match (text.is_empty(), href) {
                        (false, Some(h))
                            if !h.is_empty()
                                && text.len() > 1
                                && text.len() < 60
                                && !["here", "link", "click", "more"]
                                    .iter()
                                    .any(|w| text.eq_ignore_ascii_case(w)) =>
                        {
                            Some((text, h))
                        }
                        _ => None,
                    }
                })
                .collect();
        }
        node = parent.parent();
    }
    Vec::new()
}

/// Walk backwards from `pos` in markdown, skipping blank lines and short
/// orphan lines (<=25 chars, likely stat numbers or labels) that belong to
/// the same section. Stops at headings, long content lines, or start of string.
fn walk_back_past_orphans(markdown: &str, mut pos: usize) -> usize {
    loop {
        if pos == 0 {
            break;
        }
        // Find the previous line
        let prev_end = pos.saturating_sub(1); // skip the \n
        let prev_start = markdown[..prev_end].rfind('\n').map_or(0, |p| p + 1);
        let prev_line = markdown[prev_start..prev_end].trim();

        if prev_line.is_empty() {
            pos = prev_start;
            continue;
        }
        if prev_line.starts_with('#') || prev_line.starts_with('>') || prev_line.len() > 25 {
            break;
        }
        // Short non-structural line — likely a stat number, include it
        pos = prev_start;
    }
    pos
}

/// Quick strip of markdown bold/italic markers for plain-text comparison.
fn strip_md_formatting(md: &str) -> String {
    md.replace("**", "").replace('*', "")
}

pub(super) fn find_content_position(markdown: &str, needle: &str) -> Option<usize> {
    let bytes = markdown.as_bytes();
    let last_link_close = markdown.rfind("](");
    let (mut scanned, mut last_bang, mut last_paren) = (0, None, None);
    let mut search_from = 0;
    while let Some(pos) = search(&markdown[search_from..], needle) {
        let abs_pos = search_from + pos;
        for i in scanned..abs_pos {
            if bytes[i] == b')' {
                last_paren = Some(i);
            }
            if i > 0 && bytes[i - 1] == b'!' && bytes[i] == b'[' {
                last_bang = Some(i);
            }
        }
        scanned = abs_pos;
        let inside_image = last_bang.is_some_and(|b| last_paren.is_none_or(|p| b > p))
            && last_link_close.is_some_and(|c| c >= abs_pos);
        if !inside_image {
            return Some(abs_pos);
        }
        search_from = abs_pos + needle.len();
    }
    None
}

/// Check if an element is inside a structural noise tag (nav, aside, footer, header).
/// Unlike class-based noise (e.g., <div class="header">), these are strong signals
/// that the content is genuinely non-content and should NOT be recovered.
const STRUCTURAL_NOISE_TAGS: &[&str] = &["nav", "aside", "footer", "header"];

fn is_inside_structural_noise(el: ElementRef<'_>) -> bool {
    let mut node = el.parent();
    while let Some(parent) = node {
        if let Some(parent_el) = ElementRef::wrap(parent) {
            let tag = parent_el.value().name();
            if STRUCTURAL_NOISE_TAGS.contains(&tag) && !crate::noise::holds_main_landmark(parent_el)
            {
                return true;
            }
            if crate::noise::is_consent(parent_el) {
                return true;
            }
            if let Some(role) = parent_el.value().attr("role")
                && (role == "navigation" || role == "contentinfo")
            {
                return true;
            }
        }
        node = parent.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hero_paragraph_reads_the_markdown_once_in_order() {
        let paragraphs: Vec<String> = (0..500)
            .map(|i| format!("Paragraph number {i} is long enough to be a tagline."))
            .collect();
        let doc = Html::parse_document(&format!(
            "<div><header><h1>Title</h1></header><p>{}</p></div>",
            paragraphs.join("</p><p>")
        ));
        let kept = format!("# Title\n\n{}\n", paragraphs.join("\n\n"));
        let mut markdown = kept.clone();
        SEARCHED_BYTES.set(0);
        for h1 in doc.select(&Selector::parse("h1").unwrap()) {
            recover_hero_paragraph(h1, &mut markdown);
        }
        assert_eq!(markdown, kept);
        let passes = SEARCHED_BYTES.get() / kept.len();
        assert!(passes <= 2, "read the markdown {passes} times");
    }

    #[test]
    fn missing_headings_search_for_each_candidate_once() {
        for open in ["", "<section>"] {
            let body: String = (0..100)
                .map(|i| format!("{open}<h2>Topic {i}</h2><p>Entry <b>number {i}</b> is here</p>"))
                .collect();
            let doc = Html::parse_document(&format!("<main>{body}</main>"));
            let kept = "Nothing on this line matches the page.\n\n".repeat(50);
            let mut markdown = kept.clone();
            SEARCHED_BYTES.set(0);
            recover_section_headings(&doc, &mut markdown);
            assert_eq!(markdown, kept);
            let passes = SEARCHED_BYTES.get() / kept.len();
            assert!(passes <= 300, "read the markdown {passes} times");
        }
    }

    #[test]
    fn recovered_heading_can_become_the_anchor_of_a_later_one() {
        let doc = Html::parse_document(
            "<main><h2>First heading</h2><h2>The quarterly report in full</h2>\
             <h2>Last heading</h2><p>The quarterly report</p><p>Body text that was kept</p></main>",
        );
        let mut markdown = String::from("Body text that was kept\n");
        recover_section_headings(&doc, &mut markdown);
        assert_eq!(
            markdown,
            "## First heading\n## Last heading\n\n## The quarterly report in full\n\n\nBody text that was kept\n"
        );
    }
}

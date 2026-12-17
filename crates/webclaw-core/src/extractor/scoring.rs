//! Readability-style candidate node scoring and single-pass subtree statistics.

use std::collections::HashMap;
use std::sync::LazyLock as Lazy;

use ego_tree::NodeId;
use scraper::{ElementRef, Html, Selector};
use tracing::debug;

use crate::noise;
use crate::text::contains_any_ascii_ci;

static CANDIDATE_SELECTOR: Lazy<Selector> =
    static_selector!("article, main, [role='main'], div, section, td");

/// Score each candidate node and return the best one.
pub(super) fn find_best_node(doc: &Html) -> Option<ElementRef<'_>> {
    let stats = subtree_stats(doc);
    let _noise = noise::cache_scope();
    let mut best: Option<(ElementRef<'_>, f64)> = None;

    for candidate in doc.select(&CANDIDATE_SELECTOR) {
        if crate::cancel::requested() {
            return None;
        }
        if noise::cached_is_noise(candidate) || noise::is_noise_descendant(candidate) {
            continue;
        }

        let score = score_node(candidate, &stats);

        if score > 0.0 && best.as_ref().is_none_or(|(_, s)| score > *s) {
            best = Some((candidate, score));
        }
    }

    best.map(|(el, score)| {
        debug!(score, tag = el.value().name(), "best content candidate");
        el
    })
}

#[derive(Clone, Copy, Default)]
struct SubtreeStats {
    text_len: usize,
    paragraphs: usize,
    link_text_len: usize,
}

fn subtree_stats(doc: &Html) -> HashMap<NodeId, SubtreeStats> {
    let mut stats: HashMap<NodeId, SubtreeStats> = HashMap::new();
    for edge in doc.tree.root().traverse() {
        let ego_tree::iter::Edge::Close(node) = edge else {
            continue;
        };
        let Some(element) = node.value().as_element() else {
            continue;
        };
        let mut own = SubtreeStats::default();
        for child in node.children() {
            if let Some(text) = child.value().as_text() {
                own.text_len += text.len();
            } else if let Some(c) = stats.get(&child.id()) {
                own.text_len += c.text_len;
                own.paragraphs += c.paragraphs;
                own.link_text_len += c.link_text_len;
            }
        }
        match element.name() {
            "p" => own.paragraphs += 1,
            "a" => own.link_text_len += own.text_len,
            _ => {}
        }
        stats.insert(node.id(), own);
    }
    stats
}

fn score_node(el: ElementRef<'_>, stats: &HashMap<NodeId, SubtreeStats>) -> f64 {
    let subtree = stats.get(&el.id()).copied().unwrap_or_default();
    let tag = el.value().name();
    let text_len = subtree.text_len as f64;

    if text_len < 50.0 {
        return 0.0;
    }

    let mut score = text_len.ln();

    match tag {
        "article" => score += 50.0,
        "main" => score += 50.0,
        _ => {}
    }

    if el.value().attr("role") == Some("main") {
        score += 50.0;
    }

    if let Some(class) = el.value().attr("class")
        && contains_any_ascii_ci(class, &["content", "article", "post", "entry"])
    {
        score += 25.0;
    }
    if let Some(id) = el.value().attr("id")
        && contains_any_ascii_ci(id, &["content", "article", "post", "main"])
    {
        score += 25.0;
    }

    let own_paragraph = usize::from(tag == "p");
    score += (subtree.paragraphs - own_paragraph) as f64 * 3.0;

    let own_link = if tag == "a" { subtree.text_len } else { 0 };
    let link_text_len = (subtree.link_text_len - own_link) as f64;

    let is_semantic = matches!(tag, "article" | "main") || el.value().attr("role") == Some("main");

    let link_density = link_text_len / text_len;
    if is_semantic {
        if link_density > 0.7 {
            score *= 0.3;
        } else if link_density > 0.5 {
            score *= 0.5;
        }
    } else if link_density > 0.5 {
        score *= 0.1;
    } else if link_density > 0.3 {
        score *= 0.5;
    }

    score
}

/// Extract content from JSON data islands embedded in `<script>` tags.
///
/// Many modern SPAs (React, Next.js, Nuxt, Remix, Inertia) ship server-rendered
/// page data as JSON inside script tags or inline state rather than in visible
/// DOM elements — or replace SSR tables with virtualized viewports in Chrome.
/// This module walks those validated payloads and recovers missing text and
/// structured records cleanly without running a browser.
mod records;

#[cfg(all(feature = "quickjs", not(target_arch = "wasm32")))]
pub(crate) use records::is_rsc_readable_text;

use std::fmt::Write as _;
use std::sync::LazyLock as Lazy;

use scraper::{Html, Selector};
use tracing::debug;

#[cfg(test)]
use crate::structured_data;
use crate::text::find_ascii_ci;

static SCRIPT_JSON_SELECTOR: Lazy<Selector> = static_selector!("script[type='application/json']");
static PAGE_PROPS_SELECTOR: Lazy<Selector> = static_selector!("[data-page]");

/// Below this word count, try full data-island recovery (prose, JSON-LD,
/// RSC flight data, inline state, and record tables).
/// Above this word count, only recover anchored missing rows from virtualized
/// record tables (e.g. Chrome showing 15 viewport rows while `__NEXT_DATA__`
/// contains all 50).
pub(crate) const SPARSE_THRESHOLD: usize = 500;

/// Cap total extracted chunks to bound memory and CPU on adversarial inputs.
const MAX_CHUNKS: usize = 1000;

/// Fast, allocation-free check for whether raw HTML contains any known embedded
/// structured-data island (`__NEXT_DATA__`, `__NUXT_DATA__`, `application/json`,
/// `application/ld+json`, `data-page=`, Next.js RSC `self.__next_f`, Remix,
/// Apollo, or initial state assignments).
pub fn has_embedded_data_island(html: &str) -> bool {
    const EXACT_MARKERS: [&str; 14] = [
        "__NEXT_DATA__",
        "__NUXT_DATA__",
        "data-page=",
        "__next_f.push(",
        "window.__remixContext",
        "window.__reactRouterContext",
        "window.__APOLLO_STATE__",
        "window.__INITIAL_STATE__",
        "window.__PRELOADED_STATE__",
        "window.__REACT_QUERY_STATE__",
        "window.__TANSTACK_QUERY_STATE__",
        "window.__RELAY_STORE__",
        "window.__PREACT_DATA__",
        "window.__NUXT__",
    ];
    EXACT_MARKERS.iter().any(|m| html.contains(m))
        || find_ascii_ci(html, "application/ld+json").is_some()
        || find_ascii_ci(html, "application/json").is_some()
}

/// A chunk of text extracted from a JSON data island, with optional heading.
#[derive(Debug)]
struct TextChunk {
    heading: Option<String>,
    body: String,
}

/// Try to extract missing content from embedded data islands, reusing
/// already-parsed `structured_data` items (JSON-LD, `__NEXT_DATA__`,
/// `__NUXT_DATA__`, Remix, Apollo/initial state, Inertia `[data-page]`) so
/// large JSON blobs are never parsed twice in a single extraction pass.
pub fn try_extract_with_structured(
    doc: &Html,
    html: &str,
    dom_word_count: usize,
    existing_markdown: &str,
    structured_data: &[serde_json::Value],
) -> Option<String> {
    if !has_embedded_data_island(html) {
        return None;
    }

    let mut existing_lower = existing_markdown.to_lowercase();
    let sparse = dom_word_count < SPARSE_THRESHOLD;

    if !sparse {
        return try_extract_virtualized_tables(doc, &existing_lower, structured_data);
    }

    let mut all_chunks: Vec<TextChunk> = Vec::new();
    let mut table_sections: Vec<String> = Vec::new();
    const MAX_SPARSE_TABLES: usize = 6;

    // 1. Walk already-parsed structured data islands (Next.js __NEXT_DATA__,
    //    Nuxt 3 resolved __NUXT_DATA__, Remix, Apollo/Initial state, Inertia)
    //    without re-parsing them.
    for val in structured_data {
        // Schema.org JSON-LD blocks are rendered with dedicated typed formatting below.
        if val.get("@context").is_some() || val.get("@type").is_some() {
            continue;
        }
        if table_sections.len() < MAX_SPARSE_TABLES {
            table_sections.extend(records::extract_record_tables(val, &existing_lower, false));
            table_sections.truncate(MAX_SPARSE_TABLES);
        }
        if all_chunks.len() < MAX_CHUNKS {
            walk_json(val, &mut all_chunks, 0);
        }
    }

    // 2. Remaining <script type="application/json"> islands not already in
    //    structured_data (e.g. Airbnb data-deferred-state-*, Contentful embeds).
    for script in doc.select(&SCRIPT_JSON_SELECTOR) {
        let script_id = script.value().attr("id").unwrap_or("");
        if script_id == "__NEXT_DATA__"
            || script_id == "__NUXT_DATA__"
            || is_configuration_key(script_id)
        {
            continue;
        }
        if all_chunks.len() >= MAX_CHUNKS && table_sections.len() >= MAX_SPARSE_TABLES {
            break;
        }

        let json_text = script.text().collect::<String>();
        if json_text.len() < 50 {
            continue;
        }

        let Ok(value) = serde_json::from_str::<serde_json::Value>(&json_text) else {
            continue;
        };

        if table_sections.len() < MAX_SPARSE_TABLES {
            table_sections.extend(records::extract_record_tables(
                &value,
                &existing_lower,
                false,
            ));
            table_sections.truncate(MAX_SPARSE_TABLES);
        }

        if all_chunks.len() < MAX_CHUNKS {
            let mut chunks = Vec::new();
            walk_json(&value, &mut chunks, 0);

            if !chunks.is_empty() {
                debug!(
                    script_id,
                    data_target = script.value().attr("data-target").unwrap_or(""),
                    chunks = chunks.len(),
                    "extracted text from data island"
                );
                all_chunks.extend(chunks);
            }
        }
    }

    // 3. Inertia.js [data-page] props (walk_props strips embedded HTML fragments)
    for root in doc.select(&PAGE_PROPS_SELECTOR) {
        let Some(props) = root
            .value()
            .attr("data-page")
            .and_then(|page| serde_json::from_str::<serde_json::Value>(page).ok())
            .and_then(|mut page| page.get_mut("props").map(serde_json::Value::take))
        else {
            continue;
        };
        if table_sections.len() < MAX_SPARSE_TABLES {
            table_sections.extend(records::extract_record_tables(
                &props,
                &existing_lower,
                false,
            ));
            table_sections.truncate(MAX_SPARSE_TABLES);
        }
        walk_props(&props, &mut all_chunks, 0);
    }

    // Enforce limit after collecting from all JSON sources
    all_chunks.truncate(MAX_CHUNKS);

    // Dedup: remove chunks whose text already appears in DOM markdown
    let mut seen = std::collections::HashSet::new();
    all_chunks.retain(|c| {
        let key = if !c.body.is_empty() {
            c.body.as_str()
        } else if let Some(ref h) = c.heading {
            h.as_str()
        } else {
            return false;
        };
        if !seen.insert(key.to_string()) {
            return false;
        }
        !existing_lower.contains(&key.to_lowercase())
    });

    let mut md = String::new();
    for chunk in &all_chunks {
        if let Some(ref h) = chunk.heading {
            let _ = write!(md, "\n## {h}\n\n");
        }
        md.push_str(&chunk.body);
        md.push_str("\n\n");
    }

    let mut seen_tables = std::collections::HashSet::new();
    for table in &table_sections {
        if seen_tables.insert(table.as_str()) {
            md.push_str(table);
            md.push('\n');
        }
    }

    // 4. Schema.org JSON-LD fallback (reusing already-parsed structured_data!)
    if !md.is_empty() {
        existing_lower.push('\n');
        existing_lower.push_str(&md.to_lowercase());
    }
    if let Some(ld_md) =
        records::extract_json_ld_markdown_from_items(structured_data, &existing_lower)
    {
        if !md.is_empty() {
            md.push('\n');
        }
        existing_lower.push('\n');
        existing_lower.push_str(&ld_md.to_lowercase());
        md.push_str(&ld_md);
        md.push('\n');
    }

    // 5. Next.js App Router RSC flight payloads (pure Rust, no QuickJS)
    if let Some(rsc_md) = records::extract_rsc_markdown(html, &existing_lower) {
        if !md.is_empty() {
            md.push('\n');
        }
        md.push_str(&rsc_md);
        md.push('\n');
    }

    let md = md.trim().to_string();
    if md.is_empty() {
        None
    } else {
        debug!(chars = md.len(), "data island content recovered");
        Some(md)
    }
}

/// Convenience wrapper for callers/tests that don't pass pre-parsed `structured_data`.
#[cfg(test)]
pub fn try_extract(
    doc: &Html,
    html: &str,
    dom_word_count: usize,
    existing_markdown: &str,
) -> Option<String> {
    let mut sd = structured_data::extract_json_ld(html);
    sd.extend(structured_data::extract_next_data(html));
    sd.extend(structured_data::extract_nuxt_data(html));
    sd.extend(structured_data::extract_remix_context(html));
    sd.extend(structured_data::extract_inline_state(html));
    try_extract_with_structured(doc, html, dom_word_count, existing_markdown, &sd)
}

/// Recover missing rows from large entity record tables when the rendered DOM
/// already has >= `SPARSE_THRESHOLD` words (e.g. virtualized tables in Chrome
/// where only ~15 viewport rows are mounted in DOM while `__NEXT_DATA__` holds
/// the full 50-row dataset).
fn try_extract_virtualized_tables(
    doc: &Html,
    existing_lower: &str,
    structured_data: &[serde_json::Value],
) -> Option<String> {
    let mut tables = Vec::new();
    for val in structured_data {
        if tables.len() >= 2 {
            break;
        }
        if val.get("@context").is_some() || val.get("@type").is_some() {
            continue;
        }
        tables.extend(records::extract_record_tables(val, existing_lower, true));
    }
    for script in doc.select(&SCRIPT_JSON_SELECTOR) {
        if tables.len() >= 2 {
            break;
        }
        let script_id = script.value().attr("id").unwrap_or("");
        if script_id == "__NEXT_DATA__"
            || script_id == "__NUXT_DATA__"
            || is_configuration_key(script_id)
        {
            continue;
        }
        let json_text = script.text().collect::<String>();
        if json_text.len() < 500 {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&json_text) else {
            continue;
        };
        tables.extend(records::extract_record_tables(&value, existing_lower, true));
    }
    tables.truncate(2);
    if tables.is_empty() {
        return None;
    }
    debug!(
        tables = tables.len(),
        "recovered missing rows from virtualized data island table"
    );
    Some(tables.join("\n").trim().to_string())
}

/// Application dictionaries and instrumentation are not page content.
/// Zero-allocation ASCII check (called on every JSON key in large data islands).
pub(crate) fn is_configuration_key(key: &str) -> bool {
    let key = key.trim_matches('_');
    const CONFIG_KEYS: [&str; 22] = [
        "i18n",
        "translations",
        "dictionary",
        "telemetry",
        "initiali18nstore",
        "delayinitiali18nstore",
        "nexti18next",
        "privacy_config",
        "npm_package_config",
        "region_config",
        "metricscontext",
        "gapageviewprops",
        "namespacesrequired",
        "featureflags",
        "experimentcode",
        "data-linaria-css",
        "data-web-worker-manifest",
        "data-initializer-bootstrap",
        "data-injector-instances",
        "data-is-async-scripts",
        "data-flagger_cdn_experiments",
        "webpack",
    ];
    CONFIG_KEYS.iter().any(|k| key.eq_ignore_ascii_case(k))
        || (key.len() >= 12 && key.as_bytes()[..12].eq_ignore_ascii_case(b"data-flagger"))
}

/// Recursively walk a JSON value and extract text content.
fn walk_json(value: &serde_json::Value, chunks: &mut Vec<TextChunk>, depth: usize) {
    if depth > 15 {
        return;
    }

    match value {
        serde_json::Value::Object(map) => {
            // Contentful rich text node: { "nodeType": "...", "content": [...] }
            if let Some(node_type) = map.get("nodeType").and_then(|v| v.as_str())
                && let Some(text) = extract_contentful_node(map, node_type)
            {
                chunks.push(text);
                return;
            }

            // CMS-style entry with heading + subheading/description
            if is_cms_entry(map)
                && let Some(chunk) = extract_cms_entry(map)
            {
                chunks.push(chunk);
                return;
            }

            // Quote/testimonial pattern
            if let Some(chunk) = extract_quote(map) {
                chunks.push(chunk);
                return;
            }

            // Extract orphaned content strings from known field names
            // before recursing (they won't be caught by CMS/quote patterns)
            extract_orphan_texts(map, chunks);

            // Recurse into all values, skipping image/media/asset fields
            for (key, v) in map {
                if is_media_key(key) || is_configuration_key(key) {
                    continue;
                }
                walk_json(v, chunks, depth + 1);
            }
        }
        serde_json::Value::Array(arr) => {
            // Check for stat-style string arrays (e.g., ["100M+ users", "#1 rated"])
            let content_strings: Vec<&str> = arr
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|s| s.len() > 10 && s.contains(' '))
                .collect();
            if content_strings.len() >= 2 {
                let body = content_strings.join(" | ");
                chunks.push(TextChunk {
                    heading: None,
                    body,
                });
                return;
            }

            for v in arr {
                walk_json(v, chunks, depth + 1);
            }
        }
        _ => {}
    }
}

fn walk_props(value: &serde_json::Value, chunks: &mut Vec<TextChunk>, depth: usize) {
    if depth > 15 || chunks.len() >= MAX_CHUNKS {
        return;
    }
    match value {
        serde_json::Value::String(text) => {
            let text = if text.contains('<') {
                Html::parse_fragment(text)
                    .root_element()
                    .text()
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                text.clone()
            };
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if is_content_text(&text) {
                chunks.push(TextChunk {
                    heading: None,
                    body: text,
                });
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                walk_props(item, chunks, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, v) in map {
                if !is_media_key(key) && !is_configuration_key(key) {
                    walk_props(v, chunks, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// Extract text from a Contentful rich text node.
/// Handles: document, paragraph, heading-1..6, blockquote, etc.
fn extract_contentful_node(
    map: &serde_json::Map<String, serde_json::Value>,
    node_type: &str,
) -> Option<TextChunk> {
    match node_type {
        "document" => {
            // Top-level document — collect children
            let content = map.get("content")?.as_array()?;
            let mut parts = Vec::new();
            for child in content {
                if let Some(obj) = child.as_object()
                    && let Some(nt) = obj.get("nodeType").and_then(|v| v.as_str())
                    && let Some(chunk) = extract_contentful_node(obj, nt)
                {
                    if let Some(h) = &chunk.heading {
                        parts.push(format!("## {h}"));
                    }
                    if !chunk.body.is_empty() {
                        parts.push(chunk.body);
                    }
                }
            }
            if parts.is_empty() {
                return None;
            }
            Some(TextChunk {
                heading: None,
                body: parts.join("\n\n"),
            })
        }
        "paragraph" | "text" => {
            let text = collect_text_content(map);
            if is_content_text(&text) {
                Some(TextChunk {
                    heading: None,
                    body: text,
                })
            } else {
                None
            }
        }
        nt if nt.starts_with("heading-") => {
            let text = collect_text_content(map);
            if text.is_empty() {
                None
            } else {
                Some(TextChunk {
                    heading: Some(text),
                    body: String::new(),
                })
            }
        }
        "blockquote" => {
            let text = collect_text_content(map);
            if is_content_text(&text) {
                Some(TextChunk {
                    heading: None,
                    body: format!("> {text}"),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Recursively collect plain text from a Contentful rich text node tree.
fn collect_text_content(map: &serde_json::Map<String, serde_json::Value>) -> String {
    let mut text = String::new();

    if let Some(v) = map.get("value").and_then(|v| v.as_str()) {
        text.push_str(v);
    }

    if let Some(content) = map.get("content").and_then(|v| v.as_array()) {
        for child in content {
            if let Some(child_map) = child.as_object() {
                let child_text = collect_text_content(child_map);
                text.push_str(&child_text);
            }
        }
    }

    text.trim().to_string()
}

/// Check if a JSON object looks like a CMS entry with heading + description.
fn is_cms_entry(map: &serde_json::Map<String, serde_json::Value>) -> bool {
    let has_heading =
        map.contains_key("heading") || map.contains_key("title") || map.contains_key("headline");
    let has_body = map.contains_key("description")
        || map.contains_key("subheading")
        || map.contains_key("body")
        || map.contains_key("text");
    has_heading && has_body
}

/// Extract heading + body from a CMS-style entry.
fn extract_cms_entry(map: &serde_json::Map<String, serde_json::Value>) -> Option<TextChunk> {
    let heading = extract_text_field(map, "heading")
        .or_else(|| extract_text_field(map, "title"))
        .or_else(|| extract_text_field(map, "headline"))
        .filter(|h| !is_cms_internal_title(h) && h.len() > 5)?;

    let body = extract_text_field(map, "description")
        .or_else(|| extract_text_field(map, "subheading"))
        .or_else(|| extract_text_field(map, "body"))
        .or_else(|| extract_text_field(map, "text"))
        .unwrap_or_default();

    if !is_content_text(&heading) && !is_content_text(&body) {
        return None;
    }

    Some(TextChunk {
        heading: Some(heading),
        body,
    })
}

/// Extract a quote/testimonial from a JSON object.
fn extract_quote(map: &serde_json::Map<String, serde_json::Value>) -> Option<TextChunk> {
    let quote =
        extract_text_field(map, "quote").or_else(|| extract_text_field(map, "quoteText"))?;
    if !is_content_text(&quote) {
        return None;
    }

    let attribution = extract_text_field(map, "position")
        .or_else(|| extract_text_field(map, "author"))
        .or_else(|| extract_text_field(map, "name"))
        .unwrap_or_default();

    let body = if attribution.is_empty() {
        format!("> {quote}")
    } else {
        format!("> {quote}\n> — {attribution}")
    };

    Some(TextChunk {
        heading: None,
        body,
    })
}

/// Extract standalone content strings from known field names that weren't
/// caught by the CMS entry or quote patterns. These are body/description/
/// subheading/eyebrow fields on objects that lack a paired heading, or
/// headline fields on objects that lack a body.
fn extract_orphan_texts(
    map: &serde_json::Map<String, serde_json::Value>,
    chunks: &mut Vec<TextChunk>,
) {
    const BODY_KEYS: &[&str] = &["body", "description", "subheading", "eyebrow", "children"];
    const HEADING_KEYS: &[&str] = &["heading", "title", "headline"];

    // Don't extract if this object was already handled as a CMS entry
    if is_cms_entry(map) {
        return;
    }

    // Try extracting a standalone heading (without body)
    for key in HEADING_KEYS {
        if let Some(text) = extract_text_field(map, key)
            && is_content_text(&text)
        {
            chunks.push(TextChunk {
                heading: Some(text),
                body: String::new(),
            });
            return;
        }
    }

    // Try extracting a standalone body field
    for key in BODY_KEYS {
        if let Some(text) = extract_text_field(map, key)
            && is_content_text(&text)
        {
            chunks.push(TextChunk {
                heading: None,
                body: text,
            });
            return;
        }
    }
}

/// Extract a text value from a JSON field, handling both plain strings and
/// Contentful rich text objects.
fn extract_text_field(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<String> {
    let value = map.get(key)?;

    // Plain string
    if let Some(s) = value.as_str() {
        let s = s.trim().to_string();
        return if s.is_empty() { None } else { Some(s) };
    }

    // Contentful rich text object: { "content": [{ "content": [{ "value": "..." }] }] }
    if let Some(obj) = value.as_object() {
        let text = collect_text_content(obj);
        return if text.is_empty() { None } else { Some(text) };
    }

    None
}

/// JSON keys that hold image/media/asset data — skip recursing into these
/// to avoid extracting CMS alt text as content. Zero-allocation ASCII check.
pub(crate) fn is_media_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("alt")
        || key.eq_ignore_ascii_case("src")
        || key.eq_ignore_ascii_case("url")
        || key.eq_ignore_ascii_case("href")
        || find_ascii_ci(key, "image").is_some()
        || find_ascii_ci(key, "poster").is_some()
        || find_ascii_ci(key, "video").is_some()
        || find_ascii_ci(key, "thumbnail").is_some()
        || find_ascii_ci(key, "icon").is_some()
        || find_ascii_ci(key, "logo").is_some()
}

/// CMS internal titles like "/home Customer Stories: Logo" or
/// "Copilot agent mode hero poster desktop" are editorial labels, not user-facing text.
fn is_cms_internal_title(s: &str) -> bool {
    // Contentful path-style titles
    if s.starts_with("/home ") || s.starts_with("/page ") {
        return true;
    }
    // Titles that look like asset/component labels (short words, no sentence structure)
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.len() >= 3 {
        let has_label_keyword = words
            .iter()
            .any(|w| ["poster", "logo", "image", "icon", "asset", "thumbnail"].contains(w));
        if has_label_keyword {
            return true;
        }
    }
    false
}

/// Heuristic: is this string actual content (not an ID, URL, class name, etc.)?
pub(crate) fn is_content_text(s: &str) -> bool {
    let s = s.trim();
    if s.len() < 15 {
        return false;
    }
    if s.starts_with("http") || s.starts_with('/') || s.starts_with('{') || s.starts_with('[') {
        return false;
    }
    if !s.contains(' ') {
        return false;
    }
    let alnum_ratio = s.chars().filter(|c| c.is_alphanumeric()).count() as f64 / s.len() as f64;
    alnum_ratio >= 0.6
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_page_props_from_a_data_page_root() {
        let html = r#"<html><body><div id="app" data-page="{&quot;component&quot;:&quot;SectorsSingleView&quot;,&quot;props&quot;:{&quot;sector&quot;:{&quot;header&quot;:&quot;We help education providers engage their community and improve learning outcomes.&quot;,&quot;overview&quot;:&quot;No two schools or students are the same, so digital platforms in education have to be built around them.&quot;}},&quot;url&quot;:&quot;/sectors/education&quot;}"></div><script src="/app.js"></script></body></html>"#;
        let result = crate::extract(html, Some("https://example.com/sectors/education")).unwrap();
        assert!(
            result
                .content
                .markdown
                .contains("No two schools or students are the same"),
            "{}",
            result.content.markdown
        );
        assert!(crate::quality::content_issue(&result).is_none());
    }

    #[test]
    fn extracts_contentful_rich_text() {
        let html = r#"<html><body>
        <script type="application/json" data-target="react-app.embeddedData">
        {"payload":{"contentfulRawJsonResponse":{"includes":{"Entry":[
            {"fields":{
                "heading":"Ship faster with secure CI/CD",
                "subheading":{"content":[{"content":[{"value":"Automate builds, tests, and deployments."}]}]}
            }},
            {"fields":{
                "heading":"Built-in application security",
                "description":{"content":[{"content":[{"value":"Use AI to find and fix vulnerabilities so your team can ship more secure software faster."}]}]}
            }}
        ]}}}}
        </script>
        </body></html>"#;

        let doc = Html::parse_document(html);
        let result = try_extract(&doc, html, 0, "").unwrap();

        assert!(result.contains("Ship faster with secure CI/CD"));
        assert!(result.contains("Automate builds, tests, and deployments"));
        assert!(result.contains("Built-in application security"));
        assert!(result.contains("find and fix vulnerabilities"));
    }

    #[test]
    fn skips_when_dom_has_enough_content() {
        let html = r#"<html><body>
        <script type="application/json">{"heading":"Foo","description":"Some long description here."}</script>
        </body></html>"#;

        let doc = Html::parse_document(html);
        assert!(try_extract(&doc, html, 500, "").is_none());
    }

    #[test]
    fn skips_non_content_strings() {
        assert!(!is_content_text("abc123"));
        assert!(!is_content_text("https://example.com/foo/bar"));
        assert!(!is_content_text("/home Customer Stories: Logo"));
        assert!(!is_content_text("a1b2c3d4e5f6a1b2c3d4e5f6"));
        assert!(is_content_text(
            "Automate builds, tests, and deployments with CI/CD."
        ));
    }

    #[test]
    fn extracts_quotes() {
        let html = r#"<html><body>
        <script type="application/json">
        {"fields":{"quote":{"content":[{"content":[{"value":"GitHub frees us from maintaining our own infrastructure."}]}]},"position":"CTO at Example Corp"}}
        </script>
        </body></html>"#;

        let doc = Html::parse_document(html);
        let result = try_extract(&doc, html, 0, "").unwrap();
        assert!(result.contains("> GitHub frees us from maintaining our own infrastructure."));
        assert!(result.contains("CTO at Example Corp"));
    }

    #[test]
    fn skips_content_already_in_dom() {
        let html = r#"<html><body>
        <script type="application/json">
        {"fields":{"heading":"Already in DOM heading","description":"This text already appears in the DOM markdown output."}}
        </script>
        </body></html>"#;

        let doc = Html::parse_document(html);
        let existing =
            "# Already in DOM heading\n\nThis text already appears in the DOM markdown output.";
        assert!(try_extract(&doc, html, 10, existing).is_none());
    }

    #[test]
    fn deduplicates_chunks() {
        let html = r#"<html><body>
        <script type="application/json">
        {"a":{"heading":"Same heading here","description":"Same body content across multiple entries."},
         "b":{"heading":"Same heading here","description":"Same body content across multiple entries."}}
        </script>
        </body></html>"#;

        let doc = Html::parse_document(html);
        let result = try_extract(&doc, html, 0, "").unwrap();
        // Should appear only once
        assert_eq!(
            result
                .matches("Same body content across multiple entries")
                .count(),
            1
        );
    }

    #[test]
    fn recovers_missing_rows_from_virtualized_table_even_above_sparse_threshold() {
        let html = r#"<html><body>
        <script id="__NEXT_DATA__" type="application/json">
        {"props":{"pageProps":{"protocols":[
            {"name":"Lido","category":"Liquid Staking","tvl":{"default":{"tvl":13790000000.0}},"rank":1},
            {"name":"Aave","category":"Lending","tvl":{"default":{"tvl":13370000000.0}},"rank":2},
            {"name":"EigenLayer","category":"Restaking","tvl":{"default":{"tvl":9800000000.0}},"rank":3},
            {"name":"EtherFi","category":"Liquid Restaking","tvl":{"default":{"tvl":6200000000.0}},"rank":4},
            {"name":"Pendle","category":"Yield","tvl":{"default":{"tvl":4500000000.0}},"rank":5},
            {"name":"Ethena","category":"Basis Trading","tvl":{"default":{"tvl":4100000000.0}},"rank":6},
            {"name":"Morpho","category":"Lending","tvl":{"default":{"tvl":3900000000.0}},"rank":7},
            {"name":"Spark","category":"Lending","tvl":{"default":{"tvl":3500000000.0}},"rank":8},
            {"name":"Jito","category":"Liquid Staking","tvl":{"default":{"tvl":2900000000.0}},"rank":9},
            {"name":"Kamino","category":"Lending","tvl":{"default":{"tvl":2100000000.0}},"rank":10}
        ]}}}
        </script>
        </body></html>"#;
        let doc = Html::parse_document(html);
        // Simulate Chrome virtualized DOM: 800 words already rendered with Lido + Aave visible,
        // but the remaining 8 rows culled off-viewport.
        let existing = "Top DeFi protocols: Lido ($13.79B) and Aave ($13.37B).";
        let recovered = try_extract(&doc, html, 800, existing).unwrap();
        assert!(recovered.contains("EigenLayer"), "{recovered}");
        assert!(recovered.contains("Kamino"), "{recovered}");
        assert!(recovered.contains("$9.80B"), "{recovered}");
        // Already-visible rows must not be duplicated
        assert!(!recovered.contains("| Lido |"), "{recovered}");
        assert!(!recovered.contains("| Aave |"), "{recovered}");
    }

    #[test]
    fn recovers_schema_org_json_ld_when_dom_is_sparse() {
        let html = r#"<html><head>
        <script type="application/ld+json">
        {"@context":"https://schema.org","@type":"Product","name":"Chrono Watch Pro","description":"Titanium mechanical chronograph rated to 200 meters with sapphire crystal.","offers":{"price":"1299","priceCurrency":"USD"},"aggregateRating":{"ratingValue":"4.8","reviewCount":312}}
        </script>
        </head><body><div id="app"></div></body></html>"#;
        let doc = Html::parse_document(html);
        let recovered = try_extract(&doc, html, 5, "").unwrap();
        assert!(recovered.contains("## Chrono Watch Pro"), "{recovered}");
        assert!(
            recovered.contains("Titanium mechanical chronograph"),
            "{recovered}"
        );
        assert!(recovered.contains("Price: 1299 USD"), "{recovered}");
        assert!(
            recovered.contains("Rating: 4.8 (312 reviews)"),
            "{recovered}"
        );
    }

    #[test]
    fn recovers_nextjs_rsc_text_statically_without_quickjs() {
        let html = r#"<html><body><div id="__next"></div>
        <script>self.__next_f.push([1,"1a:[\"$\",\"main\",null,{\"children\":[\"$\",\"p\",null,{\"children\":\"Real server component article content extracted cleanly in pure Rust.\"}]}]\n"])</script>
        </body></html>"#;
        let doc = Html::parse_document(html);
        let recovered = try_extract(&doc, html, 0, "").unwrap();
        assert!(
            recovered
                .contains("Real server component article content extracted cleanly in pure Rust."),
            "{recovered}"
        );
    }
}

//! Structured record-table, Schema.org JSON-LD, and Next.js RSC recovery
//! from embedded HTML data islands.
//!
//! Pure Rust, zero network dependencies, WASM-safe.

use std::collections::HashSet;
use std::fmt::Write as _;

use scraper::Html;
use serde_json::{Map, Value};

use crate::data_island::{is_configuration_key, is_content_text, is_media_key};
use crate::structured_data;
use crate::text::find_ascii_ci;

const MAX_TABLE_DEPTH: usize = 12;
const MAX_TABLES_SPARSE: usize = 6;
const MAX_TABLES_VIRTUALIZED: usize = 2;
const MAX_SCAN_ROWS: usize = 200;
const MAX_EMIT_ROWS: usize = 100;
const MAX_COLUMNS: usize = 6;
const MAX_CELL_CHARS: usize = 120;
const MAX_RSC_CHUNKS: usize = 200;

/// Primary entity-name keys checked in priority order.
/// Intentionally excludes generic UI keys like `"label"` to avoid turning
/// navigation/dropdown option arrays into data tables.
const PRIMARY_KEYS: &[&str] = &[
    "name",
    "title",
    "headline",
    "tokenName",
    "question",
    "symbol",
    "displayName",
];

/// High-signal attribute keys preferred as table columns (in priority order).
const PREFERRED_ATTR_KEYS: &[&str] = &[
    "category",
    "rank",
    "tvl",
    "mcap",
    "price",
    "priceUsd",
    "tokenPrice",
    "structuredDisplayPrice",
    "offers",
    "volume",
    "volume24h",
    "change_1d",
    "change_7d",
    "rating",
    "avgRating",
    "avgRatingLocalized",
    "subtitle",
    "description",
    "summary",
    "answer",
    "location",
    "publicAddress",
    "chains",
    "author",
    "brand",
    "company",
    "salary",
    "date",
    "datePublished",
    "status",
    "availability",
];

/// Walk a JSON data island looking for homogeneous entity record arrays and
/// render missing records as clean GFM Markdown tables.
///
/// When `require_anchor` is `true` (used when DOM already has substantial text,
/// e.g. virtualized tables rendered by Chrome), a table is only emitted when:
/// - the source array has at least 10 items,
/// - at least 2 item names already appear in `existing_lower` (anchoring the
///   array to the page's visible dataset), and
/// - at least 5 items are missing from `existing_lower`.
pub(crate) fn extract_record_tables(
    value: &Value,
    existing_lower: &str,
    require_anchor: bool,
) -> Vec<String> {
    let max_tables = if require_anchor {
        MAX_TABLES_VIRTUALIZED
    } else {
        MAX_TABLES_SPARSE
    };
    let mut tables = Vec::new();
    walk_for_tables(
        value,
        existing_lower,
        require_anchor,
        max_tables,
        0,
        &mut tables,
    );
    tables
}

fn walk_for_tables(
    value: &Value,
    existing_lower: &str,
    require_anchor: bool,
    max_tables: usize,
    depth: usize,
    out: &mut Vec<String>,
) {
    if depth > MAX_TABLE_DEPTH || out.len() >= max_tables {
        return;
    }

    match value {
        Value::Array(arr) => {
            if let Some(table_md) = try_render_record_array(arr, existing_lower, require_anchor) {
                out.push(table_md);
                return;
            }
            for item in arr.iter().take(50) {
                if out.len() >= max_tables {
                    break;
                }
                walk_for_tables(
                    item,
                    existing_lower,
                    require_anchor,
                    max_tables,
                    depth + 1,
                    out,
                );
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if out.len() >= max_tables {
                    break;
                }
                if is_media_key(k) || is_configuration_key(k) {
                    continue;
                }
                walk_for_tables(
                    v,
                    existing_lower,
                    require_anchor,
                    max_tables,
                    depth + 1,
                    out,
                );
            }
        }
        _ => {}
    }
}

fn try_render_record_array(
    arr: &[Value],
    existing_lower: &str,
    require_anchor: bool,
) -> Option<String> {
    let min_len = if require_anchor { 10 } else { 3 };
    if arr.len() < min_len {
        return None;
    }

    let sample: Vec<&Map<String, Value>> =
        arr.iter().take(10).filter_map(Value::as_object).collect();
    if sample.len() * 10 < arr.len().min(10) * 6 || sample.len() < 3 {
        return None;
    }

    // Reject chart time-series, gauge/dial configs, and UI toggle/option arrays.
    if sample.iter().take(5).any(|m| is_non_entity_record(m)) {
        return None;
    }

    // Find primary display key present with clean string values in >= 60% of sampled rows.
    let primary_key = PRIMARY_KEYS.iter().copied().find(|&key| {
        let valid = sample
            .iter()
            .filter(|m| extract_primary_name(m, key).is_some())
            .count();
        valid * 10 >= sample.len() * 6
    })?;

    // Choose high-signal attribute columns (at least 1 required beyond primary_key).
    let attr_keys = select_attribute_columns(&sample, primary_key);
    if attr_keys.is_empty() {
        return None;
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut matched_in_dom: usize = 0;
    let mut missing_rows: Vec<(String, Vec<String>)> = Vec::new();

    for item in arr.iter().take(MAX_SCAN_ROWS) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = extract_primary_name(obj, primary_key) else {
            continue;
        };
        let name_lower = name.to_lowercase();
        if !seen_names.insert(name_lower.clone()) {
            continue;
        }
        if existing_lower.contains(&name_lower) {
            matched_in_dom += 1;
            continue;
        }
        if missing_rows.len() >= MAX_EMIT_ROWS {
            continue;
        }
        let cells: Vec<String> = attr_keys
            .iter()
            .map(|k| extract_cell_value(obj, k).unwrap_or_default())
            .collect();
        if cells.iter().any(|c| !c.is_empty()) {
            missing_rows.push((name, cells));
        }
    }

    if require_anchor {
        if matched_in_dom < 2 || missing_rows.len() < 5 {
            return None;
        }
    } else if missing_rows.len() < 3 {
        return None;
    }

    // Drop attribute columns that are empty across every missing row.
    let active_cols: Vec<usize> = (0..attr_keys.len())
        .filter(|&col| missing_rows.iter().any(|(_, cells)| !cells[col].is_empty()))
        .collect();
    if active_cols.is_empty() {
        return None;
    }

    let mut md = String::new();
    let _ = write!(md, "| {}", format_column_header(primary_key));
    for &col in &active_cols {
        let _ = write!(md, " | {}", format_column_header(&attr_keys[col]));
    }
    md.push_str(" |\n| ---");
    for _ in &active_cols {
        md.push_str(" | ---");
    }
    md.push_str(" |\n");

    for (name, cells) in &missing_rows {
        let _ = write!(md, "| {}", escape_table_cell(name));
        for &col in &active_cols {
            let _ = write!(md, " | {}", escape_table_cell(&cells[col]));
        }
        md.push_str(" |\n");
    }

    Some(md)
}

fn is_non_entity_record(map: &Map<String, Value>) -> bool {
    if map.contains_key("timestamp")
        || (map.contains_key("start") && map.contains_key("end"))
        || (map.contains_key("x") && map.contains_key("y"))
        || (map.contains_key("help") && map.contains_key("key"))
        || map.contains_key("checked")
    {
        return true;
    }
    // Pure navigation link objects like {"name": "About", "href": "/about"}
    let non_nav_keys = map
        .keys()
        .filter(|k| {
            !matches!(
                k.as_str(),
                "id" | "name"
                    | "title"
                    | "label"
                    | "slug"
                    | "href"
                    | "url"
                    | "to"
                    | "path"
                    | "target"
                    | "rel"
                    | "icon"
                    | "logo"
                    | "relatedTagSlug"
                    | "__typename"
            )
        })
        .count();
    non_nav_keys == 0
}

fn extract_primary_name(map: &Map<String, Value>, key: &str) -> Option<String> {
    let raw = map.get(key)?.as_str()?.trim();
    if raw.len() < 2 || raw.len() > MAX_CELL_CHARS {
        return None;
    }
    if raw.starts_with("http://")
        || raw.starts_with("https://")
        || raw.starts_with('/')
        || raw.contains("://")
    {
        return None;
    }
    if !raw.chars().any(char::is_alphabetic) {
        return None;
    }
    // Reject internal snake_case/camelCase/kebab tokens that look like identifiers.
    if !raw.contains(' ') && raw.len() > 24 && (raw.contains('_') || raw.contains('-')) {
        return None;
    }
    Some(collapse_ws(raw))
}

fn select_attribute_columns(sample: &[&Map<String, Value>], primary_key: &str) -> Vec<String> {
    let mut selected: Vec<String> = Vec::new();
    let max_attrs = MAX_COLUMNS.saturating_sub(1);

    // 1. Preferred high-signal keys first.
    for &key in PREFERRED_ATTR_KEYS {
        if selected.len() >= max_attrs {
            break;
        }
        if key == primary_key {
            continue;
        }
        let populated = sample
            .iter()
            .filter(|m| extract_cell_value(m, key).is_some())
            .count();
        if populated * 10 >= sample.len() * 3 {
            selected.push(key.to_string());
        }
    }

    // 2. Fall back to additional clean scalar keys if fewer than 3 columns found.
    if selected.len() < 3
        && let Some(first) = sample.first()
    {
        for key in first.keys() {
            if selected.len() >= max_attrs {
                break;
            }
            if key == primary_key || selected.iter().any(|s| s == key) || is_skipped_column_key(key)
            {
                continue;
            }
            let populated = sample
                .iter()
                .filter(|m| extract_scalar_cell_only(m, key).is_some())
                .count();
            if populated * 10 >= sample.len() * 5 {
                selected.push(key.clone());
            }
        }
    }

    selected
}

fn ends_with_ascii_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn is_skipped_column_key(key: &str) -> bool {
    if is_media_key(key) || is_configuration_key(key) {
        return true;
    }
    const EXACT: [&str; 20] = [
        "id",
        "_id",
        "uid",
        "uuid",
        "slug",
        "key",
        "type",
        "__typename",
        "to",
        "path",
        "link",
        "propertyid",
        "platformid",
        "platformcryptoid",
        "tokenaddress",
        "striketvl",
        "isfeatured",
        "enabled",
        "active",
        "hidden",
    ];
    EXACT.iter().any(|k| key.eq_ignore_ascii_case(k))
        || key.eq_ignore_ascii_case("relatedtagslug")
        || ends_with_ascii_ci(key, "id")
        || ends_with_ascii_ci(key, "url")
        || ends_with_ascii_ci(key, "slug")
        || ends_with_ascii_ci(key, "params")
        || ends_with_ascii_ci(key, "overrides")
        || ends_with_ascii_ci(key, "pictures")
        || ends_with_ascii_ci(key, "change")
        || ends_with_ascii_ci(key, "a11ylabel")
        || ends_with_ascii_ci(key, "accessibilitylabel")
        || ends_with_ascii_ci(key, "arialabel")
}

fn extract_scalar_cell_only(map: &Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key)? {
        Value::String(_) | Value::Number(_) => extract_cell_value(map, key),
        _ => None,
    }
}

fn extract_cell_value(map: &Map<String, Value>, key: &str) -> Option<String> {
    let val = map.get(key)?;
    format_value_for_key(key, val)
}

fn format_value_for_key(key: &str, val: &Value) -> Option<String> {
    match val {
        Value::String(s) => clean_cell_string(s),
        Value::Number(n) => format_number_for_key(key, n),
        Value::Array(arr) => {
            let items: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .filter_map(clean_cell_string)
                .collect();
            if items.is_empty() {
                return None;
            }
            if items.len() <= 3 {
                Some(items.join(", "))
            } else {
                Some(format!("{}, {} (+{})", items[0], items[1], items.len() - 2))
            }
        }
        Value::Object(obj) => {
            // DeFiLlama style: tvl: { default: { tvl: 13791875786.75 } }
            if let Some(default_tvl) = obj
                .get("default")
                .and_then(|d| d.get("tvl"))
                .and_then(Value::as_number)
            {
                return format_number_for_key("tvl", default_tvl);
            }
            // Airbnb style: structuredDisplayPrice.primaryLine.price / accessibilityLabel
            if let Some(primary) = obj.get("primaryLine").and_then(Value::as_object) {
                if let Some(price) = primary.get("price").and_then(Value::as_str) {
                    return clean_cell_string(price);
                }
                if let Some(acc) = primary.get("accessibilityLabel").and_then(Value::as_str) {
                    return clean_cell_string(acc);
                }
            }
            // Schema.org offers: { price, priceCurrency }
            if let Some(price) = obj.get("price") {
                let p = match price {
                    Value::String(s) => s.trim().to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                };
                if !p.is_empty() {
                    if let Some(curr) = obj.get("priceCurrency").and_then(Value::as_str) {
                        return Some(format!("{p} {curr}"));
                    }
                    return Some(p);
                }
            }
            // Generic nested leaf value
            for leaf in ["formatted", "text", "name", "value", "amount", "label"] {
                if let Some(v) = obj.get(leaf)
                    && matches!(v, Value::String(_) | Value::Number(_))
                    && let Some(rendered) = format_value_for_key(key, v)
                {
                    return Some(rendered);
                }
            }
            None
        }
        _ => None,
    }
}

fn format_number_for_key(key: &str, n: &serde_json::Number) -> Option<String> {
    if key.eq_ignore_ascii_case("rank") {
        return n.as_i64().map(|v| v.to_string());
    }
    let f = n.as_f64()?;
    if !f.is_finite() {
        return None;
    }
    if find_ascii_ci(key, "change").is_some()
        || find_ascii_ci(key, "pct").is_some()
        || find_ascii_ci(key, "percent").is_some()
    {
        return Some(format!("{f:+.2}%"));
    }
    let is_currency = find_ascii_ci(key, "tvl").is_some()
        || find_ascii_ci(key, "mcap").is_some()
        || find_ascii_ci(key, "volume").is_some()
        || find_ascii_ci(key, "revenue").is_some()
        || find_ascii_ci(key, "fees").is_some()
        || find_ascii_ci(key, "price").is_some()
        || find_ascii_ci(key, "salary").is_some();
    let abs = f.abs();
    if is_currency {
        if abs >= 1_000_000_000.0 {
            Some(format!("${:.2}B", f / 1_000_000_000.0))
        } else if abs >= 1_000_000.0 {
            Some(format!("${:.2}M", f / 1_000_000.0))
        } else if abs >= 1_000.0 {
            Some(format!("${:.2}K", f / 1_000.0))
        } else if abs >= 0.01 || abs == 0.0 {
            Some(format!("${f:.2}"))
        } else {
            Some(format!("${f:.4}"))
        }
    } else if let Some(i) = n.as_i64() {
        Some(i.to_string())
    } else {
        Some(format!("{f:.2}"))
    }
}

fn clean_rich_text(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let plain = if trimmed.contains('<') && trimmed.contains('>') {
        Html::parse_fragment(trimmed)
            .root_element()
            .text()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        trimmed.to_string()
    };
    let collapsed = collapse_ws(&plain);
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(&collapsed, max_chars))
}

fn clean_cell_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with('/')
    {
        return None;
    }
    let plain = if trimmed.contains('<') && trimmed.contains('>') {
        Html::parse_fragment(trimmed)
            .root_element()
            .text()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        trimmed.to_string()
    };
    let collapsed = collapse_ws(&plain);
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(&collapsed, MAX_CELL_CHARS))
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.char_indices();
    if let Some((byte_idx, _)) = iter.nth(max_chars) {
        format!("{}…", s[..byte_idx].trim_end())
    } else {
        s.to_string()
    }
}

fn format_column_header(key: &str) -> String {
    match key {
        "tvl" => "TVL".to_string(),
        "mcap" => "Market Cap".to_string(),
        "priceUsd" => "Price (USD)".to_string(),
        "tokenPrice" => "Token Price".to_string(),
        "structuredDisplayPrice" => "Price".to_string(),
        "avgRatingLocalized" | "avgRating" => "Rating".to_string(),
        "publicAddress" => "Location".to_string(),
        "datePublished" => "Published".to_string(),
        other => {
            let mut out = String::with_capacity(other.len() + 4);
            let mut prev_lower = false;
            for (i, ch) in other.chars().enumerate() {
                if ch == '_' || ch == '-' {
                    out.push(' ');
                    prev_lower = false;
                } else if i == 0 {
                    for uc in ch.to_uppercase() {
                        out.push(uc);
                    }
                    prev_lower = false;
                } else if ch.is_uppercase() && prev_lower {
                    out.push(' ');
                    out.push(ch);
                    prev_lower = false;
                } else {
                    out.push(ch);
                    prev_lower = ch.is_lowercase();
                }
            }
            out
        }
    }
}

fn escape_table_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\n', '\r'], " ")
}

/// Recover readable Markdown from already-parsed Schema.org JSON-LD blocks when
/// DOM extraction is sparse. Deduplicates against `existing_lower`.
pub(crate) fn extract_json_ld_markdown_from_items(
    items: &[Value],
    existing_lower: &str,
) -> Option<String> {
    if items.is_empty() {
        return None;
    }

    let mut nodes: Vec<&Map<String, Value>> = Vec::new();
    for item in items {
        collect_schema_nodes(item, &mut nodes);
    }

    let mut sections: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for node in nodes {
        let types = schema_types(node);
        if types.iter().any(|t| {
            matches!(
                t.as_str(),
                "Article" | "NewsArticle" | "BlogPosting" | "TechArticle" | "Report"
            )
        }) {
            if let Some(sec) = render_schema_article(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "Product") {
            if let Some(sec) = render_schema_product(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "JobPosting") {
            if let Some(sec) = render_schema_job_posting(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "FAQPage") {
            if let Some(sec) = render_schema_faq(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "QAPage") {
            if let Some(sec) = render_schema_qa_page(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "DiscussionForumPosting") {
            if let Some(sec) = render_schema_discussion(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "HowTo") {
            if let Some(sec) = render_schema_howto(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "ItemList") {
            if let Some(sec) = render_schema_item_list(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| {
            matches!(
                t.as_str(),
                "Recipe" | "Event" | "SoftwareApplication" | "Course"
            )
        }) && let Some(sec) = render_schema_generic(node, existing_lower, &mut seen)
        {
            sections.push(sec);
        }
    }

    let md = sections.join("\n\n").trim().to_string();
    if md.is_empty() { None } else { Some(md) }
}

fn collect_schema_nodes<'a>(val: &'a Value, out: &mut Vec<&'a Map<String, Value>>) {
    match val {
        Value::Object(map) => {
            if let Some(Value::Array(graph)) = map.get("@graph") {
                for g in graph {
                    collect_schema_nodes(g, out);
                }
            }
            if map.contains_key("@type") {
                out.push(map);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_schema_nodes(item, out);
            }
        }
        _ => {}
    }
}

fn schema_types(map: &Map<String, Value>) -> Vec<String> {
    match map.get("@type") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn push_unique_line(
    out: &mut Vec<String>,
    text: &str,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) {
    let clean = collapse_ws(text);
    if clean.is_empty() {
        return;
    }
    let lower = clean.to_lowercase();
    if existing_lower.contains(&lower) || !seen.insert(lower) {
        return;
    }
    out.push(clean);
}

fn render_schema_article(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(h) = node
        .get("headline")
        .or_else(|| node.get("name"))
        .and_then(Value::as_str)
    {
        let clean = collapse_ws(h);
        let lower = clean.to_lowercase();
        if !clean.is_empty() && !existing_lower.contains(&lower) && seen.insert(lower) {
            parts.push(format!("## {clean}"));
        }
    }
    if let Some(desc) = node.get("description").and_then(Value::as_str)
        && is_content_text(desc)
    {
        push_unique_line(&mut parts, desc, existing_lower, seen);
    }
    if let Some(body) = node.get("articleBody").and_then(Value::as_str)
        && is_content_text(body)
    {
        push_unique_line(&mut parts, body, existing_lower, seen);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn render_schema_product(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(name) = node.get("name").and_then(Value::as_str) {
        let clean = collapse_ws(name);
        let lower = clean.to_lowercase();
        if !clean.is_empty() && !existing_lower.contains(&lower) && seen.insert(lower) {
            parts.push(format!("## {clean}"));
        }
    }
    if let Some(brand) = schema_entity_name(node.get("brand")) {
        push_unique_line(&mut parts, &format!("Brand: {brand}"), existing_lower, seen);
    }
    if let Some(sku) = node.get("sku").and_then(Value::as_str)
        && !sku.trim().is_empty()
    {
        push_unique_line(
            &mut parts,
            &format!("SKU: {}", sku.trim()),
            existing_lower,
            seen,
        );
    }
    if let Some(desc) = node
        .get("description")
        .and_then(Value::as_str)
        .and_then(|d| clean_rich_text(d, 2_000))
        && is_content_text(&desc)
    {
        push_unique_line(&mut parts, &desc, existing_lower, seen);
    }
    if let Some(offers) = node.get("offers") {
        let offer = match offers {
            Value::Object(m) => Some(m),
            Value::Array(a) => a.first().and_then(Value::as_object),
            _ => None,
        };
        if let Some(o) = offer {
            if let Some(price_str) = format_schema_offer_price(o) {
                push_unique_line(
                    &mut parts,
                    &format!("Price: {price_str}"),
                    existing_lower,
                    seen,
                );
            }
            if let Some(avail) = o.get("availability").and_then(Value::as_str) {
                let label = avail.rsplit('/').next().unwrap_or(avail).trim();
                if !label.is_empty() {
                    push_unique_line(
                        &mut parts,
                        &format!("Availability: {label}"),
                        existing_lower,
                        seen,
                    );
                }
            }
        }
    }
    if let Some(rating) = node.get("aggregateRating").and_then(Value::as_object)
        && let Some(val) = rating.get("ratingValue")
    {
        let val_s = match val {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if !val_s.is_empty() {
            let line = match rating
                .get("reviewCount")
                .or_else(|| rating.get("ratingCount"))
            {
                Some(rc) => format!("Rating: {val_s} ({rc} reviews)"),
                None => format!("Rating: {val_s}"),
            };
            push_unique_line(&mut parts, &line, existing_lower, seen);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn schema_entity_name(val: Option<&Value>) -> Option<String> {
    let raw = match val? {
        Value::String(s) => s.as_str(),
        Value::Object(m) => m.get("name").and_then(Value::as_str)?,
        _ => return None,
    };
    let clean = collapse_ws(raw);
    (!clean.is_empty()).then_some(clean)
}

fn format_schema_offer_price(offer: &Map<String, Value>) -> Option<String> {
    if let Some(price_str) = format_value_for_key("offers", &Value::Object(offer.clone())) {
        return Some(price_str);
    }
    let currency = offer
        .get("priceCurrency")
        .and_then(Value::as_str)
        .unwrap_or("");
    let low = offer.get("lowPrice").and_then(scalar_to_string);
    let high = offer.get("highPrice").and_then(scalar_to_string);
    match (low, high) {
        (Some(l), Some(h)) if !currency.is_empty() => Some(format!("{currency} {l}–{h}")),
        (Some(l), Some(h)) => Some(format!("{l}–{h}")),
        (Some(l), None) if !currency.is_empty() => Some(format!("{currency} {l}")),
        (Some(l), None) => Some(l),
        _ => None,
    }
}

fn scalar_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn render_schema_job_posting(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(title) = node
        .get("title")
        .or_else(|| node.get("name"))
        .and_then(Value::as_str)
    {
        let clean = collapse_ws(title);
        let lower = clean.to_lowercase();
        if !clean.is_empty() && !existing_lower.contains(&lower) && seen.insert(lower) {
            parts.push(format!("## {clean}"));
        }
    }
    if let Some(company) = schema_entity_name(node.get("hiringOrganization")) {
        push_unique_line(
            &mut parts,
            &format!("Company: {company}"),
            existing_lower,
            seen,
        );
    }
    if let Some(loc) = format_job_location(node) {
        push_unique_line(
            &mut parts,
            &format!("Location: {loc}"),
            existing_lower,
            seen,
        );
    }
    if let Some(emp) = format_employment_type(node.get("employmentType")) {
        push_unique_line(
            &mut parts,
            &format!("Employment Type: {emp}"),
            existing_lower,
            seen,
        );
    }
    if let Some(salary) = format_job_salary(node.get("baseSalary")) {
        push_unique_line(
            &mut parts,
            &format!("Salary: {salary}"),
            existing_lower,
            seen,
        );
    }
    if let Some(posted) = node.get("datePosted").and_then(Value::as_str)
        && !posted.trim().is_empty()
    {
        push_unique_line(
            &mut parts,
            &format!("Posted: {}", posted.trim()),
            existing_lower,
            seen,
        );
    }
    if let Some(desc) = node
        .get("description")
        .and_then(Value::as_str)
        .and_then(|d| clean_rich_text(d, 4_000))
        && is_content_text(&desc)
    {
        push_unique_line(&mut parts, &desc, existing_lower, seen);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn format_job_location(node: &Map<String, Value>) -> Option<String> {
    if node
        .get("jobLocationType")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("TELECOMMUTE"))
    {
        return Some("Remote".to_string());
    }
    let loc = match node.get("jobLocation")? {
        Value::Object(m) => m,
        Value::Array(arr) => arr.first()?.as_object()?,
        Value::String(s) => return (!s.trim().is_empty()).then(|| collapse_ws(s)),
        _ => return None,
    };
    let addr = loc.get("address").and_then(Value::as_object).unwrap_or(loc);
    let mut segs = Vec::new();
    for key in ["addressLocality", "addressRegion", "addressCountry"] {
        if let Some(v) = addr.get(key) {
            let s = match v {
                Value::String(s) => Some(s.as_str()),
                Value::Object(m) => m.get("name").and_then(Value::as_str),
                _ => None,
            };
            if let Some(s) = s.map(str::trim).filter(|s| !s.is_empty()) {
                segs.push(s.to_string());
            }
        }
    }
    (!segs.is_empty()).then(|| segs.join(", "))
}

fn format_employment_type(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) if !s.trim().is_empty() => Some(collapse_ws(s)),
        Value::Array(arr) => {
            let vals: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(collapse_ws)
                .filter(|s| !s.is_empty())
                .collect();
            (!vals.is_empty()).then(|| vals.join(", "))
        }
        _ => None,
    }
}

fn format_job_salary(val: Option<&Value>) -> Option<String> {
    let obj = val?.as_object()?;
    let currency = obj.get("currency").and_then(Value::as_str).unwrap_or("");
    let inner = obj.get("value").and_then(Value::as_object).unwrap_or(obj);
    let unit = inner.get("unitText").and_then(Value::as_str).unwrap_or("");
    let amount = match (
        inner.get("minValue").and_then(scalar_to_string),
        inner.get("maxValue").and_then(scalar_to_string),
        inner.get("value").and_then(scalar_to_string),
    ) {
        (Some(min), Some(max), _) => format!("{min}–{max}"),
        (_, _, Some(v)) => v,
        (Some(min), None, None) => min,
        (None, Some(max), None) => max,
        _ => return None,
    };
    let mut out = String::new();
    if !currency.is_empty() {
        out.push_str(currency);
        out.push(' ');
    }
    out.push_str(&amount);
    if !unit.is_empty() {
        let _ = write!(out, " / {unit}");
    }
    Some(out)
}

fn render_schema_qa_page(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let entity = node.get("mainEntity")?.as_object()?;
    let mut parts = Vec::new();
    if let Some(q) = entity.get("name").and_then(Value::as_str) {
        let clean = collapse_ws(q);
        let lower = clean.to_lowercase();
        if !clean.is_empty() && !existing_lower.contains(&lower) && seen.insert(lower) {
            parts.push(format!("## {clean}"));
        }
    }
    if let Some(q_text) = entity
        .get("text")
        .and_then(Value::as_str)
        .and_then(|t| clean_rich_text(t, 2_000))
    {
        push_unique_line(&mut parts, &q_text, existing_lower, seen);
    }
    if let Some(ans) = entity
        .get("acceptedAnswer")
        .and_then(|a| a.get("text"))
        .and_then(Value::as_str)
        .and_then(|t| clean_rich_text(t, 2_500))
    {
        let key = ans.to_lowercase();
        if !existing_lower.contains(&key) && seen.insert(key) {
            parts.push(format!("### Accepted Answer\n\n{ans}"));
        }
    }
    if let Some(suggested) = entity.get("suggestedAnswer").and_then(Value::as_array) {
        for item in suggested.iter().take(5) {
            if let Some(ans) = item
                .get("text")
                .and_then(Value::as_str)
                .and_then(|t| clean_rich_text(t, 1_500))
            {
                push_unique_line(&mut parts, &ans, existing_lower, seen);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn render_schema_discussion(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(h) = node
        .get("headline")
        .or_else(|| node.get("name"))
        .and_then(Value::as_str)
    {
        let clean = collapse_ws(h);
        let lower = clean.to_lowercase();
        if !clean.is_empty() && !existing_lower.contains(&lower) && seen.insert(lower) {
            parts.push(format!("## {clean}"));
        }
    }
    if let Some(body) = node
        .get("text")
        .or_else(|| node.get("articleBody"))
        .and_then(Value::as_str)
        .and_then(|t| clean_rich_text(t, 3_000))
        && is_content_text(&body)
    {
        push_unique_line(&mut parts, &body, existing_lower, seen);
    }
    if let Some(comments) = node.get("comment").and_then(Value::as_array) {
        for c in comments.iter().take(15) {
            let Some(text) = c
                .get("text")
                .and_then(Value::as_str)
                .and_then(|t| clean_rich_text(t, 800))
            else {
                continue;
            };
            let author = schema_entity_name(c.get("author"));
            let line = match author {
                Some(a) => format!("- **{a}**: {text}"),
                None => format!("- {text}"),
            };
            push_unique_line(&mut parts, &line, existing_lower, seen);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn render_schema_howto(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(name) = node.get("name").and_then(Value::as_str) {
        let clean = collapse_ws(name);
        let lower = clean.to_lowercase();
        if !clean.is_empty() && !existing_lower.contains(&lower) && seen.insert(lower) {
            parts.push(format!("## {clean}"));
        }
    }
    if let Some(desc) = node
        .get("description")
        .and_then(Value::as_str)
        .and_then(|d| clean_rich_text(d, 1_500))
        && is_content_text(&desc)
    {
        push_unique_line(&mut parts, &desc, existing_lower, seen);
    }
    if let Some(steps) = node.get("step").and_then(Value::as_array) {
        let mut lines = Vec::new();
        for (idx, step) in steps.iter().take(50).enumerate() {
            let text = match step {
                Value::String(s) => clean_rich_text(s, 600),
                Value::Object(m) => {
                    let title = m.get("name").and_then(Value::as_str).map(collapse_ws);
                    let body = m
                        .get("text")
                        .and_then(Value::as_str)
                        .and_then(|t| clean_rich_text(t, 600));
                    match (title, body) {
                        (Some(t), Some(b)) if !t.is_empty() && b != t => {
                            Some(format!("**{t}**: {b}"))
                        }
                        (_, Some(b)) => Some(b),
                        (Some(t), None) if !t.is_empty() => Some(t),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(t) = text {
                let key = t.to_lowercase();
                if !existing_lower.contains(&key) && seen.insert(key) {
                    lines.push(format!("{}. {t}", idx + 1));
                }
            }
        }
        if !lines.is_empty() {
            parts.push(lines.join("\n"));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn render_schema_faq(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let entries = node.get("mainEntity")?.as_array()?;
    let mut parts = Vec::new();
    for entry in entries.iter().take(50) {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(q) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(a) = obj
            .get("acceptedAnswer")
            .and_then(|aa| aa.get("text"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let q_clean = collapse_ws(q);
        let a_clean = clean_rich_text(a, 2_000).unwrap_or_else(|| collapse_ws(a));
        if q_clean.is_empty() || a_clean.is_empty() {
            continue;
        }
        let key = a_clean.to_lowercase();
        if existing_lower.contains(&key) || !seen.insert(key) {
            continue;
        }
        parts.push(format!("### {q_clean}\n\n{a_clean}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn render_schema_item_list(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let items = node.get("itemListElement")?.as_array()?;
    let mut lines = Vec::new();
    for entry in items.iter().take(MAX_EMIT_ROWS) {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let target = obj.get("item").and_then(Value::as_object).unwrap_or(obj);
        let Some(name) = target.get("name").and_then(Value::as_str) else {
            continue;
        };
        let clean_name = collapse_ws(name);
        if clean_name.len() < 2 {
            continue;
        }
        let lower = clean_name.to_lowercase();
        if existing_lower.contains(&lower) || !seen.insert(lower) {
            continue;
        }
        if let Some(desc) = target.get("description").and_then(Value::as_str) {
            let clean_desc = truncate_chars(&collapse_ws(desc), 200);
            lines.push(format!("- **{clean_name}**: {clean_desc}"));
        } else {
            lines.push(format!("- {clean_name}"));
        }
    }
    if lines.len() < 2 {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn render_schema_generic(
    node: &Map<String, Value>,
    existing_lower: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(name) = node.get("name").and_then(Value::as_str) {
        let clean = collapse_ws(name);
        let lower = clean.to_lowercase();
        if !clean.is_empty() && !existing_lower.contains(&lower) && seen.insert(lower) {
            parts.push(format!("## {clean}"));
        }
    }
    if let Some(desc) = node.get("description").and_then(Value::as_str)
        && is_content_text(desc)
    {
        push_unique_line(&mut parts, desc, existing_lower, seen);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// Pure-Rust extraction of readable prose from Next.js App Router RSC flight
/// payloads (`self.__next_f.push([1, ...])`), deduplicated against `existing_lower`.
pub(crate) fn extract_rsc_markdown(html: &str, existing_lower: &str) -> Option<String> {
    if !html.contains("__next_f.push(") {
        return None;
    }
    let payloads = structured_data::extract_next_rsc_payloads(html);
    if payloads.is_empty() {
        return None;
    }

    let mut chunks = Vec::new();
    let mut seen = HashSet::new();
    for val in &payloads {
        if chunks.len() >= MAX_RSC_CHUNKS {
            break;
        }
        walk_rsc_value(val, existing_lower, &mut seen, &mut chunks, 0);
    }

    if chunks.is_empty() {
        None
    } else {
        Some(chunks.join("\n\n"))
    }
}

fn walk_rsc_value(
    val: &Value,
    existing_lower: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
    depth: usize,
) {
    if depth > 24 || out.len() >= MAX_RSC_CHUNKS {
        return;
    }
    match val {
        Value::String(s) => {
            if is_rsc_readable_text(s) {
                let clean = collapse_ws(s);
                let lower = clean.to_lowercase();
                if !existing_lower.contains(&lower) && seen.insert(lower) {
                    out.push(clean);
                }
            }
        }
        Value::Array(arr) => {
            // React Flight element tuple: ["$", tag, key, props]
            if arr.len() >= 4 && arr[0].as_str() == Some("$") {
                if let Some(tag) = arr[1].as_str()
                    && matches!(
                        tag,
                        "script"
                            | "style"
                            | "link"
                            | "meta"
                            | "noscript"
                            | "svg"
                            | "path"
                            | "template"
                            | "iframe"
                            | "head"
                    )
                {
                    return;
                }
                walk_rsc_value(&arr[3], existing_lower, seen, out, depth + 1);
                return;
            }
            for item in arr {
                if out.len() >= MAX_RSC_CHUNKS {
                    break;
                }
                walk_rsc_value(item, existing_lower, seen, out, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some(children) = map.get("children") {
                walk_rsc_value(children, existing_lower, seen, out, depth + 1);
            }
            for (k, v) in map {
                if out.len() >= MAX_RSC_CHUNKS {
                    break;
                }
                if k == "children"
                    || is_media_key(k)
                    || is_configuration_key(k)
                    || matches!(
                        k.as_str(),
                        "className"
                            | "style"
                            | "dangerouslySetInnerHTML"
                            | "rel"
                            | "as"
                            | "crossOrigin"
                            | "nonce"
                    )
                {
                    continue;
                }
                walk_rsc_value(v, existing_lower, seen, out, depth + 1);
            }
        }
        _ => {}
    }
}

pub(crate) fn is_rsc_readable_text(s: &str) -> bool {
    let s = s.trim();
    if s.len() < 20 || s.starts_with('$') || !is_content_text(s) {
        return false;
    }
    // Reject Next.js built-in fallback error templates embedded in every RSC stream.
    let lower = s.to_ascii_lowercase();
    if lower == "this page could not be found." || lower == "404: this page could not be found." {
        return false;
    }
    // Reject inline JS / CSS snippets and CSS functions embedded in flight payloads.
    if s.contains("function(")
        || s.contains("=>")
        || s.contains("document.")
        || s.contains("window.")
        || s.contains("1fr")
        || s.contains("grid-")
        || s.contains("var(--")
        || s.contains("calc(")
        || s.contains("linear-gradient(")
        || s.contains("radial-gradient(")
        || s.contains("drop-shadow(")
        || s.contains("rgb(")
        || s.contains("rgba(")
        || s.contains("hsl(")
        || s.contains("prefers-color-scheme")
        || s.contains("_className")
        || s.contains("_variable")
    {
        return false;
    }
    // Reject Tailwind / utility CSS class lists (many utility/arbitrary tokens).
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.len() >= 2 {
        let css_like = words
            .iter()
            .filter(|w| {
                w.contains(':')
                    || w.contains('[')
                    || w.contains(']')
                    || w.starts_with("bg-")
                    || w.starts_with("text-")
                    || w.starts_with("flex")
                    || w.starts_with("inline-")
                    || w.starts_with("items-")
                    || w.starts_with("justify-")
                    || w.starts_with("gap-")
                    || w.starts_with("px-")
                    || w.starts_with("py-")
                    || w.starts_with("mx-")
                    || w.starts_with("my-")
                    || w.starts_with("mt-")
                    || w.starts_with("mb-")
                    || w.starts_with("ml-")
                    || w.starts_with("mr-")
                    || w.starts_with("w-")
                    || w.starts_with("h-")
                    || w.starts_with("max-w-")
                    || w.starts_with("min-w-")
                    || w.starts_with("rounded")
                    || w.starts_with("pointer-events-")
                    || w.starts_with("overflow-")
                    || w.starts_with("select-")
                    || w.starts_with("transition")
                    || w.starts_with("shrink-")
                    || w.starts_with("relative")
                    || w.starts_with("absolute")
                    || w.starts_with("inset-")
                    || w.starts_with("z-")
                    || w.starts_with("@")
                    || matches!(
                        **w,
                        "hidden"
                            | "block"
                            | "contents"
                            | "group"
                            | "no-underline"
                            | "font-sans"
                            | "list-none"
                    )
            })
            .count();
        if css_like * 2 >= words.len() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn job_posting_json_ld_extracts_company_location_salary_and_description() {
        let items = vec![json!({
            "@context": "https://schema.org",
            "@type": "JobPosting",
            "title": "Staff Rust Engineer",
            "hiringOrganization": { "@type": "Organization", "name": "Webclaw Labs" },
            "jobLocation": {
                "@type": "Place",
                "address": {
                    "@type": "PostalAddress",
                    "addressLocality": "Milan",
                    "addressCountry": "IT"
                }
            },
            "employmentType": ["FULL_TIME"],
            "baseSalary": {
                "@type": "MonetaryAmount",
                "currency": "EUR",
                "value": { "minValue": 120000, "maxValue": 160000, "unitText": "YEAR" }
            },
            "datePosted": "2026-12-01",
            "description": "<p>Build ultra-fast web extraction pipelines in Rust and WebAssembly.</p>"
        })];

        let md = extract_json_ld_markdown_from_items(&items, "").expect("should render JobPosting");
        assert!(md.contains("## Staff Rust Engineer"));
        assert!(md.contains("Company: Webclaw Labs"));
        assert!(md.contains("Location: Milan, IT"));
        assert!(md.contains("Employment Type: FULL_TIME"));
        assert!(md.contains("Salary: EUR 120000–160000 / YEAR"));
        assert!(md.contains("Build ultra-fast web extraction pipelines in Rust and WebAssembly."));
    }

    #[test]
    fn faq_answers_are_not_truncated_at_120_chars() {
        let long_answer = "Webclaw supports full structured extraction, Markdown conversion, Shadow DOM flattening, and pure-Rust embedded data-island parsing so even heavily virtualized pages come back with complete records and zero missing sentences.";
        assert!(long_answer.len() > 200);
        let items = vec![json!({
            "@type": "FAQPage",
            "mainEntity": [{
                "@type": "Question",
                "name": "How does extraction work?",
                "acceptedAnswer": { "@type": "Answer", "text": format!("<p>{long_answer}</p>") }
            }]
        })];
        let md = extract_json_ld_markdown_from_items(&items, "").expect("should render FAQPage");
        assert!(md.contains("zero missing sentences."));
    }

    #[test]
    fn product_renders_brand_availability_and_aggregate_offer() {
        let items = vec![json!({
            "@type": "Product",
            "name": "Pro Mechanical Keyboard",
            "brand": { "@type": "Brand", "name": "KeyCraft" },
            "sku": "KC-75-BLK",
            "offers": {
                "@type": "AggregateOffer",
                "priceCurrency": "USD",
                "lowPrice": 149,
                "highPrice": 199,
                "availability": "https://schema.org/InStock"
            }
        })];
        let md = extract_json_ld_markdown_from_items(&items, "").expect("should render Product");
        assert!(md.contains("## Pro Mechanical Keyboard"));
        assert!(md.contains("Brand: KeyCraft"));
        assert!(md.contains("SKU: KC-75-BLK"));
        assert!(md.contains("Price: USD 149–199"));
        assert!(md.contains("Availability: InStock"));
    }

    #[test]
    fn qa_page_and_howto_render_structured_answers_and_steps() {
        let items = vec![
            json!({
                "@type": "QAPage",
                "mainEntity": {
                    "@type": "Question",
                    "name": "Why use thin LTO in Rust?",
                    "acceptedAnswer": {
                        "@type": "Answer",
                        "text": "Thin LTO enables cross-crate inlining while keeping parallel codegen fast."
                    }
                }
            }),
            json!({
                "@type": "HowTo",
                "name": "Deploy to Staging",
                "step": [
                    { "@type": "HowToStep", "name": "Merge", "text": "Merge PR into staging branch." },
                    { "@type": "HowToStep", "name": "Deploy", "text": "Run deploy-staging.sh api." }
                ]
            }),
        ];
        let md =
            extract_json_ld_markdown_from_items(&items, "").expect("should render QAPage+HowTo");
        assert!(md.contains("## Why use thin LTO in Rust?"));
        assert!(md.contains("### Accepted Answer"));
        assert!(md.contains("cross-crate inlining"));
        assert!(md.contains("1. **Merge**: Merge PR into staging branch."));
        assert!(md.contains("2. **Deploy**: Run deploy-staging.sh api."));
    }
}

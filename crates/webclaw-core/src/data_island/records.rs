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
        } else if types.iter().any(|t| t == "FAQPage") {
            if let Some(sec) = render_schema_faq(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types.iter().any(|t| t == "ItemList") {
            if let Some(sec) = render_schema_item_list(node, existing_lower, &mut seen) {
                sections.push(sec);
            }
        } else if types
            .iter()
            .any(|t| matches!(t.as_str(), "Recipe" | "Event" | "SoftwareApplication"))
            && let Some(sec) = render_schema_generic(node, existing_lower, &mut seen)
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
    if let Some(desc) = node.get("description").and_then(Value::as_str)
        && is_content_text(desc)
    {
        push_unique_line(&mut parts, desc, existing_lower, seen);
    }
    if let Some(offers) = node.get("offers") {
        let offer = match offers {
            Value::Object(m) => Some(m),
            Value::Array(a) => a.first().and_then(Value::as_object),
            _ => None,
        };
        if let Some(o) = offer
            && let Some(price_str) = format_value_for_key("offers", &Value::Object(o.clone()))
        {
            let line = format!("Price: {price_str}");
            push_unique_line(&mut parts, &line, existing_lower, seen);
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
            let line = match rating.get("reviewCount") {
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
        let a_clean = clean_cell_string(a).unwrap_or_else(|| collapse_ws(a));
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

//! Shared Schema.org JSON-LD walkers for product and article verticals.

use serde_json::{Value, json};

/// Default Schema.org `@type` predicate for product verticals.
pub(crate) fn is_standard_product_type(s: &str) -> bool {
    matches!(s, "Product" | "ProductGroup" | "IndividualProduct")
}

/// Check whether a JSON-LD node's `@type` (string or array) satisfies `pred`.
pub(crate) fn has_schema_type(v: &Value, pred: fn(&str) -> bool) -> bool {
    let Some(t) = v.get("@type") else {
        return false;
    };
    match t {
        Value::String(s) => pred(s),
        Value::Array(arr) => arr.iter().any(|x| x.as_str().is_some_and(pred)),
        _ => false,
    }
}

/// Depth-first search through a JSON-LD value (including `@graph` and arrays)
/// for the first node whose `@type` satisfies `pred`.
pub(crate) fn find_by_type_in(v: &Value, pred: fn(&str) -> bool) -> Option<Value> {
    if has_schema_type(v, pred) {
        return Some(v.clone());
    }
    if let Some(graph) = v.get("@graph").and_then(|g| g.as_array()) {
        for item in graph {
            if let Some(found) = find_by_type_in(item, pred) {
                return Some(found);
            }
        }
    }
    if let Some(arr) = v.as_array() {
        for item in arr {
            if let Some(found) = find_by_type_in(item, pred) {
                return Some(found);
            }
        }
    }
    None
}

/// Locate the first standard Schema.org `Product` JSON-LD block in raw HTML.
pub(crate) fn find_product_jsonld(html: &str) -> Option<Value> {
    webclaw_core::structured_data::extract_json_ld(html)
        .iter()
        .find_map(|b| find_by_type_in(b, is_standard_product_type))
}

/// Read a string or numeric JSON field as `Option<String>`.
pub(crate) fn get_text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| match x {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

/// Extract a product's brand name from either `"brand": "Acme"` or `"brand": { "name": "Acme" }`.
pub(crate) fn get_brand(v: &Value) -> Option<String> {
    let brand = v.get("brand")?;
    if let Some(s) = brand.as_str() {
        return Some(s.to_string());
    }
    brand
        .as_object()
        .and_then(|o| o.get("name"))
        .and_then(|n| n.as_str())
        .map(String::from)
}

/// Extract the first image URL from a JSON-LD `image` field (string, object, or array).
pub(crate) fn get_first_image(v: &Value) -> Option<String> {
    match v.get("image")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => arr.iter().find_map(|x| match x {
            Value::String(s) => Some(s.clone()),
            Value::Object(_) => x.get("url").and_then(|u| u.as_str()).map(String::from),
            _ => None,
        }),
        Value::Object(o) => o.get("url").and_then(|u| u.as_str()).map(String::from),
        _ => None,
    }
}

/// Extract the first `Offer` object from a JSON-LD `offers` field (object or array).
pub(crate) fn first_offer(v: &Value) -> Option<Value> {
    let offers = v.get("offers")?;
    match offers {
        Value::Array(arr) => arr.first().cloned(),
        Value::Object(_) => Some(offers.clone()),
        _ => None,
    }
}

/// Extract the standard `{ rating_value, review_count, best_rating }` object from `aggregateRating`.
pub(crate) fn get_aggregate_rating(v: &Value) -> Option<Value> {
    let r = v.get("aggregateRating")?;
    Some(json!({
        "rating_value": get_text(r, "ratingValue"),
        "review_count": get_text(r, "reviewCount"),
        "best_rating":  get_text(r, "bestRating"),
    }))
}

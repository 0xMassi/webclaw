//! Local business records from schema.org structured data.
//!
//! Reads the JSON-LD a business publishes about itself (`LocalBusiness` and
//! its subtypes such as `HousePainter`, or any organization with an address
//! and a phone number) and flattens it into one record per business.
use serde::Serialize;
use serde_json::Value;

/// One business as published in a page's structured data.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LocalBusiness {
    pub name: String,
    pub category: Option<String>,
    pub town: Option<String>,
    pub region: Option<String>,
    pub website: Option<String>,
    pub phone: Option<String>,
    pub rating: Option<f64>,
    pub review_count: Option<u64>,
    pub hours: Vec<String>,
    pub source_url: Option<String>,
}

const GENERIC_TYPES: &[&str] = &["LocalBusiness", "Organization", "Place"];

/// Businesses described in `structured_data` (as returned in
/// `ExtractionResult::structured_data`), tagged with `source_url`.
pub fn local_businesses(structured_data: &[Value], source_url: Option<&str>) -> Vec<LocalBusiness> {
    let mut out = Vec::new();
    for value in structured_data {
        collect(value, source_url, &mut out);
    }
    out
}

fn collect(value: &Value, source_url: Option<&str>, out: &mut Vec<LocalBusiness>) {
    match value {
        Value::Array(items) => items.iter().for_each(|v| collect(v, source_url, out)),
        Value::Object(map) => {
            if let Some(business) = business(value, source_url) {
                out.push(business);
            }
            for key in ["@graph", "mainEntity"] {
                if let Some(nested) = map.get(key) {
                    collect(nested, source_url, out);
                }
            }
        }
        _ => {}
    }
}

fn business(node: &Value, source_url: Option<&str>) -> Option<LocalBusiness> {
    let name = text(node.get("name")?)?;
    let types = types(node);
    let has_address = node.get("address").is_some();
    let phone = node.get("telephone").and_then(text);
    let typed = types
        .iter()
        .any(|t| t == "LocalBusiness" || t.ends_with("Business") || t.ends_with("Contractor"));
    if !typed && !(has_address && phone.is_some()) {
        return None;
    }
    let address = node.get("address").map(first);
    let rating = node.get("aggregateRating");
    Some(LocalBusiness {
        name,
        category: types
            .iter()
            .find(|t| !GENERIC_TYPES.contains(&t.as_str()))
            .or(types.first())
            .cloned(),
        town: address
            .and_then(|a| a.get("addressLocality"))
            .and_then(text),
        region: address.and_then(|a| a.get("addressRegion")).and_then(text),
        website: node.get("url").and_then(text),
        phone,
        rating: rating.and_then(|r| r.get("ratingValue")).and_then(number),
        review_count: rating
            .and_then(|r| r.get("reviewCount").or_else(|| r.get("ratingCount")))
            .and_then(number)
            .map(|n| n as u64),
        hours: hours(node),
        source_url: source_url.map(str::to_string),
    })
}

fn types(node: &Value) -> Vec<String> {
    match node.get("@type") {
        Some(Value::String(t)) => vec![last_segment(t)],
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .map(last_segment)
            .collect(),
        _ => Vec::new(),
    }
}

fn last_segment(s: &str) -> String {
    s.rsplit('/').next().unwrap_or(s).trim().to_string()
}

fn first(value: &Value) -> &Value {
    match value {
        Value::Array(items) => items.first().unwrap_or(value),
        _ => value,
    }
}

fn text(value: &Value) -> Option<String> {
    let s = match first(value) {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().replace(',', "").parse().ok(),
        _ => None,
    }
}

fn hours(node: &Value) -> Vec<String> {
    let mut out: Vec<String> = match node.get("openingHours") {
        Some(Value::String(s)) => vec![s.trim().to_string()],
        Some(Value::Array(items)) => items.iter().filter_map(text).collect(),
        _ => Vec::new(),
    };
    let specs = match node.get("openingHoursSpecification") {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(spec @ Value::Object(_)) => vec![spec],
        _ => Vec::new(),
    };
    for spec in specs {
        let days: Vec<String> = match spec.get("dayOfWeek") {
            Some(Value::String(d)) => vec![last_segment(d)],
            Some(Value::Array(ds)) => ds
                .iter()
                .filter_map(Value::as_str)
                .map(last_segment)
                .collect(),
            _ => Vec::new(),
        };
        let opens = spec.get("opens").and_then(text);
        let closes = spec.get("closes").and_then(text);
        if let (false, Some(opens), Some(closes)) = (days.is_empty(), opens, closes) {
            out.push(format!("{} {opens}-{closes}", days.join(",")));
        }
    }
    out.retain(|h| !h.is_empty());
    out
}

/// Merge records that describe the same business, keyed on phone number,
/// website host, or name plus town. The first record wins; later ones only
/// fill fields it lacks.
pub fn dedupe(businesses: Vec<LocalBusiness>) -> Vec<LocalBusiness> {
    let mut out: Vec<LocalBusiness> = Vec::new();
    // ponytail: linear scan per record, O(n^2); index the keys in a HashMap if result sets grow past a few thousand
    for b in businesses {
        let keys = keys(&b);
        match out
            .iter_mut()
            .find(|seen| keys.iter().any(|k| self::keys(seen).contains(k)))
        {
            Some(seen) => merge(seen, b),
            None => out.push(b),
        }
    }
    out
}

fn keys(b: &LocalBusiness) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(phone) = &b.phone {
        let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
        if digits.len() >= 7 {
            let tail = digits.len().saturating_sub(10);
            keys.push(format!("tel:{}", &digits[tail..]));
        }
    }
    if let Some(host) = b.website.as_deref().and_then(host) {
        keys.push(format!("host:{host}"));
    }
    let name: String = b
        .name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    let town = b.town.as_deref().unwrap_or("").to_lowercase();
    keys.push(format!("name:{name}|{town}"));
    keys
}

fn host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#', ':']).next()?.to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    (!host.is_empty()).then_some(host)
}

fn merge(seen: &mut LocalBusiness, b: LocalBusiness) {
    seen.category = seen.category.take().or(b.category);
    seen.town = seen.town.take().or(b.town);
    seen.region = seen.region.take().or(b.region);
    seen.website = seen.website.take().or(b.website);
    seen.phone = seen.phone.take().or(b.phone);
    seen.rating = seen.rating.or(b.rating);
    seen.review_count = seen.review_count.or(b.review_count);
    if seen.hours.is_empty() {
        seen.hours = b.hours;
    }
    seen.source_url = seen.source_url.take().or(b.source_url);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_a_painter_from_a_yoast_style_graph() {
        let html = r#"<html><head><script type="application/ld+json">
        {"@context":"https://schema.org","@graph":[
          {"@type":"WebSite","name":"Peace Painters","url":"https://peace.example"},
          {"@type":["HousePainter","LocalBusiness"],"name":"Peace Painters",
           "url":"https://peace.example/","telephone":"+1 (845) 555-0142",
           "address":{"@type":"PostalAddress","addressLocality":"Kingston","addressRegion":"NY"},
           "aggregateRating":{"ratingValue":"4.8","reviewCount":"37"},
           "openingHoursSpecification":[{"dayOfWeek":["https://schema.org/Monday","Tuesday"],"opens":"08:00","closes":"17:00"}]}
        ]}</script></head><body></body></html>"#;
        let data = crate::structured_data::extract_json_ld(html);
        let found = local_businesses(&data, Some("https://peace.example/contact"));
        assert_eq!(
            found,
            vec![LocalBusiness {
                name: "Peace Painters".into(),
                category: Some("HousePainter".into()),
                town: Some("Kingston".into()),
                region: Some("NY".into()),
                website: Some("https://peace.example/".into()),
                phone: Some("+1 (845) 555-0142".into()),
                rating: Some(4.8),
                review_count: Some(37),
                hours: vec!["Monday,Tuesday 08:00-17:00".into()],
                source_url: Some("https://peace.example/contact".into()),
            }]
        );
    }

    #[test]
    fn accepts_an_organization_with_address_and_phone_only() {
        let data = [
            json!({"@type":"Organization","name":"A","telephone":"845-555-0100","address":"1 Main St","openingHours":["Mo-Fr 09:00-17:00"]}),
        ];
        let found = local_businesses(&data, None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].category.as_deref(), Some("Organization"));
        assert_eq!(found[0].hours, vec!["Mo-Fr 09:00-17:00".to_string()]);
        assert_eq!(found[0].town, None);
    }

    #[test]
    fn ignores_articles_websites_and_bare_organizations() {
        let data = [
            json!({"@type":"Article","name":"10 painting tips","publisher":{"@type":"Organization","name":"P","telephone":"1","address":"x"}}),
            json!({"@type":"WebSite","name":"Site"}),
            json!({"@type":"Organization","name":"Logo only","url":"https://x.example"}),
        ];
        assert!(local_businesses(&data, None).is_empty());
    }

    #[test]
    fn dedupe_merges_on_phone_host_or_name_and_town() {
        let a = LocalBusiness {
            name: "Peace Painters".into(),
            phone: Some("(845) 555-0142".into()),
            source_url: Some("https://dir.example/a".into()),
            ..Default::default()
        };
        let same_phone = LocalBusiness {
            name: "Peace Painters LLC".into(),
            phone: Some("+1 845.555.0142".into()),
            website: Some("https://www.peace.example/".into()),
            rating: Some(4.8),
            ..Default::default()
        };
        let same_host = LocalBusiness {
            name: "PP".into(),
            website: Some("http://peace.example/about".into()),
            town: Some("Kingston".into()),
            ..Default::default()
        };
        let same_name_town = LocalBusiness {
            name: "Hudson Valley Painters".into(),
            town: Some("Beacon".into()),
            ..Default::default()
        };
        let other = LocalBusiness {
            name: "hudson valley painters!".into(),
            town: Some("beacon".into()),
            phone: Some("845-555-0199".into()),
            ..Default::default()
        };
        let merged = dedupe(vec![a, same_phone, same_host, same_name_town, other]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].name, "Peace Painters");
        assert_eq!(merged[0].rating, Some(4.8));
        assert_eq!(
            merged[0].website.as_deref(),
            Some("https://www.peace.example/")
        );
        assert_eq!(merged[0].town.as_deref(), Some("Kingston"));
        assert_eq!(merged[1].phone.as_deref(), Some("845-555-0199"));
    }
}

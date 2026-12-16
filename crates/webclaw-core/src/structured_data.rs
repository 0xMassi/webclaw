/// Extract structured data from HTML.
use std::sync::LazyLock;

use scraper::{Html, Selector};
use serde_json::{Map, Value};

static PRODUCT_META: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("meta[property^='product:']").unwrap());
static MAGENTO_INIT: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("script[type='text/x-magento-init']").unwrap());

pub fn extract_product_meta(doc: &Html) -> Option<Value> {
    let mut meta = Map::new();
    for tag in doc.select(&PRODUCT_META) {
        if let (Some(property), Some(content)) =
            (tag.value().attr("property"), tag.value().attr("content"))
        {
            meta.entry(property)
                .or_insert_with(|| Value::String(content.to_string()));
        }
    }
    (!meta.is_empty()).then(|| serde_json::json!({ "meta": meta }))
}

pub fn extract_magento_gallery(doc: &Html) -> Option<Value> {
    doc.select(&MAGENTO_INIT).find_map(|script| {
        let init: Value = serde_json::from_str(&script.text().collect::<String>()).ok()?;
        init.as_object()?.values().find_map(|widgets| {
            let data = widgets.get("mage/gallery/gallery")?.get("data")?;
            data.is_array()
                .then(|| serde_json::json!({ "gallery": data }))
        })
    })
}

/// Zero-allocation ASCII case-insensitive substring search.
fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Zero-allocation ASCII case-insensitive reverse substring search.
fn rfind_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(h.len());
    }
    h.windows(n.len()).rposition(|w| w.eq_ignore_ascii_case(n))
}

/// Extract all JSON-LD blocks from raw HTML.
///
/// Returns parsed JSON values, skipping any blocks that fail to parse.
/// Most e-commerce sites include Schema.org Product markup with prices,
/// sizes, availability, and images.
pub fn extract_json_ld(html: &str) -> Vec<Value> {
    let mut results = Vec::new();
    let needle = "application/ld+json";

    let mut search_from = 0;
    while let Some(tag_start) = find_ascii_case_insensitive(&html[search_from..], "<script") {
        let abs_start = search_from + tag_start;
        let tag_region = &html[abs_start..];

        let Some(tag_end_offset) = tag_region.find('>') else {
            break;
        };

        let opening_tag = &tag_region[..tag_end_offset];

        if find_ascii_case_insensitive(opening_tag, needle).is_none() {
            search_from = abs_start + tag_end_offset + 1;
            continue;
        }

        let content_start = abs_start + tag_end_offset + 1;
        let remaining = &html[content_start..];
        let Some(close_offset) = find_ascii_case_insensitive(remaining, "</script>") else {
            break;
        };

        let json_str = remaining[..close_offset].trim();
        search_from = content_start + close_offset + 9;

        if json_str.is_empty() {
            continue;
        }

        let parsed = serde_json::from_str::<Value>(json_str).or_else(|_| {
            let sanitized = sanitize_json_newlines(json_str);
            serde_json::from_str::<Value>(&sanitized)
        });
        match parsed {
            Ok(Value::Array(arr)) => results.extend(arr),
            Ok(val) => results.push(val),
            Err(_) => {}
        }
    }

    results
}

/// Extract `__NEXT_DATA__` from Next.js pages.
///
/// Next.js embeds server-rendered page data in:
/// `<script id="__NEXT_DATA__" type="application/json">{...}</script>`
///
/// Returns the `pageProps` object (the actual page data), skipping Next.js
/// internals like `buildId`, `isFallback`, etc.
pub fn extract_next_data(html: &str) -> Vec<Value> {
    let Some(id_pos) = html.find("__NEXT_DATA__") else {
        return Vec::new();
    };

    // Find the enclosing <script> tag
    let Some(tag_start) = rfind_ascii_case_insensitive(&html[..id_pos], "<script") else {
        return Vec::new();
    };
    let tag_region = &html[tag_start..];

    let Some(tag_end) = tag_region.find('>') else {
        return Vec::new();
    };

    let content_start = tag_start + tag_end + 1;
    let remaining = &html[content_start..];
    let Some(close) = find_ascii_case_insensitive(remaining, "</script>") else {
        return Vec::new();
    };

    let json_str = remaining[..close].trim();
    if json_str.len() < 20 {
        return Vec::new();
    }

    let Ok(data) = serde_json::from_str::<Value>(json_str) else {
        return Vec::new();
    };

    // Extract pageProps — the actual page data
    if let Some(page_props) = data.get("props").and_then(|p| p.get("pageProps"))
        && page_props.is_object()
        && page_props.as_object().is_some_and(|m| !m.is_empty())
    {
        return vec![page_props.clone()];
    }

    // Fallback: return the whole thing if pageProps is missing/empty
    if data.is_object() {
        vec![data]
    } else {
        Vec::new()
    }
}

/// Extract data from SvelteKit's `kit.start()` pattern.
///
/// SvelteKit embeds page data inside:
/// `kit.start(app, element, { data: [null, null, {"type":"data","data":{...}}] })`
///
/// Returns parsed JSON objects from the data array (skipping nulls).
pub fn extract_sveltekit(html: &str) -> Vec<Value> {
    let Some(kit_pos) = html.find("kit.start(") else {
        return Vec::new();
    };
    let region = &html[kit_pos..];

    let Some(data_offset) = region.find("data: [") else {
        return Vec::new();
    };
    let bracket_start = kit_pos + data_offset + "data: ".len();
    let bracket_region = &html[bracket_start..];

    let Some(balanced) = extract_balanced(bracket_region, b'[', b']') else {
        return Vec::new();
    };
    if balanced.len() < 50 {
        return Vec::new();
    }

    // SvelteKit uses JS object literals (unquoted keys). Convert to valid JSON.
    let json_str = js_literal_to_json(&balanced);
    let Ok(arr) = serde_json::from_str::<Vec<Value>>(&json_str) else {
        return Vec::new();
    };

    let mut results = Vec::new();
    for item in arr {
        if item.is_null() {
            continue;
        }
        // SvelteKit wraps as {"type":"data","data":{...}} — unwrap if present
        if let Some(inner) = item.get("data")
            && (inner.is_object() || inner.is_array())
        {
            results.push(inner.clone());
            continue;
        }
        if item.is_object() || item.is_array() {
            results.push(item);
        }
    }
    results
}

/// Convert a JS object literal to valid JSON by quoting unquoted keys.
///
/// Handles: `{foo:"bar", baz:123}` → `{"foo":"bar", "baz":123}`
/// Preserves already-quoted keys and string values.
fn js_literal_to_json(input: &str) -> String {
    let bytes = input.as_bytes();
    // Accumulate raw bytes, not `byte as char`. The input is valid UTF-8 and we
    // only ever copy its bytes verbatim or insert ASCII quotes, so the result is
    // guaranteed valid UTF-8 — copying byte-by-byte preserves multibyte
    // codepoints (e.g. accented/CJK string values) instead of mangling them
    // into Latin-1 mojibake.
    let mut out: Vec<u8> = Vec::with_capacity(input.len() + input.len() / 10);
    let mut i = 0;
    let len = bytes.len();

    while i < len {
        let b = bytes[i];

        // Skip through strings
        if b == b'"' {
            out.push(b'"');
            i += 1;
            while i < len {
                let c = bytes[i];
                out.push(c);
                i += 1;
                if c == b'\\' && i < len {
                    out.push(bytes[i]);
                    i += 1;
                } else if c == b'"' {
                    break;
                }
            }
            continue;
        }

        // After { or , — look for unquoted key followed by :
        if (b == b'{' || b == b',' || b == b'[') && i + 1 < len {
            out.push(b);
            i += 1;
            // Skip whitespace
            while i < len && bytes[i].is_ascii_whitespace() {
                out.push(bytes[i]);
                i += 1;
            }
            // Check if next is an unquoted identifier (key)
            if i < len && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                let key_start = i;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let key = &bytes[key_start..i];
                // Skip whitespace after key
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                // If followed by :, it's an unquoted key — quote it
                if i < len && bytes[i] == b':' {
                    out.push(b'"');
                    out.extend_from_slice(key);
                    out.push(b'"');
                } else {
                    // Not a key — might be a bare value like true/false/null
                    out.extend_from_slice(key);
                }
            }
            continue;
        }

        out.push(b);
        i += 1;
    }

    // Safe: we only copied bytes from valid-UTF-8 `input` plus ASCII quotes.
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Replace raw newlines/tabs inside JSON string values with escape sequences.
/// Walks the input tracking whether we're inside a quoted string; any literal
/// control character found inside quotes is replaced with its `\n`/`\t`/`\r`
/// escape. Characters outside strings are left untouched.
fn sanitize_json_newlines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escape_next = false;

    for ch in input.chars() {
        if escape_next {
            out.push(ch);
            escape_next = false;
            continue;
        }
        if ch == '\\' && in_string {
            out.push(ch);
            escape_next = true;
            continue;
        }
        if ch == '"' {
            in_string = !in_string;
            out.push(ch);
            continue;
        }
        if in_string {
            match ch {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                _ => out.push(ch),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Extract content between balanced brackets, handling string escaping.
fn extract_balanced(text: &str, open: u8, close: u8) -> Option<String> {
    if text.as_bytes().first()? != &open {
        return None;
    }
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escape_next = false;

    for (i, &b) in text.as_bytes().iter().enumerate() {
        if escape_next {
            escape_next = false;
            continue;
        }
        if b == b'\\' && in_string {
            escape_next = true;
            continue;
        }
        if b == b'"' {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(text[..=i].to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclosed_script_tags_scan_in_linear_time() {
        let html = "<script".repeat(200_000);
        let start = std::time::Instant::now();
        assert!(extract_json_ld(&html).is_empty());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn extracts_single_json_ld() {
        let html = r#"
            <html><head>
            <script type="application/ld+json">{"@type":"Product","name":"Test"}</script>
            </head><body></body></html>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["@type"], "Product");
        assert_eq!(results[0]["name"], "Test");
    }

    #[test]
    fn extracts_multiple_json_ld_blocks() {
        let html = r#"
            <script type="application/ld+json">{"@type":"WebSite","url":"https://example.com"}</script>
            <script type="application/ld+json">{"@type":"Product","name":"Shoe","offers":{"price":99.99}}</script>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["@type"], "WebSite");
        assert_eq!(results[1]["@type"], "Product");
    }

    #[test]
    fn handles_array_json_ld() {
        let html = r#"
            <script type="application/ld+json">[{"@type":"BreadcrumbList"},{"@type":"Product"}]</script>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn skips_invalid_json() {
        let html = r#"
            <script type="application/ld+json">{invalid json here}</script>
            <script type="application/ld+json">{"@type":"Product","name":"Valid"}</script>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["name"], "Valid");
    }

    #[test]
    fn ignores_regular_script_tags() {
        let html = r#"
            <script>console.log("not json-ld")</script>
            <script type="text/javascript">var x = 1;</script>
            <script type="application/ld+json">{"@type":"Product"}</script>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn handles_no_json_ld() {
        let html = "<html><body><p>No structured data here</p></body></html>";
        let results = extract_json_ld(html);
        assert!(results.is_empty());
    }

    #[test]
    fn case_insensitive_type() {
        let html = r#"
            <script type="Application/LD+JSON">{"@type":"Product"}</script>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn closing_tags_preserve_unicode_and_block_order() {
        let html = r#"
            <script type="application/ld+json">{"name":"İstanbul 🦀"}</ScRiPt>
            <script type="application/ld+json">[{"name":"ẞtraße"},{"name":"東京"}]</SCRIPT>
            <script type="application/ld+json">{"name":"last"}</script>
        "#;
        assert_eq!(
            extract_json_ld(html),
            serde_json::json!([
                {"name":"İstanbul 🦀"}, {"name":"ẞtraße"}, {"name":"東京"}, {"name":"last"}
            ])
            .as_array()
            .unwrap()
            .clone()
        );
    }

    #[test]
    fn unterminated_json_ld_is_skipped() {
        let html = r#"
            <script type="application/ld+json">{"name":"complete"}</script>
            <script type="application/ld+json">{"name":"unterminated"}
        "#;
        assert_eq!(
            extract_json_ld(html),
            vec![serde_json::json!({"name":"complete"})]
        );
    }

    #[test]
    fn handles_whitespace_in_json() {
        let html = r#"
            <script type="application/ld+json">
                {
                    "@type": "Product",
                    "name": "Test"
                }
            </script>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["name"], "Test");
    }

    #[test]
    fn empty_script_tag_skipped() {
        let html = r#"
            <script type="application/ld+json">   </script>
            <script type="application/ld+json">{"@type":"Product"}</script>
        "#;
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn handles_raw_newlines_in_json_ld() {
        let html = "<script type=\"application/ld+json\">{\"@type\":\"ProfilePage\",\"mainEntity\":{\"name\":\"Jay\",\"description\":\"Founder @ Bluesky\n\nWorking on stuff\n🌱\"}}</script>";
        let results = extract_json_ld(html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["@type"], "ProfilePage");
        let desc = results[0]["mainEntity"]["description"].as_str().unwrap();
        assert!(desc.contains("Founder"));
        assert!(desc.contains("Working on stuff"));
    }

    #[test]
    fn sanitize_preserves_valid_escapes() {
        let input = r#"{"text":"line1\nline2","raw":"has
newline"}"#;
        let sanitized = sanitize_json_newlines(input);
        let parsed: Value = serde_json::from_str(&sanitized).unwrap();
        assert_eq!(parsed["text"], "line1\nline2");
        assert_eq!(parsed["raw"], "has\nnewline");
    }

    #[test]
    fn js_literal_to_json_preserves_multibyte_utf8() {
        // Unquoted ASCII keys with accented and CJK string values (the shape
        // SvelteKit emits). The old `byte as char` path turned the multibyte
        // values into Latin-1 mojibake; they must now survive intact.
        let input = r#"{name:"déjà vu", city:"東京", emoji:"🌱"}"#;
        let json = js_literal_to_json(input);
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["name"], "déjà vu");
        assert_eq!(parsed["city"], "東京");
        assert_eq!(parsed["emoji"], "🌱");
    }
    #[test]
    fn product_meta_and_magento_gallery_reach_structured_data() {
        let html = r#"<html><head>
            <meta property="og:type" content="product" />
            <meta property="product:price:amount" content="1998.99"/>
            <meta property="product:price:currency" content="EUR"/>
            </head><body><h1>Spirit</h1><p>A small electric outboard.</p>
            <script type="text/x-magento-init">{"*":{"mage/cookies":{"path":"/"}}}</script>
            <script type="text/x-magento-init">
            {"[data-gallery-role=gallery-placeholder]":{"mage/gallery/gallery":{
              "data":[{"thumb":"https://shop.test/t/a.png","img":"https://shop.test/i/a.png","full":"https://shop.test/f/a.png","isMain":true},
                      {"thumb":"https://shop.test/t/b.jpg","img":"https://shop.test/i/b.jpg","full":"https://shop.test/f/b.jpg","isMain":false}]}}}
            </script>
            </body></html>"#;
        let result = crate::extract(html, Some("https://shop.test/spirit.html")).unwrap();
        let data = &result.structured_data;
        let meta = data.iter().find_map(|v| v.get("meta")).unwrap();
        assert_eq!(meta["product:price:amount"], "1998.99");
        assert_eq!(meta["product:price:currency"], "EUR");
        let gallery = data.iter().find_map(|v| v.get("gallery")).unwrap();
        assert_eq!(gallery.as_array().unwrap().len(), 2);
        assert_eq!(gallery[1]["full"], "https://shop.test/f/b.jpg");
        assert!(!data.iter().any(|v| v.to_string().contains("mage/cookies")));
    }

    #[test]
    fn pages_without_product_meta_or_gallery_add_nothing() {
        let html = r#"<html><head><meta property="og:title" content="Hi"/></head><body><p>Hello world</p></body></html>"#;
        let result = crate::extract(html, None).unwrap();
        assert!(result.structured_data.is_empty());
    }
}

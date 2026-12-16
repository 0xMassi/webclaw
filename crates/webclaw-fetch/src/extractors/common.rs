//! Shared lightweight helpers reused across vertical extractors.

/// Extract the lowercase-ready authority/host segment from a URL string without
/// full URL parsing (fast path for vertical `matches()` predicates).
pub(crate) fn host_of(url: &str) -> &str {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    after_scheme
        .split('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
}

/// Decode common HTML entities found inside attribute values and OG meta tags.
pub(crate) fn html_decode(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#064;", "@")
        .replace("&#x2022;", "•")
        .replace("&hellip;", "…")
}

/// Collapse runs of ASCII/Unicode whitespace into single spaces and trim edges.
pub(crate) fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip `http://schema.org/` or `https://schema.org/` from Schema.org enum URLs.
pub(crate) fn strip_schema_prefix(s: String) -> String {
    s.replace("http://schema.org/", "")
        .replace("https://schema.org/", "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_handles_ports_paths_and_queries() {
        assert_eq!(
            host_of("https://www.amazon.com/dp/B0CHX1W1XY?psc=1"),
            "www.amazon.com"
        );
        assert_eq!(host_of("http://example.com:8080/path"), "example.com");
        assert_eq!(host_of("https://sub.domain.co.uk#frag"), "sub.domain.co.uk");
    }

    #[test]
    fn html_decode_handles_common_entities() {
        assert_eq!(
            html_decode("A &amp; B &quot;hi&#39;s&quot; &#064;user&hellip;"),
            "A & B \"hi's\" @user…"
        );
    }
}

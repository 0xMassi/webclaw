//! Shared lightweight helpers reused across vertical extractors.

use serde::de::DeserializeOwned;

use crate::error::FetchError;
use crate::fetcher::Fetcher;

/// Fetch a public JSON API endpoint and deserialize it, translating 404, 401
/// (gated/auth-required), and non-200 statuses into actionable errors.
pub(crate) async fn fetch_json_api<T: DeserializeOwned>(
    client: &dyn Fetcher,
    api_name: &str,
    api_url: &str,
    not_found_label: &str,
) -> Result<T, FetchError> {
    let resp = client.fetch(api_url).await?;
    if resp.status == 404 {
        return Err(FetchError::Build(format!(
            "{api_name}: {not_found_label} not found"
        )));
    }
    if resp.status == 401 {
        return Err(FetchError::Build(format!(
            "{api_name}: {not_found_label} requires authentication (gated)"
        )));
    }
    if resp.status != 200 {
        return Err(FetchError::Build(format!(
            "{api_name} api returned status {}",
            resp.status
        )));
    }
    serde_json::from_str(&resp.html)
        .map_err(|e| FetchError::BodyDecode(format!("{api_name} parse: {e}")))
}

/// Extract the authority host from a URL string without heap allocation,
/// stripping optional `userinfo@` and `:port` while preserving IPv6 brackets.
pub(crate) fn host_of(url: &str) -> &str {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if let Some(end) = hostport.strip_prefix('[').and_then(|rest| rest.find(']')) {
        &hostport[..end + 2]
    } else {
        hostport.split(':').next().unwrap_or("")
    }
}

/// Decode common HTML entities found inside attribute values and OG meta tags
/// using the shared single-pass entity decoder.
pub(crate) fn html_decode(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    super::og::html_unescape(s)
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
        assert_eq!(
            host_of("https://github.com:pw@example.org/rust-lang/rust/issues/100"),
            "example.org"
        );
        assert_eq!(host_of("http://[::1]:8080/product/widget"), "[::1]");
    }

    #[test]
    fn html_decode_handles_common_entities() {
        assert_eq!(
            html_decode("A &amp; B &quot;hi&#39;s&quot; &#064;user&hellip;"),
            "A & B \"hi's\" @user…"
        );
    }
}

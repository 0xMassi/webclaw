//! Shared GitHub URL parsing and REST API fetch helpers for `github_*` verticals.

use serde::de::DeserializeOwned;

use super::common::host_of;
use crate::error::FetchError;
use crate::fetcher::Fetcher;

/// True when `url` points at `github.com` or `www.github.com`.
pub(crate) fn is_github_host(url: &str) -> bool {
    let host = host_of(url);
    host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("www.github.com")
}

/// Split the URL path (strictly before `?` or `#`) into non-empty segments.
pub(crate) fn path_segments(url: &str) -> Option<Vec<&str>> {
    let after_scheme = url.split("://").nth(1)?;
    let before_query = after_scheme.split(['?', '#']).next()?;
    let (_, path) = before_query.split_once('/')?;
    let trimmed = path.trim_end_matches('/');
    Some(trimmed.split('/').filter(|s| !s.is_empty()).collect())
}

/// Fetch a public GitHub REST API JSON endpoint anonymously (never leaking a
/// process-level `GITHUB_TOKEN` across untrusted callers or breaking public
/// fetches when a local token is expired) and translate 404 / 403 / non-200
/// statuses into actionable errors.
pub(crate) async fn fetch_github_json<T: DeserializeOwned>(
    client: &dyn Fetcher,
    vertical: &str,
    api_url: &str,
    not_found_label: &str,
) -> Result<T, FetchError> {
    let resp = client
        .fetch_with_headers(api_url, &[("Accept", "application/vnd.github+json")])
        .await?;

    if resp.status == 404 {
        return Err(FetchError::Build(format!(
            "{vertical}: {not_found_label} not found"
        )));
    }
    if resp.status == 403 {
        return Err(FetchError::Build(format!(
            "{vertical}: rate limited (60/hour unauth). Set GITHUB_TOKEN for 5,000/hour."
        )));
    }
    if resp.status != 200 {
        return Err(FetchError::Build(format!(
            "github api returned status {}",
            resp.status
        )));
    }

    serde_json::from_str(&resp.html)
        .map_err(|e| FetchError::BodyDecode(format!("{vertical} parse: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_segments_ignores_slashes_in_query() {
        assert_eq!(
            path_segments("https://github.com?next=/rust-lang/rust/releases/tag/1.85.0"),
            None
        );
        assert_eq!(
            path_segments("https://github.com/rust-lang/rust/releases/tag/1.85.0?foo=bar"),
            Some(vec!["rust-lang", "rust", "releases", "tag", "1.85.0"])
        );
    }

    #[test]
    fn is_github_host_rejects_userinfo_spoofing() {
        assert!(!is_github_host(
            "https://github.com:pw@example.org/rust-lang/rust/issues/100"
        ));
        assert!(is_github_host("https://github.com/rust-lang/rust"));
    }
}

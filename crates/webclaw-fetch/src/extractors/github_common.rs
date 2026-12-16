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

/// Split the URL path (without query/fragment/trailing slashes) into non-empty segments.
pub(crate) fn path_segments(url: &str) -> Option<Vec<&str>> {
    let path = url.split("://").nth(1)?.split_once('/').map(|(_, p)| p)?;
    let stripped = path.split(['?', '#']).next()?.trim_end_matches('/');
    Some(stripped.split('/').filter(|s| !s.is_empty()).collect())
}

/// Fetch a GitHub REST API JSON endpoint, attaching `GITHUB_TOKEN` when present
/// and translating 404 / 403 rate-limit / non-200 statuses into actionable errors.
pub(crate) async fn fetch_github_json<T: DeserializeOwned>(
    client: &dyn Fetcher,
    vertical: &str,
    api_url: &str,
    not_found_label: &str,
) -> Result<T, FetchError> {
    let auth = std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .map(|t| format!("Bearer {}", t.trim()));

    let resp = if let Some(ref bearer) = auth {
        client
            .fetch_with_headers(
                api_url,
                &[
                    ("Accept", "application/vnd.github+json"),
                    ("Authorization", bearer.as_str()),
                ],
            )
            .await?
    } else {
        client
            .fetch_with_headers(api_url, &[("Accept", "application/vnd.github+json")])
            .await?
    };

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

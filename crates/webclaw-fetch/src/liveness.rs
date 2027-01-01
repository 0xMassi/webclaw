//! Is a website still there? DNS, then HTTP, then a parked-domain check.
use serde::Serialize;

use crate::client::FetchResult;
use crate::fetcher::Fetcher;

/// Outcome of [`check_site`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteStatus {
    Live,
    /// The page answers, but it is a registrar or domain-for-sale page.
    Parked,
    /// The server answered, but refused this client (401, 403, 429): the site
    /// is up, usually behind bot protection.
    Blocked,
    /// The server answered with another HTTP 400 or above.
    HttpError,
    /// The name resolves, but no response came back.
    Unreachable,
    /// The host name does not resolve.
    NoDns,
    /// Not an http(s) URL with a host.
    Invalid,
}

/// Liveness of one URL.
#[derive(Debug, Clone, Serialize)]
pub struct SiteCheck {
    pub url: String,
    pub status: SiteStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
}

const PARKED_MARKERS: &[&str] = &[
    "this domain is for sale",
    "this domain may be for sale",
    "domain is for sale",
    "buy this domain",
    "the domain name is for sale",
    "this domain has been registered",
    "domain is parked",
    "parked free, courtesy of",
    "parkingcrew",
    "sedoparking",
    "bodis.com",
    "hugedomains.com",
    "afternic.com",
    "dan.com/buy-domain",
];

/// Check whether `url` still leads to a working site. Returns the fetched
/// page as well when there is one, so callers can extract from it without a
/// second request.
pub async fn check_site(fetcher: &dyn Fetcher, url: &str) -> (SiteCheck, Option<FetchResult>) {
    let mut check = SiteCheck {
        url: url.to_string(),
        status: SiteStatus::Invalid,
        http_status: None,
        final_url: None,
    };
    let Some((host, port)) = host_port(url) else {
        return (check, None);
    };
    if tokio::net::lookup_host((host.as_str(), port))
        .await
        .is_err()
    {
        check.status = SiteStatus::NoDns;
        return (check, None);
    }
    match fetcher.fetch(url).await {
        Ok(page) => {
            check.status = classify(page.status, &page.html, &page.url);
            check.http_status = Some(page.status);
            check.final_url = Some(page.url.clone());
            (check, Some(page))
        }
        Err(_) => {
            check.status = SiteStatus::Unreachable;
            (check, None)
        }
    }
}

fn host_port(url: &str) -> Option<(String, u16)> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.trim_matches(['[', ']']).to_string();
    Some((host, parsed.port_or_known_default()?))
}

fn classify(status: u16, html: &str, final_url: &str) -> SiteStatus {
    if matches!(status, 401 | 403 | 429) {
        return SiteStatus::Blocked;
    }
    if status >= 400 {
        return SiteStatus::HttpError;
    }
    let url = final_url.to_ascii_lowercase();
    let head: String = html.chars().take(20_000).collect::<String>().to_lowercase();
    if PARKED_MARKERS
        .iter()
        .any(|m| head.contains(m) || url.contains(m))
    {
        return SiteStatus::Parked;
    }
    SiteStatus::Live
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::FetchError;
    use async_trait::async_trait;

    struct Canned(u16, &'static str, &'static str);

    #[async_trait]
    impl Fetcher for Canned {
        async fn fetch(&self, _url: &str) -> Result<FetchResult, FetchError> {
            Ok(FetchResult {
                html: self.1.to_string(),
                document_bytes: None,
                status: self.0,
                url: self.2.to_string(),
                headers: http::HeaderMap::new(),
                elapsed: std::time::Duration::ZERO,
            })
        }
    }

    #[test]
    fn classifies_pages() {
        assert_eq!(classify(403, "", "https://p.example/"), SiteStatus::Blocked);
        assert_eq!(classify(429, "", "https://p.example/"), SiteStatus::Blocked);
        assert_eq!(
            classify(200, "<h1>Peace Painters</h1>", "https://p.example/"),
            SiteStatus::Live
        );
        assert_eq!(
            classify(404, "", "https://p.example/"),
            SiteStatus::HttpError
        );
        assert_eq!(
            classify(503, "", "https://p.example/"),
            SiteStatus::HttpError
        );
        assert_eq!(
            classify(200, "<p>This Domain Is For Sale!</p>", "https://p.example/"),
            SiteStatus::Parked
        );
        assert_eq!(
            classify(
                200,
                "",
                "https://www.hugedomains.com/domain_profile.cfm?d=p.example"
            ),
            SiteStatus::Parked
        );
    }

    #[test]
    fn rejects_non_http_urls() {
        assert_eq!(host_port("mailto:a@b.example"), None);
        assert_eq!(host_port("not a url"), None);
        assert_eq!(
            host_port("https://p.example/x"),
            Some(("p.example".into(), 443))
        );
        assert_eq!(
            host_port("http://p.example:8080"),
            Some(("p.example".into(), 8080))
        );
    }

    #[tokio::test]
    async fn unresolvable_host_is_no_dns_and_skips_the_fetch() {
        let fetcher = Canned(200, "should not be fetched", "");
        let (check, page) = check_site(&fetcher, "https://peace-painters.invalid/").await;
        assert_eq!(check.status, SiteStatus::NoDns);
        assert!(page.is_none());
    }

    #[tokio::test]
    async fn parked_page_comes_back_with_its_body() {
        let fetcher = Canned(200, "buy this domain", "https://localhost/");
        let (check, page) = check_site(&fetcher, "https://localhost/").await;
        assert_eq!(check.status, SiteStatus::Parked);
        assert_eq!(check.http_status, Some(200));
        assert!(page.is_some());
    }
}

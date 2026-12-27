//! POST /v1/crawl — synchronous BFS crawl.
//!
//! NOTE: this server is stateless — there is no job queue. Crawls run
//! inline and return when complete, so pages, depth and concurrency are
//! clamped (`max_pages` ≤ 500, `0` meaning 500; depth ≤ 10; concurrency
//! ≤ 20). For large crawls + async jobs, use the hosted API at
//! api.webclaw.io.

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use webclaw_fetch::{CrawlConfig, Crawler, FetchConfig};

use crate::{error::ApiError, state::AppState};

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct CrawlRequest {
    pub url: String,
    #[serde(alias = "maxDiscoveryDepth", alias = "maxDepth")]
    pub max_depth: Option<usize>,
    #[serde(alias = "limit", alias = "maxPages")]
    pub max_pages: Option<usize>,
    pub use_sitemap: bool,
    pub concurrency: Option<usize>,
    #[serde(alias = "allowSubdomains")]
    pub allow_subdomains: bool,
    #[serde(alias = "allowExternalLinks")]
    pub allow_external_links: bool,
    #[serde(alias = "includePaths", alias = "includePatterns")]
    pub include_patterns: Vec<String>,
    #[serde(alias = "excludePaths", alias = "excludePatterns")]
    pub exclude_patterns: Vec<String>,
    pub ignore_robots: bool,
}

pub async fn crawl(
    State(_state): State<AppState>,
    Json(req): Json<CrawlRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.url.trim().is_empty() {
        return Err(ApiError::bad_request("`url` is required"));
    }
    let url = webclaw_fetch::url_security::validate_public_http_url(&req.url).await?;
    let (max_pages, max_depth, concurrency) =
        crawl_limits(req.max_pages, req.max_depth, req.concurrency);

    let config = CrawlConfig {
        stream_only: false,
        fetch: FetchConfig::default(),
        max_depth,
        max_pages: Some(max_pages),
        concurrency,
        delay: Duration::from_millis(200),
        path_prefix: None,
        use_sitemap: req.use_sitemap,
        include_patterns: req.include_patterns,
        exclude_patterns: req.exclude_patterns,
        allow_subdomains: req.allow_subdomains,
        allow_external_links: req.allow_external_links,
        progress_tx: None,
        cancel_flag: None,
        respect_robots: !req.ignore_robots,
        checkpoint: None,
        on_page: None,
        query: None,
        stop_when_answered: false,
    };

    let crawler = Crawler::new(url.as_str(), config).map_err(ApiError::from)?;
    let result = crawler.crawl(url.as_str(), None).await;

    let pages: Vec<Value> = result
        .pages
        .iter()
        .map(|p| {
            json!({
                "url": p.url,
                "depth": p.depth,
                "metadata": p.extraction.as_ref().map(|e| &e.metadata),
                "markdown": p.extraction.as_ref().map(|e| e.content.markdown.as_str()).unwrap_or(""),
                "error": p.error,
            })
        })
        .collect();

    Ok(Json(json!({
        "url": req.url,
        "status": "completed",
        "total": result.total,
        "completed": result.ok,
        "errors": result.errors,
        "skipped_by_robots": result.skipped_by_robots,
        "elapsed_secs": result.elapsed_secs,
        "pages": pages,
    })))
}

const MAX_PAGES: usize = 500;
const MAX_DEPTH: usize = 10;
const MAX_CONCURRENCY: usize = 20;

fn crawl_limits(
    max_pages: Option<usize>,
    max_depth: Option<usize>,
    concurrency: Option<usize>,
) -> (usize, usize, usize) {
    let pages = match max_pages {
        None => 50,
        Some(0) => MAX_PAGES,
        Some(n) => n.min(MAX_PAGES),
    };
    (
        pages,
        max_depth.unwrap_or(3).min(MAX_DEPTH),
        concurrency.unwrap_or(5).clamp(1, MAX_CONCURRENCY),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crawl_limits_clamp_every_knob() {
        assert_eq!(crawl_limits(None, None, None), (50, 3, 5));
        assert_eq!(crawl_limits(Some(0), Some(0), Some(0)), (500, 0, 1));
        assert_eq!(
            crawl_limits(Some(1_000_000), Some(1_000), Some(1_000)),
            (500, 10, 20)
        );
    }

    #[test]
    fn crawl_request_accepts_camelcase_aliases() {
        let req: CrawlRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "maxDiscoveryDepth": 3,
            "limit": 25,
            "allowSubdomains": true,
            "allowExternalLinks": false,
            "includePaths": ["/docs/**"],
            "excludePaths": ["/blog/**"],
        }))
        .expect("camelCase CrawlRequest should deserialize");
        assert_eq!(req.max_depth, Some(3));
        assert_eq!(req.max_pages, Some(25));
        assert!(req.allow_subdomains);
        assert!(!req.allow_external_links);
        assert_eq!(req.include_patterns, vec!["/docs/**"]);
        assert_eq!(req.exclude_patterns, vec!["/blog/**"]);
    }
}

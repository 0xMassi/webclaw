//! POST /v1/batch — fetch + extract many URLs in parallel.
//!
//! A batch holds at most 100 URLs, streamed or not, so one request cannot
//! make the server fetch without end.
//!
//! Set `"stream": true` to get NDJSON instead: one JSON object per line,
//! written as each URL completes, in completion order.
//!
//! `concurrency` is bounded too, as politeness toward the sites being fetched.

use std::collections::HashSet;

use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, extract::State};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use webclaw_core::ExtractionOptions;
use webclaw_fetch::FetchError;
use webclaw_fetch::url_security::{validate_http_url, validate_public_http_url};

use crate::{error::ApiError, state::AppState};

/// Ceiling on in-flight requests. Politeness toward target sites.
const HARD_MAX_CONCURRENCY: usize = 20;
const MAX_BATCH_URLS: usize = 100;
const HOST_CHECK_CONCURRENCY: usize = 20;

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct BatchRequest {
    pub urls: Vec<String>,
    pub concurrency: Option<usize>,
    /// Stream NDJSON (one result per line, in completion order) instead of
    /// buffering the whole batch into a single JSON response.
    pub stream: bool,
    pub include_selectors: Vec<String>,
    pub exclude_selectors: Vec<String>,
    pub only_main_content: bool,
}

async fn validate_urls<'a, F, T>(
    urls: &'a [String],
    check: impl Fn(&'a str) -> F,
) -> Result<Vec<String>, FetchError>
where
    F: Future<Output = Result<T, FetchError>>,
{
    let mut hosts = HashSet::new();
    let checks: Vec<F> = urls
        .iter()
        .filter(|url| match validate_http_url(url) {
            Ok(parsed) => hosts.insert(parsed.host_str().map(str::to_owned)),
            Err(_) => true,
        })
        .map(|url| check(url))
        .collect();
    stream::iter(checks)
        .buffered(HOST_CHECK_CONCURRENCY)
        .try_for_each(|_| std::future::ready(Ok(())))
        .await?;
    urls.iter()
        .map(|url| validate_http_url(url).map(String::from))
        .collect()
}

pub async fn batch(
    State(state): State<AppState>,
    Json(req): Json<BatchRequest>,
) -> Result<Response, ApiError> {
    if req.urls.is_empty() {
        return Err(ApiError::bad_request("`urls` is required"));
    }
    if req.urls.len() > MAX_BATCH_URLS {
        return Err(ApiError::bad_request(format!(
            "`urls` holds at most {MAX_BATCH_URLS} entries"
        )));
    }
    let safe_urls = validate_urls(&req.urls, validate_public_http_url).await?;

    let concurrency = req.concurrency.unwrap_or(5).clamp(1, HARD_MAX_CONCURRENCY);

    let options = ExtractionOptions {
        include_selectors: req.include_selectors,
        exclude_selectors: req.exclude_selectors,
        only_main_content: req.only_main_content,
        include_raw_html: false,
        cancel: None,
    };

    if req.stream {
        let client = std::sync::Arc::clone(state.fetch());
        let lines = client
            .fetch_and_extract_batch_stream(safe_urls, concurrency, options)
            .map(|r| {
                let value = match r.result {
                    Ok(extraction) => json!({
                        "url": r.url,
                        "ok": true,
                        "metadata": extraction.metadata,
                        "markdown": extraction.content.markdown,
                    }),
                    Err(e) => json!({ "url": r.url, "ok": false, "error": e.to_string() }),
                };
                let mut line = serde_json::to_string(&value).unwrap_or_else(|e| {
                    json!({ "ok": false, "error": format!("serialize failed: {e}") }).to_string()
                });
                line.push('\n');
                Ok::<_, std::convert::Infallible>(line)
            });

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .body(Body::from_stream(lines))
            .map_err(|e| ApiError::internal(format!("failed to start stream: {e}")));
    }

    let url_refs: Vec<&str> = safe_urls.iter().map(|s| s.as_str()).collect();
    let results = state
        .fetch()
        .fetch_and_extract_batch_with_options(&url_refs, concurrency, &options)
        .await;

    let mut ok = 0usize;
    let mut errors = 0usize;
    let mut out: Vec<Value> = Vec::with_capacity(results.len());
    for r in results {
        match r.result {
            Ok(extraction) => {
                ok += 1;
                out.push(json!({
                    "url": r.url,
                    "metadata": extraction.metadata,
                    "markdown": extraction.content.markdown,
                }));
            }
            Err(e) => {
                errors += 1;
                out.push(json!({
                    "url": r.url,
                    "error": e.to_string(),
                }));
            }
        }
    }

    Ok(Json(json!({
        "total": out.len(),
        "completed": ok,
        "errors": errors,
        "results": out,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use super::*;

    fn numbered_hosts(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| format!("https://h{i}.example.com/"))
            .collect()
    }

    #[tokio::test]
    async fn host_checks_overlap_up_to_the_limit() {
        let urls = numbered_hosts(MAX_BATCH_URLS);
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let safe = validate_urls(&urls, async |_: &str| {
            peak.fetch_max(running.fetch_add(1, SeqCst) + 1, SeqCst);
            tokio::task::yield_now().await;
            running.fetch_sub(1, SeqCst);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(safe, urls);
        assert_eq!(peak.into_inner(), HOST_CHECK_CONCURRENCY);
    }

    #[tokio::test]
    async fn first_bad_url_in_input_order_decides_the_error() {
        let finished = Mutex::new(Vec::new());
        let urls = numbered_hosts(8);
        let err = validate_urls(&urls, async |url: &str| {
            let host = url.trim_start_matches("https://").split('.').next();
            let yields = match host {
                Some("h2") => 5,
                Some("h5") => 0,
                _ => return Ok(()),
            };
            for _ in 0..yields {
                tokio::task::yield_now().await;
            }
            finished.lock().unwrap().push(url.to_owned());
            Err::<(), _>(FetchError::InvalidUrl(url.to_owned()))
        })
        .await
        .unwrap_err();
        assert_eq!(finished.into_inner().unwrap(), [&*urls[5], &*urls[2]]);
        assert!(matches!(err, FetchError::InvalidUrl(url) if url == urls[2]));

        let mixed = ["https://down.example.com/", "ftp://a.example.com/"].map(String::from);
        let err = validate_urls(&mixed, async |url: &str| {
            Err::<(), _>(FetchError::InvalidUrl(url.to_owned()))
        })
        .await
        .unwrap_err();
        assert!(matches!(err, FetchError::InvalidUrl(url) if url == mixed[0]));
    }

    #[tokio::test]
    async fn each_host_is_checked_once() {
        let urls = [
            "https://a.example.com/1",
            " https://A.example.com/2 ",
            "https://b.example.com",
            "http://a.example.com:8080/3",
        ]
        .map(String::from);
        let checked = Mutex::new(Vec::new());
        let safe = validate_urls(&urls, async |url: &str| {
            checked.lock().unwrap().push(url.to_owned());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(checked.into_inner().unwrap(), [&*urls[0], &*urls[2]]);
        assert_eq!(
            safe,
            [
                "https://a.example.com/1",
                "https://a.example.com/2",
                "https://b.example.com/",
                "http://a.example.com:8080/3",
            ]
        );
    }
}

//! POST /v1/scrape — fetch a URL, run extraction, return the requested
//! formats. JSON shape mirrors the hosted-API response where possible so
//! migrating from self-hosted → cloud is a config change, not a code one.

use axum::response::{IntoResponse, Response};
use axum::{Json, extract::State};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use webclaw_core::{ExtractionOptions, diff::diff, llm::to_llm_text};

use crate::{error::ApiError, state::AppState};

const MAX_BUNDLES: usize = 20;
const MAX_BUNDLE_BYTES: usize = 3 * 1024 * 1024;
const BUNDLE_FETCH_CONCURRENCY: usize = 6;

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct ScrapeRequest {
    pub url: String,
    /// Multi-URL batch mode (1-100 URLs). Mutually exclusive with `url`.
    pub urls: Option<Vec<String>>,
    /// Max concurrent URLs in multi-URL (`urls`) mode (default 5, max 20).
    pub concurrency: Option<usize>,
    /// Stream NDJSON lines in multi-URL (`urls`) mode.
    pub stream: bool,
    /// Output formats. Allowed: "markdown", "text", "llm", "json", "html",
    /// "rawHtml", "links", "brand", "summary", "endpoints", "extract", "diff".
    /// Defaults to ["markdown"] (or ["extract"] when `extract`/`schema`/`prompt`
    /// is provided without explicit formats). Accepts a single string ("format")
    /// or an array ("formats") for hosted-API compatibility.
    #[serde(alias = "format")]
    pub formats: Option<ScrapeFormats>,
    #[serde(alias = "includeTags", alias = "includeSelectors")]
    pub include_selectors: Vec<String>,
    #[serde(alias = "excludeTags", alias = "excludeSelectors")]
    pub exclude_selectors: Vec<String>,
    #[serde(alias = "onlyMainContent")]
    pub only_main_content: bool,
    /// Structured extraction options (`schema` and/or `prompt`).
    #[serde(alias = "jsonOptions")]
    pub extract: Option<super::extract::ExtractOptions>,
    /// Top-level shorthand for `extract.schema` (drop-in migration from `/v1/extract`).
    pub schema: Option<Value>,
    /// Top-level shorthand for `extract.prompt` (drop-in migration from `/v1/extract`).
    pub prompt: Option<String>,
    /// Previous extraction snapshot for the "diff" format.
    pub previous: Option<super::diff::PreviousSnapshot>,
    /// Maximum sentences for the "summary" format (1-50, default 3).
    #[serde(alias = "maxSentences")]
    pub max_sentences: Option<usize>,
    /// Optional LLM model override for the "summary" / "extract" formats.
    pub model: Option<String>,
    /// Include third-party API hosts in the "endpoints" format (default: false).
    #[serde(alias = "includeThirdParty")]
    pub include_third_party: bool,
    /// Maximum `<script src>` bundles to scan for "endpoints" (1-20, default 20).
    #[serde(alias = "maxBundles")]
    pub max_bundles: Option<usize>,
}

impl ScrapeRequest {
    fn effective_extract(&self) -> Result<Option<super::extract::ExtractOptions>, ApiError> {
        let has_top_level = self.schema.is_some() || self.prompt.is_some();
        if self.extract.is_some() && has_top_level {
            return Err(ApiError::bad_request(
                "Use either \"extract\" or top-level \"schema\"/\"prompt\", not both",
            ));
        }
        if let Some(ref opts) = self.extract {
            return Ok(Some(opts.clone()));
        }
        if has_top_level {
            return Ok(Some(super::extract::ExtractOptions {
                schema: self.schema.clone(),
                prompt: self.prompt.clone(),
            }));
        }
        Ok(None)
    }

    fn resolve_formats(&self) -> Vec<String> {
        let explicit = self
            .formats
            .as_ref()
            .map(ScrapeFormats::as_vec)
            .unwrap_or_default();
        if !explicit.is_empty() {
            return explicit;
        }
        if self.extract.is_some() || self.schema.is_some() || self.prompt.is_some() {
            vec!["extract".into()]
        } else if self.previous.is_some() {
            vec!["diff".into()]
        } else {
            vec!["markdown".into()]
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ScrapeFormats {
    One(String),
    Many(Vec<String>),
}

impl Default for ScrapeFormats {
    fn default() -> Self {
        Self::Many(vec!["markdown".into()])
    }
}

impl ScrapeFormats {
    fn as_vec(&self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s.clone()],
            Self::Many(v) => v.clone(),
        }
    }
}

fn validate_formats(
    req: &ScrapeRequest,
    formats: &[String],
) -> Result<Option<super::extract::ExtractOptions>, ApiError> {
    if !req.url.trim().is_empty() && req.urls.is_some() {
        return Err(ApiError::bad_request(
            "Use either `url` or `urls`, not both",
        ));
    }
    if req.urls.is_none() && (req.concurrency.is_some() || req.stream) {
        return Err(ApiError::bad_request(
            "`concurrency` and `stream` require `urls`",
        ));
    }
    for f in formats {
        if !matches!(
            f.as_str(),
            "markdown"
                | "text"
                | "llm"
                | "html"
                | "rawHtml"
                | "json"
                | "links"
                | "brand"
                | "summary"
                | "endpoints"
                | "extract"
                | "diff"
        ) {
            return Err(ApiError::bad_request(format!(
                "unknown format: '{f}' (allowed: markdown, text, llm, html, rawHtml, json, links, brand, summary, endpoints, extract, diff)"
            )));
        }
    }
    let effective_extract = req.effective_extract()?;
    let wants_extract = formats.iter().any(|f| f == "extract");
    match (&effective_extract, wants_extract) {
        (Some(opts), true) => opts.validate()?,
        (None, false) => {}
        _ => {
            return Err(ApiError::bad_request(
                "extract format and extract options (schema/prompt) must be provided together",
            ));
        }
    }
    let wants_diff = formats.iter().any(|f| f == "diff");
    match (&req.previous, wants_diff) {
        (Some(_), true) | (None, false) => {}
        (None, true) => {
            return Err(ApiError::bad_request(
                "the diff format requires a `previous` snapshot",
            ));
        }
        (Some(_), false) => {
            return Err(ApiError::bad_request("`previous` requires the diff format"));
        }
    }
    let wants_summary = formats.iter().any(|f| f == "summary");
    if let Some(max_sentences) = req.max_sentences {
        if !wants_summary {
            return Err(ApiError::bad_request(
                "max_sentences requires the summary format",
            ));
        }
        if !(1..=50).contains(&max_sentences) {
            return Err(ApiError::bad_request(
                "max_sentences must be between 1 and 50",
            ));
        }
    }
    let wants_endpoints = formats.iter().any(|f| f == "endpoints");
    if req.include_third_party && !wants_endpoints {
        return Err(ApiError::bad_request(
            "include_third_party requires the endpoints format",
        ));
    }
    if let Some(max_bundles) = req.max_bundles {
        if !wants_endpoints {
            return Err(ApiError::bad_request(
                "max_bundles requires the endpoints format",
            ));
        }
        if max_bundles == 0 {
            return Err(ApiError::bad_request("max_bundles must be at least 1"));
        }
    }
    Ok(effective_extract)
}

async fn extract_endpoints_from_html(
    state: &AppState,
    html: &str,
    final_url: &str,
    include_third_party: bool,
    max_bundles: Option<usize>,
) -> Value {
    let cap = max_bundles.unwrap_or(MAX_BUNDLES).min(MAX_BUNDLES);
    let mut srcs = webclaw_core::endpoints::script_srcs(html, final_url);
    srcs.truncate(cap);

    let bundles: Vec<(String, String)> = stream::iter(srcs)
        .map(|src| async move {
            let Ok(safe) = webclaw_fetch::url_security::validate_public_http_url(&src).await else {
                return None;
            };
            match state.fetch().fetch(safe.as_str()).await {
                Ok(mut r) => {
                    if r.html.len() > MAX_BUNDLE_BYTES {
                        let mut end = MAX_BUNDLE_BYTES;
                        while !r.html.is_char_boundary(end) {
                            end -= 1;
                        }
                        r.html.truncate(end);
                    }
                    Some((src, r.html))
                }
                Err(_) => None,
            }
        })
        .buffered(BUNDLE_FETCH_CONCURRENCY)
        .filter_map(|item| async move { item })
        .collect()
        .await;

    let html_owned = html.to_owned();
    let final_url_owned = final_url.to_owned();
    let report = tokio::task::spawn_blocking(move || {
        webclaw_core::endpoints::extract_endpoints(&html_owned, &final_url_owned, &bundles)
    })
    .await
    .unwrap_or_default();

    let endpoints: Vec<&webclaw_core::endpoints::DiscoveredEndpoint> = report
        .endpoints
        .iter()
        .filter(|e| include_third_party || e.first_party)
        .collect();

    json!({
        "bundles_scanned": report.bundles_scanned,
        "endpoint_count": endpoints.len(),
        "endpoints": endpoints,
        "hosts": report.hosts,
        "truncated": report.truncated,
    })
}

pub async fn scrape(
    State(state): State<AppState>,
    Json(req): Json<ScrapeRequest>,
) -> Result<Response, ApiError> {
    if let Some(urls) = req.urls {
        if !req.url.trim().is_empty() {
            return Err(ApiError::bad_request(
                "Use either `url` or `urls`, not both",
            ));
        }
        let batch_req = super::batch::BatchRequest {
            urls,
            concurrency: req.concurrency,
            stream: req.stream,
            include_selectors: req.include_selectors,
            exclude_selectors: req.exclude_selectors,
            only_main_content: req.only_main_content,
        };
        return super::batch::batch(State(state), Json(batch_req)).await;
    }
    if req.url.trim().is_empty() {
        return Err(ApiError::bad_request("`url` is required"));
    }
    let formats = req.resolve_formats();
    let extract_opts = validate_formats(&req, &formats)?;
    let url = webclaw_fetch::url_security::validate_public_http_url(&req.url).await?;

    let wants_brand = formats.iter().any(|f| f == "brand");
    let wants_summary = formats.iter().any(|f| f == "summary");
    let wants_endpoints = formats.iter().any(|f| f == "endpoints");
    let wants_diff = formats.iter().any(|f| f == "diff");
    let needs_raw_html = formats
        .iter()
        .any(|f| matches!(f.as_str(), "html" | "rawHtml"))
        || wants_brand
        || wants_endpoints;

    let options = ExtractionOptions {
        include_selectors: req.include_selectors,
        exclude_selectors: req.exclude_selectors,
        only_main_content: req.only_main_content,
        include_raw_html: needs_raw_html,
        cancel: None,
    };

    let extraction = state
        .fetch()
        .fetch_and_extract_with_options(url.as_str(), &options)
        .await?;

    let final_url = extraction
        .metadata
        .url
        .clone()
        .unwrap_or_else(|| url.to_string());
    let needs_llm = formats.iter().any(|f| f == "llm") || wants_summary;
    let (extraction, llm_text) = if needs_llm {
        let final_url_for_llm = final_url.clone();
        tokio::task::spawn_blocking(move || {
            let llm = to_llm_text(&extraction, Some(&final_url_for_llm));
            (extraction, Some(llm))
        })
        .await
        .map_err(|e| ApiError::internal(format!("llm formatting task failed: {e}")))?
    } else {
        (extraction, None)
    };

    let raw_html = extraction.content.raw_html.as_deref().unwrap_or_default();
    let brand_fut = async {
        if !wants_brand {
            return Ok::<Option<Value>, ApiError>(None);
        }
        super::brand::extract_brand_from_html(&state, raw_html, &final_url)
            .await
            .map(Some)
    };
    let summary_fut = async {
        if !wants_summary {
            return Ok::<Option<String>, ApiError>(None);
        }
        let text = llm_text.as_deref().unwrap_or_default();
        if text.trim().is_empty() {
            return Err(ApiError::Extract(
                "no extractable content on page".to_string(),
            ));
        }
        super::summarize::summarize_content(text, req.max_sentences, req.model.as_deref())
            .await
            .map(Some)
    };
    let endpoints_fut = async {
        if !wants_endpoints {
            return Ok::<Option<Value>, ApiError>(None);
        }
        Ok(Some(
            extract_endpoints_from_html(
                &state,
                raw_html,
                &final_url,
                req.include_third_party,
                req.max_bundles,
            )
            .await,
        ))
    };

    let extract_content = if extract_opts.is_some() {
        if extraction.content.markdown.trim().is_empty() {
            extraction.content.plain_text.as_str()
        } else {
            extraction.content.markdown.as_str()
        }
    } else {
        ""
    };
    let extract_fut = async {
        match extract_opts.as_ref() {
            Some(opts) => {
                super::extract::extract_from_content(extract_content, opts, req.model.as_deref())
                    .await
                    .map(Some)
            }
            None => Ok::<Option<Value>, ApiError>(None),
        }
    };
    let diff_fut = async {
        if !wants_diff {
            return Ok::<Option<Value>, ApiError>(None);
        }
        let Some(prev) = req.previous else {
            return Err(ApiError::bad_request(
                "the diff format requires a `previous` snapshot",
            ));
        };
        let previous = prev.into_extraction();
        let current = extraction.clone();
        let result = tokio::task::spawn_blocking(move || diff(&previous, &current))
            .await
            .map_err(|e| ApiError::Extract(format!("diff worker failed: {e}")))?;
        Ok(Some(json!({
            "status": result.status,
            "diff": result.text_diff,
            "metadata_changes": result.metadata_changes,
            "links_added": result.links_added,
            "links_removed": result.links_removed,
            "word_count_delta": result.word_count_delta,
        })))
    };

    let (brand, summary, endpoints, extracted, diff_val) =
        tokio::try_join!(brand_fut, summary_fut, endpoints_fut, extract_fut, diff_fut)?;

    let mut obj = serde_json::Map::new();
    obj.insert("url".into(), json!(final_url));
    obj.insert("metadata".into(), json!(extraction.metadata));

    for f in &formats {
        match f.as_str() {
            "markdown" => {
                obj.insert("markdown".into(), json!(extraction.content.markdown));
            }
            "text" => {
                obj.insert("text".into(), json!(extraction.content.plain_text));
            }
            "llm" => {
                if let Some(ref llm) = llm_text {
                    obj.insert("llm".into(), json!(llm));
                }
            }
            "html" => {
                if let Some(raw) = &extraction.content.raw_html {
                    obj.insert("html".into(), json!(raw));
                }
            }
            "rawHtml" => {
                if let Some(raw) = &extraction.content.raw_html {
                    obj.insert("rawHtml".into(), json!(raw));
                }
            }
            "links" => {
                obj.insert("links".into(), json!(extraction.content.links));
            }
            "json" => {
                obj.insert("json".into(), json!(extraction));
            }
            "brand" => {
                if let Some(ref val) = brand {
                    obj.insert("brand".into(), val.clone());
                }
            }
            "summary" => {
                if let Some(ref val) = summary {
                    obj.insert("summary".into(), json!(val));
                }
            }
            "endpoints" => {
                if let Some(ref val) = endpoints {
                    obj.insert("endpoints".into(), val.clone());
                }
            }
            "extract" => {
                if let Some(ref val) = extracted {
                    obj.insert("extract".into(), val.clone());
                }
            }
            "diff" => {
                if let Some(ref val) = diff_val {
                    obj.insert("diff".into(), val.clone());
                }
            }
            _ => {}
        }
    }

    if !extraction.structured_data.is_empty() {
        obj.insert("structured_data".into(), json!(extraction.structured_data));
    }

    Ok(Json(Value::Object(obj)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_formats_accepts_known_and_rejects_unknown() {
        let valid: Vec<String> = [
            "markdown",
            "text",
            "llm",
            "html",
            "rawHtml",
            "json",
            "links",
            "brand",
            "summary",
            "endpoints",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let req = ScrapeRequest::default();
        assert!(validate_formats(&req, &valid).is_ok());

        let err = validate_formats(&req, &["markdown".into(), "bogus".into()]).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(msg) if msg.contains("bogus")));
    }

    #[test]
    fn validate_formats_rejects_mismatched_format_options() {
        let bad_summary = ScrapeRequest {
            max_sentences: Some(3),
            ..Default::default()
        };
        assert!(validate_formats(&bad_summary, &["markdown".into()]).is_err());
        assert!(validate_formats(&bad_summary, &["summary".into()]).is_ok());

        let zero_sentences = ScrapeRequest {
            max_sentences: Some(0),
            ..Default::default()
        };
        assert!(validate_formats(&zero_sentences, &["summary".into()]).is_err());

        let bad_endpoints = ScrapeRequest {
            include_third_party: true,
            ..Default::default()
        };
        assert!(validate_formats(&bad_endpoints, &["markdown".into()]).is_err());
        assert!(validate_formats(&bad_endpoints, &["endpoints".into()]).is_ok());
    }

    #[test]
    fn scrape_request_accepts_camelcase_aliases() {
        let req: ScrapeRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "formats": ["markdown", "summary", "endpoints"],
            "onlyMainContent": true,
            "includeTags": ["article"],
            "excludeTags": ["nav"],
            "maxSentences": 4,
            "includeThirdParty": true,
            "maxBundles": 8,
        }))
        .expect("camelCase ScrapeRequest should deserialize");
        assert!(req.only_main_content);
        assert_eq!(req.include_selectors, vec!["article"]);
        assert_eq!(req.exclude_selectors, vec!["nav"]);
        assert_eq!(req.max_sentences, Some(4));
        assert!(req.include_third_party);
        assert_eq!(req.max_bundles, Some(8));
    }

    #[test]
    fn scrape_request_unifies_extract_diff_and_batch() {
        // Top-level prompt auto-selects "extract" format (drop-in from /v1/extract)
        let prompt_req: ScrapeRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "prompt": "Extract title and price",
        }))
        .expect("top-level prompt should deserialize");
        let formats = prompt_req.resolve_formats();
        assert_eq!(formats, vec!["extract"]);
        assert!(validate_formats(&prompt_req, &formats).is_ok());

        // Top-level schema + explicit formats works
        let schema_req: ScrapeRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "formats": ["markdown", "extract"],
            "schema": {"type": "object"},
        }))
        .expect("schema + formats should deserialize");
        assert!(validate_formats(&schema_req, &schema_req.resolve_formats()).is_ok());

        // Passing both extract and top-level prompt fails cleanly
        let both_req: ScrapeRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "extract": {"prompt": "a"},
            "prompt": "b",
        }))
        .expect("should deserialize");
        assert!(validate_formats(&both_req, &both_req.resolve_formats()).is_err());

        // Previous snapshot auto-selects "diff" format
        let diff_req: ScrapeRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "previous": {"markdown": "old content"},
        }))
        .expect("diff snapshot should deserialize");
        let diff_formats = diff_req.resolve_formats();
        assert_eq!(diff_formats, vec!["diff"]);
        assert!(validate_formats(&diff_req, &diff_formats).is_ok());

        // Batch urls + url mutually exclusive
        let bad_batch: ScrapeRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "urls": ["https://example.org"],
        }))
        .expect("should deserialize");
        assert!(validate_formats(&bad_batch, &bad_batch.resolve_formats()).is_err());
    }
}

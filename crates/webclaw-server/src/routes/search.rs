//! POST /v1/search — web search via Serper.dev using the operator's own key.
//!
//! Enabled only when the server is started with `SERPER_API_KEY` set
//! (get a free key at serper.dev). Without it, this route returns 501 so
//! self-hosters know the capability exists but isn't configured.
//!
//! With `scrape: true`, each result page is fetched + extracted to
//! markdown via the shared [`webclaw_fetch::FetchClient`]. A per-result
//! fetch failure leaves that result's `content` null; it never fails the
//! whole search.

use std::fmt::Write as _;

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use webclaw_llm::{CompletionRequest, LlmProvider, Message, ProviderChain, strip_thinking_tags};

use crate::{error::ApiError, state::AppState};

const MAX_RESEARCH_PAGE_CHARS: usize = 6_000;
const MAX_RESEARCH_CONTEXT_CHARS: usize = 60_000;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Search,
    Research,
}

#[derive(Debug, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    /// Execution mode: `"search"` (default) or `"research"` (search + scrape + LLM report).
    pub mode: Option<SearchMode>,
    /// Shorthand for `mode: "research"`.
    #[serde(default)]
    pub deep: bool,
    /// Max results to return (default 5, clamped to 1..=10). Accepts `limit` alias.
    #[serde(default = "default_num_results", alias = "limit")]
    pub num_results: usize,
    /// Country code for localization (e.g. "us", "gb", "it").
    pub country: Option<String>,
    /// Language code for localization (e.g. "en", "it").
    pub lang: Option<String>,
    /// When true, fetch + extract each result page and include its markdown.
    #[serde(default)]
    pub scrape: bool,
    /// Optional LLM model override when `mode: "research"` or `deep: true`.
    pub model: Option<String>,
}

impl SearchRequest {
    fn is_research_mode(&self) -> bool {
        self.mode == Some(SearchMode::Research) || self.deep
    }
}

fn default_num_results() -> usize {
    5
}

fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

pub async fn search(
    State(state): State<AppState>,
    Json(req): Json<SearchRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.query.trim().is_empty() {
        return Err(ApiError::bad_request("`query` is required"));
    }

    let serper_key = state.serper_api_key().ok_or_else(|| {
        ApiError::not_implemented(
            "search is not configured: start the server with SERPER_API_KEY set \
             (get a free key at serper.dev)",
        )
    })?;

    let is_research = req.is_research_mode();
    let opts = webclaw_fetch::SearchOptions {
        num_results: req.num_results,
        country: req.country.clone(),
        lang: req.lang.clone(),
        scrape: req.scrape || is_research,
    };

    let results = webclaw_fetch::search(state.fetch(), serper_key, &req.query, &opts)
        .await
        .map_err(|e| ApiError::internal(format!("search failed: {e}")))?;

    if !is_research {
        return Ok(Json(json!({
            "query": req.query,
            "count": results.len(),
            "results": results,
        })));
    }

    let chain = ProviderChain::default().await;
    if chain.is_empty() {
        return Err(ApiError::Llm(
            "research mode requires an LLM provider (set OLLAMA_HOST, OPENAI_API_KEY, GEMINI_API_KEY, ANTHROPIC_API_KEY, ATLASCLOUD_API_KEY, or ORCAROUTER_API_KEY)"
                .to_string(),
        ));
    }

    let mut context = String::new();
    let mut sources = Vec::new();
    for (idx, item) in results.iter().enumerate() {
        let excerpt = item
            .content
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or(item.snippet.as_str());
        let clipped = truncate_chars(excerpt, MAX_RESEARCH_PAGE_CHARS);
        if context.len() + clipped.len() <= MAX_RESEARCH_CONTEXT_CHARS {
            let _ = writeln!(
                context,
                "[{}] {} ({})\n{}\n",
                idx + 1,
                item.title,
                item.link,
                clipped
            );
        }
        sources.push(json!({
            "index": idx + 1,
            "url": item.link,
            "title": item.title,
        }));
    }

    let completion = CompletionRequest {
        model: req.model.unwrap_or_default(),
        messages: vec![
            Message {
                role: "system".into(),
                content: "You are a concise, factual research analyst. Synthesize a clear Markdown report answering the user's query using ONLY the supplied web sources. Cite sources inline as [1], [2], etc. Never fabricate facts not present in the sources.".into(),
            },
            Message {
                role: "user".into(),
                content: format!("Query: {}\n\nSources:\n{}", req.query, context),
            },
        ],
        temperature: Some(0.2),
        max_tokens: Some(4096),
        json_mode: false,
    };

    let raw_report = chain.complete(&completion).await?;
    let report = strip_thinking_tags(&raw_report);

    Ok(Json(json!({
        "query": req.query,
        "mode": "research",
        "report": report,
        "sources": sources,
        "count": sources.len(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_request_accepts_research_mode_and_limit_alias() {
        let req: SearchRequest = serde_json::from_value(json!({
            "query": "rust wasm",
            "mode": "research",
            "limit": 8,
        }))
        .expect("should deserialize research SearchRequest");
        assert!(req.is_research_mode());
        assert_eq!(req.num_results, 8);

        let deep_req: SearchRequest = serde_json::from_value(json!({
            "query": "rust wasm",
            "deep": true,
        }))
        .expect("should deserialize deep SearchRequest");
        assert!(deep_req.is_research_mode());
    }
}

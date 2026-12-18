//! POST /v1/extract — LLM-powered structured extraction.
//!
//! Two modes:
//! * `schema` — JSON Schema describing what to extract.
//! * `prompt` — natural-language instructions.
//!
//! At least one must be provided. The provider chain is built per
//! request from env (Ollama -> OpenAI -> Anthropic). Self-hosters
//! get the same fallback behaviour as the CLI.

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use webclaw_llm::{ProviderChain, extract::extract_json, extract::extract_with_prompt};

use crate::{error::ApiError, state::AppState};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ExtractOptions {
    pub schema: Option<Value>,
    pub prompt: Option<String>,
}

impl ExtractOptions {
    pub(crate) fn validate(&self) -> Result<(), ApiError> {
        if self.schema.as_ref().is_some_and(|s| !s.is_object()) {
            return Err(ApiError::bad_request("extract.schema must be an object"));
        }
        if self.prompt.as_ref().is_some_and(|p| p.trim().is_empty()) {
            return Err(ApiError::bad_request("extract.prompt must not be empty"));
        }
        if self.schema.is_none() && self.prompt.is_none() {
            return Err(ApiError::bad_request(
                "either `schema` or `prompt` is required",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct ExtractRequest {
    pub url: String,
    pub schema: Option<Value>,
    pub prompt: Option<String>,
    /// Optional override of the provider model name (e.g. `gpt-4o-mini`).
    pub model: Option<String>,
}

pub(crate) async fn extract_from_content(
    content: &str,
    opts: &ExtractOptions,
    model: Option<&str>,
) -> Result<Value, ApiError> {
    if content.trim().is_empty() {
        return Err(ApiError::Extract(
            "no extractable content on page".to_string(),
        ));
    }

    let chain = ProviderChain::default().await;
    if chain.is_empty() {
        return Err(ApiError::Llm(
            "no LLM providers configured (set OLLAMA_HOST, OPENAI_API_KEY, GEMINI_API_KEY, ANTHROPIC_API_KEY, ATLASCLOUD_API_KEY, or ORCAROUTER_API_KEY)"
                .to_string(),
        ));
    }

    let data = if let Some(schema) = opts.schema.as_ref() {
        extract_json(content, schema, &chain, model).await?
    } else {
        let prompt = opts.prompt.as_deref().unwrap_or_default();
        extract_with_prompt(content, prompt, &chain, model).await?
    };

    Ok(data)
}

pub async fn extract(
    State(state): State<AppState>,
    Json(req): Json<ExtractRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.url.trim().is_empty() {
        return Err(ApiError::bad_request("`url` is required"));
    }
    let opts = ExtractOptions {
        schema: req.schema,
        prompt: req.prompt,
    };
    opts.validate()?;
    let url = webclaw_fetch::url_security::validate_public_http_url(&req.url).await?;

    // Fetch + extract first so we feed the LLM clean markdown instead of
    // raw HTML. Cheaper tokens, better signal.
    let extraction = state.fetch().fetch_and_extract(url.as_str()).await?;
    let content = if extraction.content.markdown.trim().is_empty() {
        extraction.content.plain_text
    } else {
        extraction.content.markdown
    };
    let data = extract_from_content(&content, &opts, req.model.as_deref()).await?;

    Ok(Json(json!({
        "url": req.url,
        "data": data,
    })))
}

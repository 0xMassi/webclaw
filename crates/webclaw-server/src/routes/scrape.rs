//! POST /v1/scrape — fetch a URL, run extraction, return the requested
//! formats. JSON shape mirrors the hosted-API response where possible so
//! migrating from self-hosted → cloud is a config change, not a code one.

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use webclaw_core::{ExtractionOptions, llm::to_llm_text};

use crate::{error::ApiError, state::AppState};

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct ScrapeRequest {
    pub url: String,
    /// Output formats. Allowed: "markdown", "text", "llm", "json", "html".
    /// Defaults to ["markdown"]. Accepts a single string ("format")
    /// or an array ("formats") for hosted-API compatibility.
    #[serde(alias = "format")]
    pub formats: ScrapeFormats,
    #[serde(alias = "includeTags", alias = "includeSelectors")]
    pub include_selectors: Vec<String>,
    #[serde(alias = "excludeTags", alias = "excludeSelectors")]
    pub exclude_selectors: Vec<String>,
    #[serde(alias = "onlyMainContent")]
    pub only_main_content: bool,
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

fn validate_formats(formats: &[String]) -> Result<(), ApiError> {
    for f in formats {
        if !matches!(f.as_str(), "markdown" | "text" | "llm" | "html" | "json") {
            return Err(ApiError::bad_request(format!(
                "unknown format: '{f}' (allowed: markdown, text, llm, html, json)"
            )));
        }
    }
    Ok(())
}

pub async fn scrape(
    State(state): State<AppState>,
    Json(req): Json<ScrapeRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.url.trim().is_empty() {
        return Err(ApiError::bad_request("`url` is required"));
    }
    let formats = req.formats.as_vec();
    validate_formats(&formats)?;
    let url = webclaw_fetch::url_security::validate_public_http_url(&req.url).await?;

    let options = ExtractionOptions {
        include_selectors: req.include_selectors,
        exclude_selectors: req.exclude_selectors,
        only_main_content: req.only_main_content,
        include_raw_html: formats.iter().any(|f| f == "html"),
        cancel: None,
    };

    let extraction = state
        .fetch()
        .fetch_and_extract_with_options(url.as_str(), &options)
        .await?;

    let needs_llm = formats.iter().any(|f| f == "llm");
    let (extraction, llm_text) = if needs_llm {
        tokio::task::spawn_blocking(move || {
            let llm = to_llm_text(&extraction, extraction.metadata.url.as_deref());
            (extraction, Some(llm))
        })
        .await
        .map_err(|e| ApiError::internal(format!("llm formatting task failed: {e}")))?
    } else {
        (extraction, None)
    };

    let mut obj = serde_json::Map::new();
    obj.insert(
        "url".into(),
        json!(
            extraction
                .metadata
                .url
                .clone()
                .unwrap_or_else(|| url.to_string())
        ),
    );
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
            "json" => {
                obj.insert("json".into(), json!(extraction));
            }
            _ => {}
        }
    }

    if !extraction.structured_data.is_empty() {
        obj.insert("structured_data".into(), json!(extraction.structured_data));
    }

    Ok(Json(Value::Object(obj)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_formats_accepts_known_and_rejects_unknown() {
        let valid: Vec<String> = ["markdown", "text", "llm", "html", "json"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(validate_formats(&valid).is_ok());

        let err = validate_formats(&["markdown".into(), "bogus".into()]).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(msg) if msg.contains("bogus")));
    }

    #[test]
    fn scrape_request_accepts_camelcase_aliases() {
        let req: ScrapeRequest = serde_json::from_value(json!({
            "url": "https://example.com",
            "onlyMainContent": true,
            "includeTags": ["article"],
            "excludeTags": ["nav"],
        }))
        .expect("camelCase ScrapeRequest should deserialize");
        assert!(req.only_main_content);
        assert_eq!(req.include_selectors, vec!["article"]);
        assert_eq!(req.exclude_selectors, vec!["nav"]);
    }
}

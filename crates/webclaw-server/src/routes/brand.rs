//! POST /v1/brand — extract brand identity (colors, fonts, logo) from a page.
//!
//! Pure DOM/CSS analysis — no LLM, no network beyond the page fetch itself.

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use webclaw_core::brand::extract_brand;

use crate::{error::ApiError, state::AppState};

#[derive(Debug, Deserialize)]
pub struct BrandRequest {
    pub url: String,
}

pub async fn brand(
    State(state): State<AppState>,
    Json(req): Json<BrandRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.url.trim().is_empty() {
        return Err(ApiError::bad_request("`url` is required"));
    }
    let url = webclaw_fetch::url_security::validate_public_http_url(&req.url).await?;

    let fetched = state.fetch().fetch(url.as_str()).await?;
    let brand = extract_brand_from_html(&state, &fetched.html, &fetched.url).await?;

    Ok(Json(json!({
        "url": req.url,
        "brand": brand,
    })))
}

/// Extract a brand identity from already-fetched HTML, enriching with
/// same-site stylesheets and running the CPU-bound parser off the async pool.
pub(crate) async fn extract_brand_from_html(
    state: &AppState,
    html: &str,
    final_url: &str,
) -> Result<Value, ApiError> {
    let enriched =
        webclaw_fetch::enrich_html_with_stylesheets(state.fetch(), html, final_url).await;
    let final_url = final_url.to_owned();
    let brand = tokio::task::spawn_blocking(move || extract_brand(&enriched, Some(&final_url)))
        .await
        .map_err(|e| ApiError::Extract(format!("brand worker failed: {e}")))?;
    serde_json::to_value(brand).map_err(|e| ApiError::internal(e.to_string()))
}

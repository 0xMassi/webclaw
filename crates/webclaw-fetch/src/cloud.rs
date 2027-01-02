//! Cloud API fallback client for api.webclaw.io.
//!
//! When local fetch hits bot protection or a JS-only SPA, callers can
//! fall back to the hosted API. A Cloudflare challenge can also be solved
//! locally, in a browser this crate launches (see
//! `render::RenderOptions::solve` with the `browser` feature); [`smart_fetch`]
//! tries that first when the client is set up for it. This module is the
//! shared home for that flow: previously
//! duplicated between `webclaw-mcp/src/cloud.rs` and
//! `webclaw-cli/src/cloud.rs`.
//!
//! ## Architecture
//!
//! - [`CloudClient`] — thin reqwest wrapper around the api.webclaw.io
//!   REST surface. Typed errors for the four HTTP failures callers act
//!   on differently (401 / 402 / 429 / other) plus network + parse.
//! - [`is_bot_protected`] / [`needs_js_rendering`] — pure detectors on
//!   response bodies. The detection patterns are public (CF / DataDome
//!   challenge-page signatures) so these live in OSS without leaking
//!   any moat.
//! - [`smart_fetch`] — try-local-then-escalate flow returning an
//!   [`webclaw_core::ExtractionResult`] or raw cloud JSON. Kept on the original
//!   `Result<_, String>` signature so the existing MCP / CLI call
//!   sites work unchanged.
//! - [`smart_fetch_html`] — new convenience for the vertical-extractor
//!   pattern: just give me antibot-bypassed HTML so I can run my own
//!   parser on it. Returns the typed [`CloudError`] so extractors can
//!   emit precise "upgrade your plan" / "invalid key" messages.
//!
//! ## Cloud response shape and `synthesize_html`
//!
//! `api.webclaw.io/v1/scrape` deliberately does **not** return a
//! `html` field even when `formats=["html"]` is requested. By design
//! the cloud API returns a parsed bundle:
//!
//! ```text
//! {
//!   "url":             "https://...",
//!   "metadata":        { title, description, image, site_name, ... },  // OG / meta tags
//!   "structured_data": [ { "@type": "...", ... }, ... ],               // JSON-LD blocks
//!   "markdown":        "# Page Title\n\n...",                          // cleaned markdown
//!   "antibot":         { engine, path, user_agent },                   // bypass telemetry
//!   "cache":           { status, age_seconds }
//! }
//! ```
//!
//! [`CloudClient::fetch_html`] reassembles that bundle back into a
//! minimal synthetic HTML document so the existing local extractor
//! parsers (JSON-LD walkers, OG regex, DOM-regex) run unchanged over
//! cloud output. Each `structured_data` entry becomes a
//! `<script type="application/ld+json">` tag; each `metadata` field
//! becomes a `<meta property="og:...">` tag; `markdown` lands in a
//! `<pre>` inside the body. Callers that walk Schema.org blocks see
//! exactly what they'd see on a real live page.
//!
//! Amazon-style DOM-regex fallbacks (`#productTitle`, `#landingImage`)
//! won't hit on the synthesised HTML — those IDs only exist on live
//! Amazon pages. Extractors that need DOM regex keep OG meta tag
//! fallbacks for that reason.
//!
//! OSS users without `WEBCLAW_API_KEY` get a clear error pointing at
//! signup when a site is blocked; nothing fails silently. Cloud users
//! get the escalation for free.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use http::HeaderMap;
use serde_json::{Value, json};
use thiserror::Error;
use tracing::{debug, info, warn};

// Client type isn't needed here anymore now that smart_fetch* takes
// `&dyn Fetcher`. Kept as a comment for historical context: this
// module used to import FetchClient directly before v0.5.1.

// ---------------------------------------------------------------------------
// URLs + defaults — keep in one place so "change the signup link" is a
// single-commit edit.
// ---------------------------------------------------------------------------

const API_BASE_DEFAULT: &str = "https://api.webclaw.io/v1";
const HOSTED_SCRAPE_CEILING_SECS: u64 = 135;
const DEFAULT_TIMEOUT_SECS: u64 = 150;
const _: () = assert!(DEFAULT_TIMEOUT_SECS > HOSTED_SCRAPE_CEILING_SECS);

const SIGNUP_URL: &str = "https://webclaw.io/signup";
const PRICING_URL: &str = "https://webclaw.io/pricing";
const KEYS_URL: &str = "https://webclaw.io/dashboard/api-keys";

/// Environment variable with the most credits one process may spend on the
/// cloud API. `0` turns every credit-spending call off; unset means no cap.
pub const CREDIT_CAP_ENV: &str = "WEBCLAW_CLOUD_CREDIT_CAP";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Structured cloud-fallback error. Variants correspond to the HTTP
/// outcomes callers act on differently — a 401 needs a different UX
/// than a 402 which needs a different UX than a network blip.
///
/// Display messages end with an actionable URL so API consumers can
/// surface them to users verbatim.
#[derive(Debug, Error)]
pub enum CloudError {
    /// No `WEBCLAW_API_KEY` configured. Returned by [`smart_fetch_html`]
    /// and friends when they hit bot protection but have no client to
    /// escalate to.
    #[error(
        "this site is behind antibot protection. \
         Set WEBCLAW_API_KEY to unlock automatic cloud bypass. \
         Free tier: {SIGNUP_URL}"
    )]
    NotConfigured,

    /// HTTP 401 — the key is present but rejected.
    #[error(
        "WEBCLAW_API_KEY rejected (HTTP 401). \
         Check or regenerate your key at {KEYS_URL}"
    )]
    Unauthorized,

    /// HTTP 402 — the key is valid but the plan doesn't cover the call.
    #[error(
        "your plan doesn't include this endpoint / site (HTTP 402). \
         Upgrade at {PRICING_URL}"
    )]
    InsufficientPlan,

    /// HTTP 429 — rate limit.
    #[error(
        "cloud API rate limit reached (HTTP 429). \
         Wait a moment or upgrade at {PRICING_URL}"
    )]
    RateLimited,

    /// HTTP 4xx / 5xx the caller probably can't do anything specific
    /// about. Body is truncated to a sensible length for logs.
    #[error("cloud API returned HTTP {status}: {body}")]
    ServerError { status: u16, body: String },

    /// The call would go past the credit cap, so it was not sent. See
    /// [`CREDIT_CAP_ENV`].
    #[error(
        "this needs the cloud API, but {CREDIT_CAP_ENV} allows {limit} credits and {used} are \
         used. Nothing was spent. Raise the cap, or restart to count from zero"
    )]
    CreditCapReached { used: u64, limit: u64 },

    #[error("cloud request failed: {0}")]
    Network(String),

    #[error("cloud response parse failed: {0}")]
    ParseFailed(String),
}

impl CloudError {
    /// Build from a non-success HTTP response, routing well-known
    /// statuses to dedicated variants.
    fn from_status_and_body(status: u16, body: String) -> Self {
        match status {
            401 => Self::Unauthorized,
            402 => Self::InsufficientPlan,
            429 => Self::RateLimited,
            _ => Self::ServerError {
                status,
                body: truncate(&body, 500).to_string(),
            },
        }
    }
}

impl From<reqwest::Error> for CloudError {
    fn from(e: reqwest::Error) -> Self {
        Self::Network(e.to_string())
    }
}

/// Backwards-compatibility bridge: a lot of pre-existing MCP / CLI call
/// sites `use .await?` into functions returning `Result<_, String>`.
/// Having this `From` impl means those sites keep compiling while we
/// migrate them to the typed error over time.
impl From<CloudError> for String {
    fn from(e: CloudError) -> Self {
        e.to_string()
    }
}

impl From<CloudError> for crate::FetchError {
    fn from(err: CloudError) -> Self {
        Self::Build(err.to_string())
    }
}

fn truncate(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((byte_pos, _)) => &text[..byte_pos],
        None => text,
    }
}

// ---------------------------------------------------------------------------
// CloudClient
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CreditCap {
    limit: u64,
    used: AtomicU64,
}

impl CreditCap {
    fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicU64::new(0),
        })
    }

    fn reserve(&self, cost: u64) -> Result<(), CloudError> {
        let mut used = self.used.load(Ordering::SeqCst);
        loop {
            let Some(total) = used.checked_add(cost).filter(|total| *total <= self.limit) else {
                return Err(CloudError::CreditCapReached {
                    used,
                    limit: self.limit,
                });
            };
            match self
                .used
                .compare_exchange(used, total, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Ok(()),
                Err(current) => used = current,
            }
        }
    }

    fn refund(&self, cost: u64) {
        self.used.fetch_sub(cost, Ordering::SeqCst);
    }
}

fn credit_cap_from(value: Option<&str>) -> Option<Arc<CreditCap>> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    Some(CreditCap::new(value.parse().unwrap_or_else(|_| {
        warn!("{CREDIT_CAP_ENV} is not a whole number, so no cloud credits will be spent");
        0
    })))
}

fn process_credit_cap() -> Option<Arc<CreditCap>> {
    static CAP: OnceLock<Option<Arc<CreditCap>>> = OnceLock::new();
    CAP.get_or_init(|| credit_cap_from(std::env::var(CREDIT_CAP_ENV).ok().as_deref()))
        .clone()
}

fn credit_cost(endpoint: &str, body: &Value) -> u64 {
    match endpoint {
        "research" => 0,
        "search" if body["scrape"] == false => 1,
        "search" => 1 + body["num_results"].as_u64().unwrap_or(5),
        _ => body["urls"].as_array().map_or(1, |urls| urls.len() as u64),
    }
}

/// Thin reqwest client around api.webclaw.io. Cloneable cheaply — the
/// inner `reqwest::Client` already refcounts its connection pool.
#[derive(Clone)]
pub struct CloudClient {
    api_key: String,
    base_url: String,
    http: reqwest::Client,
    credit_cap: Option<Arc<CreditCap>>,
}

impl CloudClient {
    /// Build from an explicit key (e.g. a `--api-key` CLI flag) or fall
    /// back to the `WEBCLAW_API_KEY` env var. Returns `None` when
    /// neither is set / both are empty.
    ///
    /// This is the function call sites should use by default — it's
    /// what both the CLI and MCP want.
    pub fn new(explicit_key: Option<&str>) -> Option<Self> {
        explicit_key
            .map(String::from)
            .or_else(|| std::env::var("WEBCLAW_API_KEY").ok())
            .filter(|k| !k.trim().is_empty())
            .map(Self::with_key)
    }

    /// Build from `WEBCLAW_API_KEY` env only. Thin wrapper kept for
    /// readability at call sites that never accept a flag.
    pub fn from_env() -> Option<Self> {
        Self::new(None)
    }

    /// Build with an explicit key. Useful when the caller already has
    /// a key from somewhere other than env or a flag (e.g. loaded from
    /// config). `WEBCLAW_API_URL` overrides the API base, including `/v1`.
    /// Clients built here share the process-wide cap in [`CREDIT_CAP_ENV`].
    pub fn with_key(api_key: impl Into<String>) -> Self {
        let base = std::env::var("WEBCLAW_API_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| API_BASE_DEFAULT.into());
        Self {
            credit_cap: process_credit_cap(),
            ..Self::with_key_and_base(api_key, base)
        }
    }

    /// Build with an explicit key and base URL. Used by integration
    /// tests and staging deployments.
    pub fn with_key_and_base(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
            credit_cap: None,
        }
    }

    /// Refuse calls once this client and its clones have spent `limit`
    /// credits. `0` refuses every call that costs credits. Scrape, batch,
    /// extract and search calls count at their real price, research at 0 and
    /// any other endpoint at 1 per call.
    #[must_use]
    pub fn with_credit_cap(mut self, limit: u64) -> Self {
        self.credit_cap = Some(CreditCap::new(limit));
        self
    }

    /// Credits spent so far and the cap, when one is set.
    pub fn credit_cap(&self) -> Option<(u64, u64)> {
        self.credit_cap
            .as_ref()
            .map(|cap| (cap.used.load(Ordering::SeqCst), cap.limit))
    }

    /// Whether the credit cap still leaves room for one page.
    pub fn has_credit(&self) -> bool {
        self.credit_cap().is_none_or(|(used, limit)| used < limit)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Generic POST. Endpoint may be `"scrape"` or `"/scrape"` — we
    /// normalise the slash. With a credit cap, the call's cost is reserved
    /// first and given back when the API refuses the call without charging.
    pub async fn post(&self, endpoint: &str, body: Value) -> Result<Value, CloudError> {
        let endpoint = endpoint.trim_start_matches('/');
        let cost = credit_cost(endpoint, &body);
        if let Some(cap) = &self.credit_cap
            && cost > 0
        {
            cap.reserve(cost)?;
        }
        let refund = || {
            if let Some(cap) = &self.credit_cap {
                cap.refund(cost);
            }
        };
        let sent = self
            .http
            .post(format!("{}/{endpoint}", self.base_url))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .await;
        let resp = match sent {
            Ok(resp) => resp,
            Err(e) => {
                if e.is_connect() {
                    refund();
                }
                return Err(e.into());
            }
        };
        let result = parse_cloud_response(resp).await;
        match result {
            Err(
                CloudError::Unauthorized | CloudError::InsufficientPlan | CloudError::RateLimited,
            ) => refund(),
            Err(CloudError::ServerError { status, .. })
                if endpoint != "extract" || status < 500 =>
            {
                refund();
            }
            _ => {}
        }
        result
    }

    /// Generic GET.
    pub async fn get(&self, endpoint: &str) -> Result<Value, CloudError> {
        let url = format!("{}/{}", self.base_url, endpoint.trim_start_matches('/'));
        let resp = self
            .http
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .send()
            .await?;
        parse_cloud_response(resp).await
    }

    /// `POST /v1/scrape` with the caller's extraction options. This is
    /// the public "do everything" surface: the cloud side handles
    /// fetch + antibot + JS render + extraction + formatting.
    pub async fn scrape(
        &self,
        url: &str,
        formats: &[&str],
        include_selectors: &[String],
        exclude_selectors: &[String],
        only_main_content: bool,
    ) -> Result<Value, CloudError> {
        let mut body = json!({ "url": url, "formats": formats });
        if only_main_content {
            body["only_main_content"] = json!(true);
        }
        if !include_selectors.is_empty() {
            body["include_selectors"] = json!(include_selectors);
        }
        if !exclude_selectors.is_empty() {
            body["exclude_selectors"] = json!(exclude_selectors);
        }
        self.post("scrape", body).await
    }

    /// Get antibot-bypassed page data back as a synthetic HTML string.
    ///
    /// `api.webclaw.io/v1/scrape` intentionally does not return raw
    /// HTML: it returns pre-parsed `structured_data` (JSON-LD blocks)
    /// plus `metadata` (title, description, OG tags, image) plus a
    /// `markdown` body. We reassemble those into a minimal HTML doc
    /// that looks enough like the real page for our local extractor
    /// parsers to run unchanged: each JSON-LD block gets emitted as a
    /// `<script type="application/ld+json">` tag, metadata gets
    /// emitted as OG `<meta>` tags, and the markdown lands in the
    /// body. Extractors that walk JSON-LD (ecommerce_product,
    /// trustpilot_reviews, ebay_listing, etsy_listing, amazon_product)
    /// see exactly the same shapes they'd see from a live HTML fetch.
    pub async fn fetch_html(&self, url: &str) -> Result<String, CloudError> {
        let resp = self.scrape(url, &["markdown"], &[], &[], false).await?;
        Ok(synthesize_html(&resp))
    }
}

/// Reassemble a minimal HTML document from a cloud `/v1/scrape`
/// response so existing HTML-based extractor parsers can run against
/// cloud output without a separate code path.
fn synthesize_html(resp: &Value) -> String {
    let mut out = String::with_capacity(8_192);
    out.push_str("<html><head>\n");

    // Metadata → OG meta tags. Keep keys stable with what local
    // extractors read: og:title, og:description, og:image, og:site_name.
    if let Some(meta) = resp.get("metadata").and_then(|m| m.as_object()) {
        for (src_key, og_key) in [
            ("title", "title"),
            ("description", "description"),
            ("image", "image"),
            ("site_name", "site_name"),
        ] {
            if let Some(val) = meta.get(src_key).and_then(|v| v.as_str())
                && !val.is_empty()
            {
                let _ = writeln!(
                    out,
                    "<meta property=\"og:{og_key}\" content=\"{}\">",
                    html_escape_attr(val)
                );
            }
        }
    }

    // Structured data blocks → <script type="application/ld+json">.
    // Serialise losslessly so extract_json_ld's parser gets the same
    // shape it would get from a real page.
    if let Some(blocks) = resp.get("structured_data").and_then(|v| v.as_array()) {
        for block in blocks {
            if let Ok(s) = serde_json::to_string(block) {
                out.push_str("<script type=\"application/ld+json\">");
                out.push_str(&s);
                out.push_str("</script>\n");
            }
        }
    }

    out.push_str("</head><body>\n");

    // Markdown body → plaintext in <body>. Extractors that regex over
    // <div> IDs won't hit here, but they won't hit on local cloud
    // bypass either. OK to keep minimal.
    if let Some(md) = resp.get("markdown").and_then(|v| v.as_str()) {
        out.push_str("<pre>");
        out.push_str(&html_escape_text(md));
        out.push_str("</pre>\n");
    }

    out.push_str("</body></html>");
    out
}

fn html_escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn html_escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const MAX_CLOUD_BODY_BYTES: usize = 50 * 1024 * 1024;

async fn read_reqwest_body_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, CloudError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(CloudError::ParseFailed(format!(
            "cloud response body {len} bytes exceeds cap {max_bytes}"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CloudError::ParseFailed(format!(
                "cloud response body exceeds cap {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn parse_cloud_response(resp: reqwest::Response) -> Result<Value, CloudError> {
    let status = resp.status();
    let bytes = read_reqwest_body_capped(resp, MAX_CLOUD_BODY_BYTES).await?;
    if status.is_success() {
        return serde_json::from_slice(&bytes).map_err(|e| CloudError::ParseFailed(e.to_string()));
    }
    let body = String::from_utf8_lossy(&bytes).into_owned();
    Err(CloudError::from_status_and_body(status.as_u16(), body))
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Apply [`webclaw_core::focus()`] to the text fields of a cloud scrape
/// response: `markdown`, `llm`, `text` and `plain_text`, at the top level
/// and under `content`.
pub fn focus_cloud_response(resp: &mut Value, query: &str) {
    fn focus_fields(object: &mut Value, query: &str) {
        for key in ["markdown", "llm", "text", "plain_text"] {
            if let Some(Value::String(text)) = object.get_mut(key) {
                *text = webclaw_core::focus(text, query);
            }
        }
    }
    focus_fields(resp, query);
    if let Some(content) = resp.get_mut("content") {
        focus_fields(content, query);
    }
    if let Some(content) = resp.pointer_mut("/extraction/content") {
        focus_fields(content, query);
    }
}

/// Rewrite the markdown of a hosted API response with numbered link
/// citations, as [`webclaw_core::to_citations`] does for a local page.
pub fn cite_cloud_response(resp: &mut Value, page_url: Option<&str>) {
    for path in [
        "/markdown",
        "/content/markdown",
        "/extraction/content/markdown",
    ] {
        if let Some(Value::String(text)) = resp.pointer_mut(path) {
            *text = webclaw_core::to_citations(text, page_url);
        }
    }
}

/// True when a fetched response body is a bot-protection challenge or
/// block page rather than the content the caller asked for. Conservative:
/// it fires on patterns that mark the whole page as a challenge, and on a
/// Turnstile widget only when the page is small.
pub fn is_bot_protected(html: &str, headers: &HeaderMap) -> bool {
    blocked(html, headers, true)
}

fn blocked(html: &str, headers: &HeaderMap, widgets_block: bool) -> bool {
    if is_cloudflare_challenge(html, headers) || headers.get("cf-mitigated").is_some() {
        return true;
    }
    if contains_ignore_case(html, "cf-spinner")
        && (contains_ignore_case(html, "just a moment")
            || contains_ignore_case(html, "checking your browser"))
    {
        return true;
    }
    if widgets_block
        && html.len() < 100_000
        && (contains_ignore_case(html, "cf-turnstile")
            || contains_ignore_case(html, "challenges.cloudflare.com/turnstile"))
    {
        return true;
    }
    if contains_ignore_case(html, "geo.captcha-delivery.com")
        || contains_ignore_case(html, "captcha-delivery.com/captcha")
    {
        return true;
    }
    if contains_ignore_case(html, "awswaf-captcha")
        || contains_ignore_case(html, "aws-waf-client-browser")
    {
        return true;
    }
    if html.len() < 10_000
        && contains_ignore_case(html, "interstitial-spinner")
        && contains_ignore_case(html, "verifying your connection")
    {
        return true;
    }
    if html.len() < 100_000
        && contains_ignore_case(html, "validatecaptcha\"")
        && !contains_ignore_case(html, "id=\"productTitle\"")
    {
        return true;
    }
    if html.len() < 50_000
        && contains_ignore_case(html, "hcaptcha.com")
        && contains_ignore_case(html, "h-captcha")
    {
        return true;
    }
    let has_cf_headers = headers.get("cf-ray").is_some() || headers.get("cf-mitigated").is_some();
    has_cf_headers
        && (contains_ignore_case(html, "just a moment")
            || contains_ignore_case(html, "checking your browser"))
}

/// Whether a response is a Cloudflare challenge page: its body carries the
/// challenge options blob (`_cf_chl_opt`) or loads the challenge's
/// orchestrate script, or Cloudflare marked it with `cf-mitigated:
/// challenge`. The script path must include its `h/b` or `h/g` segment:
/// the JS-detection beacon Cloudflare adds to ordinary pages sits under
/// `challenge-platform/scripts/` or `challenge-platform/h/g/scripts/`, and
/// `/orchestrate/` alone is a common word in API paths.
pub fn is_cloudflare_challenge(html: &str, headers: &HeaderMap) -> bool {
    contains_ignore_case(html, "_cf_chl_opt")
        || contains_ignore_case(html, "challenge-platform/h/b/orchestrate/")
        || contains_ignore_case(html, "challenge-platform/h/g/orchestrate/")
        || headers
            .get("cf-mitigated")
            .is_some_and(|value| value == "challenge")
}

/// Whether a page fetched over HTTP probably needs a browser to show its
/// content: it loads scripts, and it has almost no text (under 50 extracted
/// words and under 50 visible words in the whole body, so a thin page with a
/// full menu is left alone), or little text (under 200 words) next to an
/// empty app root (`<div id="root"></div>`) or a `<noscript>` asking for
/// JavaScript, or a main region that holds only loading placeholders.
/// Bundle names alone never count, so server-rendered pages that
/// also ship scripts are left alone.
pub fn needs_js_rendering(word_count: usize, html: &str) -> bool {
    if !contains_ignore_case(html, "<script") {
        return false;
    }
    (word_count < 50 && webclaw_core::quality::visible_word_count(html) < 50)
        || (word_count < 200 && (has_empty_app_root(html) || noscript_asks_for_js(html)))
        || webclaw_core::quality::main_is_placeholder(html)
}

pub(crate) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn has_empty_app_root(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    [
        "id=\"root\"",
        "id=\"app\"",
        "id=\"__next\"",
        "id=\"__nuxt\"",
        "id=\"___gatsby\"",
        "id='root'",
        "id='app'",
    ]
    .iter()
    .any(|marker| {
        lower.match_indices(marker).any(|(at, _)| {
            lower[at..]
                .split_once('>')
                .is_some_and(|(_, inner)| inner.trim_start().starts_with("</"))
        })
    })
}

fn noscript_asks_for_js(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.match_indices("<noscript").any(|(at, _)| {
        let block: String = lower[at..].chars().take(2_000).collect();
        let block = block.split("</noscript>").next().unwrap_or(&block);
        block.contains("javascript")
            && ["enable", "require", "turn on", "need", "must"]
                .iter()
                .any(|verb| block.contains(verb))
    })
}

// ---------------------------------------------------------------------------
// Smart-fetch: classic flow for MCP / CLI (returns either an extraction
// or raw cloud JSON)
// ---------------------------------------------------------------------------

/// Result of [`smart_fetch`]: either a local extraction or the raw
/// cloud API response when we escalated.
pub enum SmartFetchResult {
    Local(Box<webclaw_core::ExtractionResult>),
    /// A local extraction of a page that looks like it needs JavaScript to
    /// show its content, returned when no cloud client was given to render it
    /// or its credit cap is used up.
    Unrendered(Box<webclaw_core::ExtractionResult>),
    Cloud(Value),
}

/// Try local fetch + extract first. On bot protection or detected
/// JS-render, fall back to `cloud.scrape(...)` with the caller's
/// formats. A whole YouTube watch page gets its transcript appended, from
/// the cloud API when YouTube refuses the local request. Returns
/// `Err(String)` so existing call sites that expect stringified errors keep
/// compiling.
///
/// Prefer [`smart_fetch_html`] for new callers — it surfaces the typed
/// [`CloudError`] so you can render precise UX.
pub async fn smart_fetch(
    client: &dyn crate::fetcher::Fetcher,
    cloud: Option<&CloudClient>,
    url: &str,
    include_selectors: &[String],
    exclude_selectors: &[String],
    only_main_content: bool,
    formats: &[&str],
) -> Result<SmartFetchResult, String> {
    let fetch = if crate::reddit::is_reddit_url(url) {
        client.fetch_reddit_thread(url)
    } else {
        client.fetch(url)
    };
    let mut fetch_result = tokio::time::timeout(Duration::from_secs(30), fetch)
        .await
        .map_err(|_| format!("Fetch timed out after 30s for {url}"))?
        .map_err(|e| format!("Fetch failed: {e}"))?;

    let can_call_hosted = cloud.is_some_and(CloudClient::has_credit);
    let mut rendered_already = false;
    let widgets_block = !client.solves_challenges();
    let is_blocked = blocked(&fetch_result.html, &fetch_result.headers, widgets_block);
    if fetch_result.status >= 400 || is_blocked {
        match client.solve_challenge(&fetch_result).await {
            Some(Ok(solved))
                if solved.status < 400
                    && !is_cloudflare_challenge(&solved.html, &solved.headers) =>
            {
                fetch_result = solved;
                rendered_already = true;
            }
            Some(Ok(page)) if cloud.is_none() => {
                return Err(format!(
                    "solving the Cloudflare challenge on {url} did not reach the page: it ended on HTTP {}",
                    page.status
                ));
            }
            Some(Err(e)) if cloud.is_none() => {
                return Err(format!(
                    "could not get past the Cloudflare challenge on {url}: {e}"
                ));
            }
            None if cloud.is_none()
                && is_cloudflare_challenge(&fetch_result.html, &fetch_result.headers) =>
            {
                return Err(format!(
                    "{url} answered with a Cloudflare challenge: pass solve: true to get past it \
                     in the local browser, or set WEBCLAW_API_KEY for the cloud API"
                ));
            }
            None if !can_call_hosted && !is_blocked => {
                return Err(
                    crate::error::FetchError::UpstreamStatus(fetch_result.status).to_string(),
                );
            }
            _ => {
                info!(url, "bot protection detected, falling back to cloud API");
                return cloud_scrape_fallback(
                    cloud,
                    url,
                    include_selectors,
                    exclude_selectors,
                    only_main_content,
                    formats,
                )
                .await
                .map_err(String::from);
            }
        }
    }

    let options = webclaw_core::ExtractionOptions {
        include_selectors: include_selectors.to_vec(),
        exclude_selectors: exclude_selectors.to_vec(),
        only_main_content,
        include_raw_html: false,
        cancel: None,
    };
    if fetch_result.document_bytes.is_some() {
        let extraction =
            tokio::task::spawn_blocking(move || fetch_result.extract_with_options(&options))
                .await
                .map_err(|e| format!("Extraction failed: {e}"))?
                .map_err(|e| format!("Extraction failed: {e}"))?;
        return Ok(SmartFetchResult::Local(Box::new(extraction)));
    }
    let mut extraction =
        webclaw_core::extract_with_options(&fetch_result.html, Some(&fetch_result.url), &options)
            .map_err(|e| format!("Extraction failed: {e}"))?;
    let whole_page =
        include_selectors.is_empty() && exclude_selectors.is_empty() && !only_main_content;
    let page_words = if whole_page {
        extraction.metadata.word_count
    } else {
        webclaw_core::extract(&fetch_result.html, Some(&fetch_result.url))
            .map_or(0, |e| e.metadata.word_count)
    };
    let mut rendered_source = None;
    if !rendered_already
        && let Some(rendered) = client.render_if_needed(&fetch_result, page_words).await
    {
        match webclaw_core::extract_with_options(&rendered.html, Some(&rendered.url), &options) {
            Ok(better) if better.metadata.word_count > extraction.metadata.word_count => {
                extraction = better;
                fetch_result = rendered;
            }
            _ if formats.contains(&"rawHtml")
                && rendered.status < 400
                && !blocked(&rendered.html, &rendered.headers, widgets_block) =>
            {
                rendered_source = Some(rendered.html)
            }
            _ => {}
        }
    }

    let issue = webclaw_core::quality::content_issue(&extraction).filter(|issue| {
        *issue != webclaw_core::quality::ContentIssue::Empty
            || !webclaw_core::quality::allows_empty_content(&fetch_result.html, &options)
    });
    let words = if whole_page {
        extraction.metadata.word_count
    } else {
        page_words
    };
    let looks_unrendered = needs_js_rendering(words, &fetch_result.html);
    let empty_without_browser =
        !cfg!(feature = "browser") && issue == Some(webclaw_core::quality::ContentIssue::Empty);
    let page_source_only = !can_call_hosted
        && matches!(formats, ["rawHtml"])
        && matches!(
            issue,
            None | Some(webclaw_core::quality::ContentIssue::Empty)
        );
    let unrendered = (issue.is_none() || empty_without_browser || page_source_only)
        && looks_unrendered
        && !can_call_hosted;
    if !unrendered && !page_source_only && (issue.is_some() || (whole_page && looks_unrendered)) {
        info!(
            url,
            word_count = extraction.metadata.word_count,
            html_len = fetch_result.html.len(),
            "JS-rendered page detected, falling back to cloud API"
        );
        let hosted = cloud_scrape_fallback(
            cloud,
            url,
            include_selectors,
            exclude_selectors,
            only_main_content,
            formats,
        )
        .await;
        return match hosted {
            Err(CloudError::CreditCapReached { .. }) if issue.is_none() => {
                Ok(SmartFetchResult::Unrendered(Box::new(extraction)))
            }
            hosted => hosted.map_err(String::from),
        };
    }
    if whole_page
        && !matches!(formats, ["rawHtml"])
        && webclaw_core::youtube::is_youtube_url(&fetch_result.url)
        && crate::youtube::add_transcript(client, &fetch_result.url, &mut extraction).await
            == crate::youtube::TranscriptOutcome::Unavailable
        && let Some(c) = cloud
        && let Ok(resp) = c
            .scrape(url, formats, include_selectors, exclude_selectors, false)
            .await
    {
        info!(url, "no local YouTube transcript, used the cloud API");
        return Ok(SmartFetchResult::Cloud(resp));
    }
    if formats.contains(&"rawHtml") {
        extraction.content.raw_html =
            Some(rendered_source.unwrap_or_else(|| std::mem::take(&mut fetch_result.html)));
    }
    Ok(if unrendered {
        SmartFetchResult::Unrendered(Box::new(extraction))
    } else {
        SmartFetchResult::Local(Box::new(extraction))
    })
}

async fn cloud_scrape_fallback(
    cloud: Option<&CloudClient>,
    url: &str,
    include_selectors: &[String],
    exclude_selectors: &[String],
    only_main_content: bool,
    formats: &[&str],
) -> Result<SmartFetchResult, CloudError> {
    let c = cloud.ok_or(CloudError::NotConfigured)?;
    let resp = c
        .scrape(
            url,
            formats,
            include_selectors,
            exclude_selectors,
            only_main_content,
        )
        .await?;
    info!(url, "cloud API fallback successful");
    Ok(SmartFetchResult::Cloud(resp))
}

// ---------------------------------------------------------------------------
// Smart-fetch-HTML: for vertical extractors
// ---------------------------------------------------------------------------

/// Where the HTML ultimately came from — useful for callers that want
/// to track "did we fall back?" for logging or pricing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchSource {
    Local,
    Cloud,
}

/// Antibot-aware HTML fetch result. The `html` field is always populated.
pub struct FetchedHtml {
    pub html: String,
    pub final_url: String,
    pub source: FetchSource,
}

/// Try local fetch; on bot protection, escalate to the cloud's
/// `/v1/scrape` with `formats=["html"]` and return the raw HTML.
///
/// Designed for the vertical-extractor pattern where the caller has
/// its own parser and just needs bytes.
pub async fn smart_fetch_html(
    client: &dyn crate::fetcher::Fetcher,
    cloud: Option<&CloudClient>,
    url: &str,
) -> Result<FetchedHtml, CloudError> {
    let resp = client
        .fetch(url)
        .await
        .map_err(|e| CloudError::Network(e.to_string()))?;

    if !is_bot_protected(&resp.html, &resp.headers) {
        return Ok(FetchedHtml {
            html: resp.html,
            final_url: resp.url,
            source: FetchSource::Local,
        });
    }

    let Some(c) = cloud else {
        warn!(url, "bot protection detected + no cloud client configured");
        return Err(CloudError::NotConfigured);
    };
    debug!(url, "bot protection detected, escalating to cloud");
    let html = c.fetch_html(url).await?;
    Ok(FetchedHtml {
        html,
        final_url: url.to_string(),
        source: FetchSource::Cloud,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_headers() -> HeaderMap {
        HeaderMap::new()
    }

    // --- detectors ----------------------------------------------------------

    #[test]
    fn is_bot_protected_detects_cloudflare_challenge() {
        let html = "<html><body>_cf_chl_opt loaded</body></html>";
        assert!(is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_ignores_hashed_cloudflare_jsd_beacon() {
        // Cloudflare also serves the benign beacon under the `h/{b,g}` prefix
        // with a hash segment. This form is why matching `challenge-platform`
        // — or even `challenge-platform/h/` — is not a valid discriminator.
        let html = r#"<html><head><script
            src="/cdn-cgi/challenge-platform/h/g/scripts/jsd/e4025c85ea63/main.js">
            </script></head><body>a perfectly ordinary page</body></html>"#;
        assert!(!is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_ignores_orchestrate_outside_cloudflare_path() {
        // "orchestrate" is an ordinary word in API/doc paths — verified live
        // on github.com, pypi.org and IBM's watsonx docs. Matching it
        // unanchored flagged all of them as challenges.
        let html = r#"<html><body><nav><a href="/guides/orchestrate/">Orchestrate</a>
            <a href="/docs/orchestrate/schedules">Schedules</a></nav>
            <h1>Orchestrate your pipelines</h1></body></html>"#;
        assert!(!is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_ignores_orchestrate_link_on_cloudflare_fronted_docs() {
        // The hard case: a Cloudflare-fronted docs site carries the benign
        // beacon AND links to `/docs/orchestrate/…`. Testing the two
        // substrings separately would flag it; one contiguous literal does not.
        let html = r#"<html><head><script
            src="/cdn-cgi/challenge-platform/h/g/scripts/jsd/e4025c85ea63/main.js">
            </script></head><body><a href="/docs/orchestrate/schedules">Schedules</a>
            <h1>Orchestrate your pipelines</h1></body></html>"#;
        assert!(!is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_detects_cf_mitigated_header() {
        // Terminal block pages (1020) carry neither `_cf_chl_opt` nor the
        // orchestrate script, but Cloudflare only sets `cf-mitigated` when it
        // actually mitigated — so the header alone is conclusive.
        let mut headers = HeaderMap::new();
        headers.insert("cf-mitigated", "challenge".parse().expect("valid header"));
        let html = "<html><body>Sorry, you have been blocked</body></html>";
        assert!(is_bot_protected(html, &headers));
    }

    #[test]
    fn is_bot_protected_detects_all_orchestrate_challenge_variants() {
        // `chl_page` is not the only orchestration endpoint — `jsch/v1` (JS
        // challenge) and `managed/v1` (managed challenge) are equally real.
        // Each must be caught by the path arm ALONE, without relying on
        // `_cf_chl_opt` also being present.
        for path in [
            "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=9a1",
            "/cdn-cgi/challenge-platform/h/g/orchestrate/jsch/v1?ray=9a1",
            "/cdn-cgi/challenge-platform/h/b/orchestrate/managed/v1?ray=9a1",
        ] {
            let html = format!(r#"<html><body><script src="{path}"></script></body></html>"#);
            assert!(
                is_bot_protected(&html, &empty_headers()),
                "challenge variant must be detected: {path}"
            );
        }
    }

    #[test]
    fn is_bot_protected_detects_full_interstitial() {
        // Pins the false-negative property the narrowing is riskiest for: a
        // complete managed-challenge page must still be caught.
        let html = r#"<html><head><script>window._cf_chl_opt={cvId:'3'};</script>
            <script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=9a1">
            </script></head><body>Just a moment...</body></html>"#;
        assert!(is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_ignores_cloudflare_jsd_beacon() {
        // Regression (chronopost.fr): Cloudflare injects its JS-detection
        // beacon into ordinary 200 pages. This is the real markup that page
        // serves — it is NOT an interstitial, and flagging it escalated a
        // healthy fetch to the cloud API, which then reported an unsolvable
        // challenge that did not exist.
        let html = r#"<html><head><script>window.__CF$cv$params={
            r:'a22db83e59720e29',t:'MTc4NTM0NDg0NA=='};
            var a=document.createElement('script');
            a.src='/cdn-cgi/challenge-platform/scripts/jsd/main.js';
            document.getElementsByTagName('head')[0].appendChild(a);
            </script></head><body>Track your parcel</body></html>"#;
        assert!(!is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_detects_turnstile_on_short_page() {
        let html = "<div class=\"cf-turnstile\"></div>";
        assert!(is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_ignores_turnstile_on_real_content() {
        let html = format!(
            "<html><body>{}<div class=\"cf-turnstile\"></div></body></html>",
            "lots of real content ".repeat(8_000)
        );
        assert!(!is_bot_protected(&html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_detects_aws_waf_verifying_connection() {
        // The exact shape Trustpilot serves under AWS WAF.
        let html = r#"<div class="container"><div id="loading-state">
            <div class="interstitial-spinner" id="spinner"></div>
            <h1>Verifying your connection...</h1></div></div>"#;
        assert!(is_bot_protected(html, &empty_headers()));
    }

    #[test]
    fn is_bot_protected_detects_amazon_continue_shopping_interstitial() {
        let soft_block = r#"<html lang="en-us"><head><title dir="ltr">Amazon.com</title></head><body>
            <div class="a-box a-alert a-alert-info"><h4>Click the button below to continue shopping</h4></div>
            <form method="get" action="/errors/validateCaptcha" name="">
            <input type="hidden" name="amzn" value="x" /><input type="hidden" name="amzn-r" value="&#047;dp&#047;B0D54JZTHY" />
            <button type="submit" class="a-button-text" alt="Continue shopping">Continue shopping</button>
            </form></body></html>"#;
        assert!(is_bot_protected(soft_block, &empty_headers()));
        assert!(is_bot_protected(
            &soft_block.replace("/errors/", "/errors_page/"),
            &empty_headers()
        ));

        let article = r#"<article><h1>How Amazon blocks scrapers</h1>
            <pre><code>&lt;form action=&quot;/errors/validateCaptcha&quot;&gt;</code></pre></article>"#;
        assert!(!is_bot_protected(article, &empty_headers()));

        let product = format!(
            r#"<span id="productTitle">Lamp</span><form action="/errors/validateCaptcha"></form>{}"#,
            "<p>spec</p>".repeat(20)
        );
        assert!(!is_bot_protected(&product, &empty_headers()));
    }

    #[test]
    fn synthesize_html_embeds_jsonld_and_og_tags() {
        let resp = json!({
            "url": "https://example.com/p/1",
            "metadata": {
                "title": "My Product",
                "description": "A nice thing.",
                "image": "https://cdn.example.com/1.jpg",
                "site_name": "Example Shop"
            },
            "structured_data": [
                {"@context":"https://schema.org","@type":"Product",
                 "name":"Widget","offers":{"@type":"Offer","price":"9.99","priceCurrency":"USD"}}
            ],
            "markdown": "# Widget\n\nA nice widget."
        });
        let html = synthesize_html(&resp);
        // OG tags from metadata.
        assert!(html.contains(r#"<meta property="og:title" content="My Product">"#));
        assert!(
            html.contains(r#"<meta property="og:image" content="https://cdn.example.com/1.jpg">"#)
        );
        // JSON-LD block preserved losslessly.
        assert!(html.contains(r#"<script type="application/ld+json">"#));
        assert!(html.contains(r#""@type":"Product""#));
        assert!(html.contains(r#""price":"9.99""#));
        // Body carries markdown.
        assert!(html.contains("A nice widget."));
    }

    #[test]
    fn synthesize_html_handles_missing_fields_gracefully() {
        let resp = json!({"url": "https://example.com", "metadata": {}});
        let html = synthesize_html(&resp);
        // No panic, no stray unclosed tags.
        assert!(html.starts_with("<html><head>"));
        assert!(html.ends_with("</body></html>"));
    }

    #[test]
    fn synthesize_html_escapes_attribute_quotes() {
        let resp = json!({
            "metadata": {"title": r#"She said "hi""#}
        });
        let html = synthesize_html(&resp);
        assert!(html.contains(r#"og:title" content="She said &quot;hi&quot;""#));
    }

    #[test]
    fn is_bot_protected_ignores_phrase_on_real_content() {
        // A real article that happens to mention the phrase in prose
        // should not trigger the short-page detector.
        let html = format!(
            "<html><body>{}<p>Verifying your connection is tricky.</p></body></html>",
            "article text ".repeat(2_000)
        );
        assert!(!is_bot_protected(&html, &empty_headers()));
    }

    #[test]
    fn needs_js_rendering_flags_spa_skeleton() {
        let html = format!(
            "<html><body><div id=\"__next\"></div>{}</body></html>",
            "<script>x</script>".repeat(500)
        );
        assert!(needs_js_rendering(10, &html));
    }

    #[test]
    fn needs_js_rendering_flags_small_app_shells() {
        let todo = r#"<html><head><title>TodoMVC</title></head><body><section class="todoapp"></section><script src="app.js"></script></body></html>"#;
        assert!(needs_js_rendering(0, todo));
        let noscript = format!(
            "<html><body><noscript>You need to enable JavaScript to run this app.</noscript><p>{}</p><script src=\"/main.js\"></script></body></html>",
            "Menu item ".repeat(60)
        );
        assert!(needs_js_rendering(120, &noscript));
        let accented = format!(
            "<html><body><noscript>{} Please enable JavaScript.</noscript><p>{}</p><script></script></body></html>",
            "è".repeat(1_500),
            "parola ".repeat(80)
        );
        assert!(needs_js_rendering(80, &accented));
    }

    #[test]
    fn cloud_responses_are_focused_too() {
        let page = "# Rust\n\n## Tooling\n\nCargo builds it.\n\n## History\n\nGraydon began it.";
        let mut resp = json!({"markdown": page, "content": {"markdown": page}, "extraction": {"content": {"markdown": page}}, "url": "https://x"});
        focus_cloud_response(&mut resp, "tooling");
        for text in [
            &resp["markdown"],
            &resp["content"]["markdown"],
            &resp["extraction"]["content"]["markdown"],
        ] {
            let text = text.as_str().unwrap();
            assert!(
                text.contains("Cargo") && !text.contains("Graydon"),
                "{text}"
            );
        }
        assert_eq!(resp["url"], "https://x");
    }

    #[test]
    fn cloud_responses_are_cited_too() {
        let page = "See [docs](https://d.com).";
        let mut resp = json!({"markdown": page, "content": {"markdown": page}, "extraction": {"content": {"markdown": page}}, "url": "https://x"});
        cite_cloud_response(&mut resp, Some("https://x"));
        for text in [
            &resp["markdown"],
            &resp["content"]["markdown"],
            &resp["extraction"]["content"]["markdown"],
        ] {
            assert_eq!(
                text.as_str().unwrap(),
                "See docs[^1].\n\n## Links\n\n[^1]: https://d.com"
            );
        }
        assert_eq!(resp["url"], "https://x");
    }

    struct StaticPage(&'static str);

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for StaticPage {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            Ok(crate::client::FetchResult {
                html: self.0.to_string(),
                document_bytes: None,
                status: 200,
                url: url.to_string(),
                headers: http::HeaderMap::new(),
                elapsed: std::time::Duration::ZERO,
            })
        }
    }

    async fn api_stub(status: &'static str) -> (String, Arc<AtomicU64>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let served = Arc::new(AtomicU64::new(0));
        let count = served.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0; 8192];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(
                            format!("HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}")
                                .as_bytes(),
                        )
                        .await;
                });
            }
        });
        (base, served)
    }

    #[tokio::test]
    async fn credit_cap_holds_when_calls_run_at_the_same_time() {
        let (base, served) = api_stub("200 OK").await;
        let cloud = CloudClient::with_key_and_base("k", base).with_credit_cap(3);
        let calls = (0..10).map(|_| {
            let cloud = cloud.clone();
            async move {
                cloud
                    .scrape("https://a.test", &["markdown"], &[], &[], false)
                    .await
            }
        });
        let results = futures_util::future::join_all(calls).await;
        let (sent, refused): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
        assert_eq!((sent.len(), refused.len()), (3, 7));
        assert!(
            refused
                .iter()
                .all(|r| matches!(r, Err(CloudError::CreditCapReached { used: 3, limit: 3 })))
        );
        assert_eq!(served.load(Ordering::SeqCst), 3);
        assert_eq!(cloud.credit_cap(), Some((3, 3)));
    }

    #[tokio::test]
    async fn refused_calls_give_their_credits_back() {
        for status in ["402 Payment Required", "502 Bad Gateway"] {
            let (base, _) = api_stub(status).await;
            let cloud = CloudClient::with_key_and_base("k", base).with_credit_cap(1);
            assert!(cloud.post("scrape", json!({})).await.is_err());
            assert_eq!(cloud.credit_cap(), Some((0, 1)), "{status}");
        }
        let offline =
            CloudClient::with_key_and_base("k", "http://127.0.0.1:9/v1").with_credit_cap(1);
        assert!(offline.post("scrape", json!({})).await.is_err());
        assert_eq!(offline.credit_cap(), Some((0, 1)));
    }

    #[tokio::test]
    async fn a_failed_extract_keeps_its_credit_reserved() {
        let (base, _) = api_stub("502 Bad Gateway").await;
        let cloud = CloudClient::with_key_and_base("k", base).with_credit_cap(1);
        assert!(cloud.post("extract", json!({})).await.is_err());
        assert_eq!(cloud.credit_cap(), Some((1, 1)));
    }

    #[tokio::test]
    async fn research_and_reads_work_past_the_cap() {
        let (base, _) = api_stub("200 OK").await;
        let cloud = CloudClient::with_key_and_base("k", base).with_credit_cap(0);
        assert!(!cloud.has_credit());
        assert!(cloud.post("research", json!({"query": "q"})).await.is_ok());
        assert!(cloud.get("usage").await.is_ok());
        assert!(cloud.post("/scrape", json!({})).await.is_err());
    }

    #[test]
    fn credit_cost_follows_the_published_prices() {
        assert_eq!(credit_cost("scrape", &json!({"url": "https://a.test"})), 1);
        assert_eq!(credit_cost("scrape", &json!({"urls": ["a", "b", "c"]})), 3);
        assert_eq!(credit_cost("extract", &json!({})), 1);
        assert_eq!(credit_cost("search", &json!({"scrape": false})), 1);
        assert_eq!(credit_cost("search", &json!({"num_results": 3})), 4);
        assert_eq!(credit_cost("search", &json!({})), 6);
    }

    #[test]
    fn an_unreadable_cap_spends_nothing() {
        assert!(credit_cap_from(None).is_none());
        assert!(credit_cap_from(Some("  ")).is_none());
        assert_eq!(credit_cap_from(Some(" 50 ")).map(|c| c.limit), Some(50));
        for bad in ["fifty", "-1", "1.5"] {
            assert_eq!(
                credit_cap_from(Some(bad)).map(|c| c.limit),
                Some(0),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn a_used_up_cap_keeps_thin_pages_and_names_itself_on_blocked_ones() {
        let (base, served) = api_stub("200 OK").await;
        let cloud = CloudClient::with_key_and_base("k", base).with_credit_cap(0);
        let fetch = |html| {
            let cloud = cloud.clone();
            async move {
                smart_fetch(
                    &StaticPage(html),
                    Some(&cloud),
                    "https://example.com/",
                    &[],
                    &[],
                    false,
                    &["markdown"],
                )
                .await
            }
        };
        let thin = fetch("<html><body><h1>Quotes to Scrape</h1><div></div><script src=\"/a.js\"></script></body></html>").await;
        assert!(
            matches!(thin, Ok(SmartFetchResult::Unrendered(e)) if e.content.markdown.contains("Quotes to Scrape"))
        );
        let Err(blocked) = fetch("<div class=\"cf-turnstile\"></div>").await else {
            panic!("a blocked page cannot come back without the cloud API");
        };
        assert!(blocked.contains(CREDIT_CAP_ENV), "{blocked}");
        assert_eq!(served.load(Ordering::SeqCst), 0);
    }

    fn tiny_pdf(text: &str) -> Vec<u8> {
        let stream = format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
            format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
        }
        let xref = pdf.len();
        pdf.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
        for off in offsets {
            pdf.extend(format!("{off:010} 00000 n \n").bytes());
        }
        pdf.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .bytes(),
        );
        pdf
    }

    struct PdfDocument;

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for PdfDocument {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            Ok(crate::client::FetchResult {
                html: String::new(),
                document_bytes: Some(tiny_pdf("Quarterly report text").into()),
                status: 200,
                url: url.to_string(),
                headers: http::HeaderMap::new(),
                elapsed: std::time::Duration::ZERO,
            })
        }
    }

    #[tokio::test]
    async fn smart_fetch_extracts_pdf_documents() {
        let result = smart_fetch(
            &PdfDocument,
            None,
            "https://example.com/r.pdf",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await
        .unwrap();
        assert!(
            matches!(result, SmartFetchResult::Local(e) if e.content.markdown.contains("Quarterly report text"))
        );
    }

    struct RedditSite;

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for RedditSite {
        async fn fetch(
            &self,
            _: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            panic!("a plain fetch of Reddit gets its human check")
        }

        async fn fetch_reddit_thread(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            StaticPage(r#"<html><body><shreddit-post id="t3_a" permalink="/r/rust/comments/a/x/" post-title="Mutex poisoning" author="op" subreddit-name="rust"></shreddit-post></body></html>"#)
                .fetch(url)
                .await
        }
    }

    #[tokio::test]
    async fn smart_fetch_reads_reddit_through_its_own_flow() {
        let url = "https://www.reddit.com/r/rust/";
        let result = smart_fetch(&RedditSite, None, url, &[], &[], false, &["markdown"])
            .await
            .unwrap();
        assert!(
            matches!(result, SmartFetchResult::Local(e) if e.content.markdown.contains("Mutex poisoning"))
        );
    }

    struct ScriptBuiltPage;

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for ScriptBuiltPage {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            StaticPage("<html><body><h1>Search</h1><div id=\"results\"></div><script src=\"/app.js\"></script></body></html>").fetch(url).await
        }

        async fn render_if_needed(
            &self,
            fetched: &crate::client::FetchResult,
            _http_words: usize,
        ) -> Option<crate::client::FetchResult> {
            StaticPage("<html><body><h1>Search</h1><div id=\"results\"><p>First result about rendering pages that build their content with scripts.</p></div></body></html>").fetch(&fetched.url).await.ok()
        }
    }

    #[tokio::test]
    async fn smart_fetch_renders_when_selectors_filter_the_page() {
        let result = smart_fetch(
            &ScriptBuiltPage,
            None,
            "https://example.com/search",
            &["#results".to_string()],
            &[],
            false,
            &["markdown"],
        )
        .await
        .expect("local extraction should be returned");
        assert!(
            matches!(result, SmartFetchResult::Local(e) if e.content.markdown.contains("First result"))
        );
    }

    #[tokio::test]
    async fn smart_fetch_returns_the_whole_page_html_when_raw_html_is_asked_for() {
        let html = "<html><head><meta property=\"product:price:amount\" content=\"19.90\"></head><body><article><h1>Lamp</h1><p>A desk lamp with a long arm and a warm light that suits reading at night.</p></article><script type=\"application/json\">{\"data\":[]}</script></body></html>";
        let result = smart_fetch(
            &StaticPage(html),
            None,
            "https://example.com/lamp",
            &[],
            &[],
            false,
            &["rawHtml"],
        )
        .await
        .expect("local extraction should be returned");
        let (SmartFetchResult::Local(e) | SmartFetchResult::Unrendered(e)) = result else {
            panic!("expected a local extraction");
        };
        assert_eq!(e.content.raw_html.as_deref(), Some(html));
        let plain = smart_fetch(
            &StaticPage(html),
            None,
            "https://example.com/lamp",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await
        .unwrap();
        assert!(
            matches!(plain, SmartFetchResult::Local(e) | SmartFetchResult::Unrendered(e) if e.content.raw_html.is_none())
        );
    }

    struct ScriptFilledMeta;

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for ScriptFilledMeta {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            StaticPage("<html><head></head><body><h1>Lamp</h1><div id=\"app\"></div><script src=\"/app.js\"></script></body></html>").fetch(url).await
        }

        async fn render_if_needed(
            &self,
            fetched: &crate::client::FetchResult,
            _http_words: usize,
        ) -> Option<crate::client::FetchResult> {
            StaticPage("<html><head><meta property=\"product:price:amount\" content=\"19.90\"></head><body><h1>Lamp</h1><div id=\"app\"></div></body></html>").fetch(&fetched.url).await.ok()
        }
    }

    #[tokio::test]
    async fn raw_html_keeps_the_rendered_source_when_rendering_adds_no_text() {
        let result = smart_fetch(
            &ScriptFilledMeta,
            None,
            "https://example.com/lamp",
            &[],
            &[],
            false,
            &["rawHtml"],
        )
        .await
        .expect("the page source is returned");
        let (SmartFetchResult::Local(e) | SmartFetchResult::Unrendered(e)) = result else {
            panic!("expected the local page");
        };
        assert!(e.content.raw_html.unwrap().contains("19.90"));
    }

    struct RenderHitsChallenge;

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for RenderHitsChallenge {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            ScriptFilledMeta.fetch(url).await
        }

        async fn render_if_needed(
            &self,
            fetched: &crate::client::FetchResult,
            _http_words: usize,
        ) -> Option<crate::client::FetchResult> {
            let mut page = StuckChallenge.fetch(&fetched.url).await.ok()?;
            page.status = 200;
            Some(page)
        }
    }

    #[tokio::test]
    async fn raw_html_never_returns_a_render_that_ended_on_a_challenge() {
        let result = smart_fetch(
            &RenderHitsChallenge,
            None,
            "https://example.com/lamp",
            &[],
            &[],
            false,
            &["rawHtml"],
        )
        .await
        .expect("the fetched page source is returned");
        let (SmartFetchResult::Local(e) | SmartFetchResult::Unrendered(e)) = result else {
            panic!("expected the local page");
        };
        let html = e.content.raw_html.unwrap();
        assert!(html.contains("<h1>Lamp</h1>"));
        assert!(!html.contains("_cf_chl_opt"));
    }

    #[tokio::test]
    async fn raw_html_of_a_page_without_readable_text_comes_back_without_a_cloud_key() {
        let html = "<html><head><meta property=\"product:price:amount\" content=\"19.90\"><script type=\"application/ld+json\">{\"@type\":\"Product\"}</script></head><body><div id=\"app\"></div></body></html>";
        let result = smart_fetch(
            &StaticPage(html),
            None,
            "https://example.com/lamp",
            &[],
            &[],
            false,
            &["rawHtml"],
        )
        .await
        .expect("the page source is returned instead of an error");
        let (SmartFetchResult::Local(e) | SmartFetchResult::Unrendered(e)) = result else {
            panic!("expected the local page");
        };
        assert_eq!(e.content.raw_html.as_deref(), Some(html));
    }

    #[tokio::test]
    async fn smart_fetch_keeps_local_content_without_a_cloud_key() {
        let page = StaticPage(
            "<html><body><noscript>Please enable JavaScript.</noscript><main><h1>Plans</h1><p>Starter costs ten dollars a month and includes five projects with unlimited members and email support for every workspace on the plan.</p></main><script src=\"/app.js\"></script></body></html>",
        );
        let result = smart_fetch(
            &page,
            None,
            "https://example.com/",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await
        .expect("local extraction should be returned");
        assert!(
            matches!(result, SmartFetchResult::Unrendered(e) if e.content.markdown.contains("Starter costs"))
        );
    }

    #[tokio::test]
    async fn only_a_page_that_needs_javascript_comes_back_unrendered() {
        let run = |html| async move {
            smart_fetch(
                &StaticPage(html),
                None,
                "https://example.com/js/",
                &[],
                &[],
                false,
                &["markdown"],
            )
            .await
        };
        assert!(matches!(
            run("<html><body><h1>Quotes to Scrape</h1><div class=\"quotes\"></div><script src=\"/static/jquery.js\"></script><script>var data = [];</script></body></html>").await,
            Ok(SmartFetchResult::Unrendered(e)) if e.content.markdown.contains("Quotes to Scrape")
        ));
        let article = format!(
            "<html><body><article><h1>Quotes</h1><p>{}</p></article><script src=\"/app.js\"></script></body></html>",
            "Every quote on this page is written out in the HTML the server sends. ".repeat(20)
        );
        assert!(matches!(
            run(Box::leak(article.into_boxed_str())).await,
            Ok(SmartFetchResult::Local(_))
        ));
    }

    #[tokio::test]
    async fn selectors_do_not_hide_that_a_page_needs_javascript() {
        let quotes = "<html><body><h1>Quotes to Scrape</h1><div class=\"quotes\"></div><script src=\"/static/jquery.js\"></script></body></html>";
        let main_only = smart_fetch(
            &StaticPage(quotes),
            None,
            "https://example.com/js/",
            &[],
            &[],
            true,
            &["markdown"],
        )
        .await;
        assert!(matches!(main_only, Ok(SmartFetchResult::Unrendered(_))));
        let excluded = smart_fetch(
            &StaticPage(quotes),
            None,
            "https://example.com/js/",
            &[],
            &["footer".to_string()],
            false,
            &["markdown"],
        )
        .await;
        assert!(matches!(excluded, Ok(SmartFetchResult::Unrendered(_))));
    }

    #[tokio::test]
    async fn an_empty_app_shell_without_a_browser_comes_back_unrendered() {
        let shell = smart_fetch(
            &StaticPage(
                "<html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>",
            ),
            None,
            "https://example.com/app",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await;
        if cfg!(feature = "browser") {
            assert!(shell.is_err());
        } else {
            assert!(matches!(shell, Ok(SmartFetchResult::Unrendered(_))));
        }
    }

    struct BlockedPage(&'static str);

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for BlockedPage {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            let mut page = StaticPage(self.0).fetch(url).await?;
            page.status = 403;
            Ok(page)
        }

        async fn solve_challenge(
            &self,
            fetched: &crate::client::FetchResult,
        ) -> Option<Result<crate::client::FetchResult, crate::error::FetchError>> {
            if !is_cloudflare_challenge(&fetched.html, &fetched.headers) {
                return None;
            }
            Some(StaticPage("<html><body><main><h1>Prices</h1><p>The solved page lists every plan with its monthly price, the projects it includes and the support that comes with it.</p></main></body></html>").fetch(&fetched.url).await)
        }
    }

    #[tokio::test]
    async fn smart_fetch_reads_the_page_behind_a_solved_challenge() {
        let challenge = BlockedPage(
            "<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt = {cType: 'managed'};</script></body></html>",
        );
        let result = smart_fetch(
            &challenge,
            None,
            "https://example.com/",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await
        .expect("the solved page is extracted");
        assert!(
            matches!(result, SmartFetchResult::Local(e) if e.content.markdown.contains("monthly price"))
        );
        let other = BlockedPage(
            "<html><body><script src=\"https://geo.captcha-delivery.com/captcha/\"></script></body></html>",
        );
        let blocked = smart_fetch(
            &other,
            None,
            "https://example.com/",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await;
        assert!(blocked.is_err());
    }

    const SIGNUP: &str = r#"<html><body><main><h1>Sign up</h1><p>Create an account to follow every plan, compare monthly prices and get support for all your projects.</p></main><div class="cf-turnstile"></div><script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script></body></html>"#;

    const SIGNUP_BEHIND_DATADOME: &str = r#"<html><body><main><h1>Sign up</h1><p>Create an account to follow every plan, compare monthly prices and get support for all your projects.</p></main><div class="cf-turnstile"></div><script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script><script src="https://geo.captcha-delivery.com/captcha/"></script></body></html>"#;

    struct WidgetPage {
        solves: bool,
        html: &'static str,
    }

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for WidgetPage {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            StaticPage(self.html).fetch(url).await
        }

        fn solves_challenges(&self) -> bool {
            self.solves
        }
    }

    #[tokio::test]
    async fn a_turnstile_widget_is_content_when_the_fetcher_solves() {
        let run = |solves, html| async move {
            smart_fetch(
                &WidgetPage { solves, html },
                None,
                "https://example.com/signup",
                &[],
                &[],
                false,
                &["markdown"],
            )
            .await
        };
        assert!(
            matches!(run(true, SIGNUP).await, Ok(SmartFetchResult::Local(e) | SmartFetchResult::Unrendered(e)) if e.content.markdown.contains("Create an account"))
        );
        assert!(run(false, SIGNUP).await.is_err());
        assert!(run(true, SIGNUP_BEHIND_DATADOME).await.is_err());
    }

    struct StuckChallenge;

    #[async_trait::async_trait]
    impl crate::fetcher::Fetcher for StuckChallenge {
        async fn fetch(
            &self,
            url: &str,
        ) -> Result<crate::client::FetchResult, crate::error::FetchError> {
            let mut page = StaticPage(
                "<html><body><script>window._cf_chl_opt = {cType: 'managed'};</script></body></html>",
            )
            .fetch(url)
            .await?;
            page.status = 403;
            Ok(page)
        }

        async fn solve_challenge(
            &self,
            fetched: &crate::client::FetchResult,
        ) -> Option<Result<crate::client::FetchResult, crate::error::FetchError>> {
            Some(Ok(fetched.clone()))
        }
    }

    #[tokio::test]
    async fn a_solve_that_ends_on_an_error_page_says_so() {
        let error = smart_fetch(
            &StuckChallenge,
            None,
            "https://example.com/",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await
        .err()
        .expect("the page is never reached");
        assert!(
            error.contains("did not reach the page") && error.contains("403"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_error_page_without_a_cloud_key_reports_its_status() {
        let missing = BlockedPage("<html><body><h1>Not found</h1></body></html>");
        let capped =
            CloudClient::with_key_and_base("test", "http://127.0.0.1:1").with_credit_cap(0);
        for cloud in [None, Some(&capped)] {
            let error = smart_fetch(
                &missing,
                cloud,
                "https://example.com/nope",
                &[],
                &[],
                false,
                &["markdown"],
            )
            .await
            .err()
            .expect("an error page is not content");
            assert!(
                error.contains("HTTP 403") && !error.contains("antibot"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn a_challenge_without_solving_says_how_to_solve_it() {
        let challenge = StaticPage(
            "<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt = {cType: 'managed'};</script></body></html>",
        );
        let error = smart_fetch(
            &challenge,
            None,
            "https://example.com/",
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await
        .err()
        .expect("a challenge cannot be read");
        assert!(error.contains("solve: true"), "{error}");
    }

    #[test]
    fn cloudflare_challenges_are_told_from_other_blocks() {
        let mut headers = HeaderMap::new();
        assert!(is_cloudflare_challenge(
            "<script>window._cf_chl_opt = {}</script>",
            &headers
        ));
        assert!(!is_cloudflare_challenge(
            r#"<script src="/cdn-cgi/challenge-platform/h/g/scripts/jsd/e4025c85ea63/main.js"></script>"#,
            &headers
        ));
        headers.insert("cf-mitigated", "block".parse().unwrap());
        assert!(!is_cloudflare_challenge("<html></html>", &headers));
        headers.insert("cf-mitigated", "challenge".parse().unwrap());
        assert!(is_cloudflare_challenge("<html></html>", &headers));
    }

    #[test]
    fn needs_js_rendering_ignores_a_thin_page_with_a_full_menu() {
        let thin = format!(
            "<html><body><nav>{}</nav><p>One book in stock.</p><script src=\"/jquery.js\"></script></body></html>",
            "<a href=\"/c\">Category</a> ".repeat(60)
        );
        assert!(!needs_js_rendering(4, &thin));
    }

    #[test]
    fn needs_js_rendering_ignores_a_populated_app_root() {
        let ssr = format!(
            "<html><body><div id=\"app\"><main><h1>Docs</h1><p>{}</p></main></div><script src=\"/app.js\"></script></body></html>",
            "short server rendered text ".repeat(30)
        );
        assert!(!needs_js_rendering(120, &ssr));
        let empty = format!(
            "<html><body><nav>{}</nav><div id=\"app\">\n  </div><script src=\"/app.js\"></script></body></html>",
            "menu ".repeat(120)
        );
        assert!(needs_js_rendering(120, &empty));
    }

    #[test]
    fn needs_js_rendering_leaves_server_rendered_pages_alone() {
        let ssr = format!(
            "<html><body><div id=\"__next\"><article>{}</article></div><script id=\"__NEXT_DATA__\">{{}}</script></body></html>",
            "Server rendered text ".repeat(150)
        );
        assert!(!needs_js_rendering(450, &ssr));
        assert!(!needs_js_rendering(
            5,
            "<html><body><p>Tiny static page.</p></body></html>"
        ));
    }

    #[test]
    fn needs_js_rendering_flags_a_main_region_of_skeletons() {
        let html = format!(
            "<body><nav>{}</nav><main><h1>Results</h1>{}</main><script src='/a.js'></script></body>",
            "<a href='/d'>Department</a> ".repeat(300),
            "<span class='MuiSkeleton-root'></span>".repeat(12)
        );
        assert!(needs_js_rendering(302, &html));
    }

    // --- CloudError mapping -------------------------------------------------

    #[test]
    fn cloud_error_maps_401() {
        let e = CloudError::from_status_and_body(401, "invalid key".into());
        assert!(matches!(e, CloudError::Unauthorized));
        assert!(e.to_string().contains(KEYS_URL));
    }

    #[test]
    fn cloud_error_maps_402() {
        let e = CloudError::from_status_and_body(402, "{}".into());
        assert!(matches!(e, CloudError::InsufficientPlan));
        assert!(e.to_string().contains(PRICING_URL));
    }

    #[test]
    fn cloud_error_maps_429() {
        let e = CloudError::from_status_and_body(429, "slow down".into());
        assert!(matches!(e, CloudError::RateLimited));
        assert!(e.to_string().contains(PRICING_URL));
    }

    #[test]
    fn cloud_error_maps_generic_5xx() {
        let e = CloudError::from_status_and_body(503, "x".repeat(2000));
        match e {
            CloudError::ServerError { status, body } => {
                assert_eq!(status, 503);
                assert!(body.len() <= 500);
            }
            _ => panic!("expected ServerError"),
        }
    }

    #[test]
    fn not_configured_error_points_at_signup() {
        let msg = CloudError::NotConfigured.to_string();
        assert!(msg.contains(SIGNUP_URL));
        assert!(msg.contains("WEBCLAW_API_KEY"));
    }

    // --- CloudClient construction ------------------------------------------

    // `WEBCLAW_API_KEY` is process-global; cargo runs tests in parallel
    // threads. Without serialization, a test that sets the var can race a
    // test asserting it is absent. This lock makes the env-mutating
    // CloudClient tests mutually exclusive (poison-tolerant: a panicking
    // test must not wedge the others).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn cloud_client_explicit_key_wins_over_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: env mutation is serialized by ENV_LOCK; set_var/remove_var
        // are unsafe on the 2024 toolchain. Explicit key must beat the env.
        unsafe {
            std::env::set_var("WEBCLAW_API_KEY", "from-env");
            std::env::set_var("WEBCLAW_API_URL", "http://127.0.0.1:8099/v1/");
        }
        let client = CloudClient::new(Some("from-flag")).expect("client built");
        assert_eq!(client.api_key, "from-flag");
        assert_eq!(client.base_url(), "http://127.0.0.1:8099/v1");
        unsafe {
            std::env::remove_var("WEBCLAW_API_KEY");
            std::env::remove_var("WEBCLAW_API_URL");
        }
    }

    #[test]
    fn cloud_client_none_when_empty() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: env mutation serialized by ENV_LOCK. Clearing the var
        // (incl. any ambient runner value) is what makes this deterministic.
        unsafe {
            std::env::remove_var("WEBCLAW_API_KEY");
        }
        assert!(CloudClient::new(None).is_none());
        assert!(CloudClient::new(Some("")).is_none());
        assert!(CloudClient::new(Some("   ")).is_none());
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        // Ensure we don't slice inside a multi-byte char.
        let s = "a".repeat(10) + "é"; // é is 2 bytes
        let out = truncate(&s, 11);
        assert_eq!(out.chars().count(), 11);
    }
}

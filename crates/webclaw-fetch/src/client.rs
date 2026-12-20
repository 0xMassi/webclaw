/// HTTP client with browser TLS fingerprint impersonation.
/// Uses wreq (BoringSSL) for browser-grade TLS + HTTP/2 fingerprinting.
/// Supports single and batch operations with proxy rotation.
/// Automatically detects PDF responses and extracts text via webclaw-pdf.
///
/// Two proxy modes:
/// - **Static**: single proxy (or none) baked into pre-built clients at construction.
/// - **Rotating**: pre-built pool of clients, each with a different proxy + fingerprint.
///   Same-host URLs are routed to the same client for HTTP/2 connection reuse.
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use rand::seq::SliceRandom;
use tokio::sync::Semaphore;
use tracing::{debug, instrument, warn};
use webclaw_pdf::PdfMode;

use crate::browser::{self, BrowserProfile, BrowserVariant};
use crate::error::FetchError;
use crate::failure::Failure;

/// Configuration for building a [`FetchClient`].
#[derive(Debug, Clone)]
pub struct FetchConfig {
    pub browser: BrowserProfile,
    /// Single proxy URL. Used when `proxy_pool` is empty.
    pub proxy: Option<String>,
    /// Pool of proxy URLs to rotate through.
    /// When non-empty, each proxy gets a pre-built client with a
    /// random browser fingerprint. Same-host URLs reuse the same client
    /// for HTTP/2 connection multiplexing.
    pub proxy_pool: Vec<String>,
    /// Longest wait for the response head, and longest pause between two
    /// chunks of the body. A body that keeps arriving is not cut by it; see
    /// [`total_timeout`](Self::total_timeout).
    pub timeout: Duration,
    /// Ceiling on one complete `fetch`, covering every attempt, redirect and
    /// body read. A body that is still arriving when it runs out keeps going
    /// while chunks keep coming, up to [`STREAMING_BODY_CAP`] from the start,
    /// so a large document on a slow link is not cut off mid-download.
    ///
    /// Without this the budget compounds and nothing states the real worst
    /// case: `timeout` is applied twice per attempt by the client, and the
    /// retry loop runs two attempts with a 1s pause, so a `timeout` of 12s
    /// permits 49s. Callers reasonably read `timeout: 12s` as "this returns in
    /// about 12 seconds"; a request that occupies a worker for 49s is a
    /// reliability problem, not a slow page.
    ///
    /// Defaults to `2 * timeout`: one attempt keeps its full head+body budget,
    /// so a slow-but-successful fetch is unaffected, while a retry can no
    /// longer extend past it. Retries exist for transient failures, which fail
    /// fast; retrying after a full-budget timeout rarely succeeds and always
    /// costs the caller another full budget.
    ///
    /// `None` restores the old compounding behaviour.
    pub total_timeout: Option<Duration>,
    pub follow_redirects: bool,
    pub max_redirects: u32,
    pub headers: HashMap<String, String>,
    pub pdf_mode: PdfMode,
    /// Keep successful responses in this directory and answer later fetches
    /// of the same URL, browser profile, headers and redirect settings from it
    /// without touching the network. Entries never expire; delete the
    /// directory to refresh. Challenge and bot-protection pages and HTTP errors
    /// are not kept, nor `Set-Cookie` headers. Cookies a site sets during a run
    /// are not part of the key. The directory and its files are readable by
    /// their owner only on Unix. Only the HTTP response is kept: rendering a
    /// cached page in the browser still loads its scripts over the network.
    pub cache: Option<std::path::PathBuf>,
    /// Hand every HTTP response the client receives, with the request that
    /// asked for it, to this callback, for example to keep them in a WARC
    /// file with [`crate::warc::Writer`]. With `follow_redirects`, the client
    /// then follows redirects itself, so every hop is passed, under the same
    /// rules: each target is checked, and credentials stay on their origin.
    /// Responses answered from `cache` are not passed, nor pages a browser
    /// loads.
    pub archive: Option<crate::warc::Archive>,
    /// Render pages that need JavaScript in a browser after fetching them
    /// over HTTP, keeping whichever extraction has more text. `None` never renders.
    #[cfg(feature = "browser")]
    pub render: Option<crate::render::RenderConfig>,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            browser: BrowserProfile::Chrome,
            proxy: None,
            proxy_pool: Vec::new(),
            timeout: Duration::from_secs(12),
            total_timeout: Some(Duration::from_secs(24)),
            follow_redirects: true,
            max_redirects: 10,
            headers: HashMap::from([("Accept-Language".to_string(), "en-US,en;q=0.9".to_string())]),
            pdf_mode: PdfMode::default(),
            cache: None,
            archive: None,
            #[cfg(feature = "browser")]
            render: None,
        }
    }
}

/// Result of a successful fetch.
#[derive(Debug, Clone)]
pub struct FetchResult {
    pub html: String,
    /// Original bytes for recognized binary documents; never lossily decoded as HTML.
    pub document_bytes: Option<bytes::Bytes>,
    pub status: u16,
    /// Final URL after any redirects.
    pub url: String,
    pub headers: http::HeaderMap,
    pub elapsed: Duration,
}

impl FetchResult {
    /// Extract an already fetched response without another network request.
    /// Call on a blocking worker when used by an async request handler.
    pub fn extract_with_options(
        &self,
        options: &webclaw_core::ExtractionOptions,
    ) -> Result<webclaw_core::ExtractionResult, FetchError> {
        extract_fetched(self, options, PdfMode::default())
    }
}

fn extract_fetched(
    fetched: &FetchResult,
    options: &webclaw_core::ExtractionOptions,
    pdf_mode: PdfMode,
) -> Result<webclaw_core::ExtractionResult, FetchError> {
    if let Some(bytes) = &fetched.document_bytes {
        if is_pdf_content_type(&fetched.headers) || bytes.starts_with(b"%PDF-") {
            let pdf = webclaw_pdf::extract_pdf(bytes, pdf_mode)?;
            return Ok(pdf_to_extraction_result(&pdf, &fetched.url));
        }
        if let Some(kind) =
            crate::document::is_document_content_type(&fetched.headers, &fetched.url)
        {
            let mut result = crate::document::extract_document(bytes, kind)?;
            result.metadata.url = Some(fetched.url.clone());
            return Ok(result);
        }
    }
    if !fetched.html.is_empty() {
        reject_unextractable_binary(&fetched.headers, &fetched.url, fetched.html.as_bytes())?;
    }
    if let Some(json) = json_body(&fetched.headers, &fetched.html) {
        if options
            .cancel
            .as_ref()
            .is_some_and(webclaw_core::CancelToken::is_cancelled)
        {
            return Err(webclaw_core::ExtractError::Cancelled.into());
        }
        return Ok(text_extraction_result(
            format!("```json\n{json}\n```"),
            json,
            &fetched.url,
        ));
    }
    if is_plain_text(&fetched.headers, &fetched.html) {
        return Ok(text_extraction_result(
            fetched.html.clone(),
            fetched.html.clone(),
            &fetched.url,
        ));
    }
    Ok(webclaw_core::extract_with_options(
        &fetched.html,
        Some(&fetched.url),
        options,
    )?)
}

const GOOGLE_CONSENT_DECLINED: &str = "SOCS=CAI";

fn skips_google_consent(url: &url::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.split('.')
            .any(|label| label == "google" || label == "youtube")
    })
}

fn is_plain_text(headers: &http::HeaderMap, body: &str) -> bool {
    let plain = headers
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/plain"));
    let head = body
        .trim_start()
        .get(..15)
        .unwrap_or("")
        .to_ascii_lowercase();
    plain
        && !body.trim().is_empty()
        && !head.starts_with("<!doctype html")
        && !head.starts_with("<html")
}

fn json_body(headers: &http::HeaderMap, body: &str) -> Option<String> {
    let mime = headers
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .and_then(|ct| ct.split(';').next())?
        .trim()
        .to_ascii_lowercase();
    if mime != "application/json" && !mime.ends_with("+json") {
        return None;
    }
    let body = body.trim();
    serde_json::from_str::<serde::de::IgnoredAny>(body).ok()?;
    Some(body.to_string())
}

/// Result for a single URL in a batch fetch operation.
#[derive(Debug)]
pub struct BatchResult {
    pub url: String,
    pub result: Result<FetchResult, FetchError>,
}

/// Result for a single URL in a batch fetch-and-extract operation.
#[derive(Debug)]
pub struct BatchExtractResult {
    pub url: String,
    pub result: Result<webclaw_core::ExtractionResult, FetchError>,
}

/// Buffered response that owns its body. Provides the same sync API
/// that webclaw-http::Response used to provide.
struct Response {
    status: u16,
    url: String,
    version: http::Version,
    ip: Option<std::net::IpAddr>,
    headers: http::HeaderMap,
    body: Vec<u8>,
}

fn declared_encoding(
    headers: &http::HeaderMap,
    body: &[u8],
) -> Option<&'static encoding_rs::Encoding> {
    let from_header = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(charset_label);
    let label = from_header
        .or_else(|| charset_label(&String::from_utf8_lossy(&body[..body.len().min(4096)])))?;
    encoding_rs::Encoding::for_label(label.as_bytes()).filter(|e| *e != encoding_rs::UTF_8)
}

fn charset_label(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find("charset=")? + "charset=".len();
    let label: String = lower[start..]
        .trim_start_matches(['"', '\'', ' '])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        .collect();
    (!label.is_empty()).then_some(label)
}

/// Maximum fetched body size. A single 50 MB HTML document is already
/// several orders of magnitude past any realistic page; larger responses
/// are either malicious (log bomb, zip-bomb decompressed) or streaming
/// bugs. Caps the blast radius of the HTML → markdown conversion
/// downstream (which could otherwise allocate multiple full-size Strings
/// per page in collapse_whitespace + strip_markdown).
const MAX_BODY_BYTES: u64 = 50 * 1024 * 1024;

/// Longest a fetch may run while its body is still arriving.
pub const STREAMING_BODY_CAP: Duration = Duration::from_secs(60);

tokio::task_local! { static BODY_BYTES: Arc<AtomicU64>; }

fn note_body_bytes(len: usize) {
    let _ = BODY_BYTES.try_with(|bytes| bytes.fetch_add(len as u64, Ordering::Relaxed));
}

/// Running decompression-bomb guard: reject as soon as the bytes already
/// buffered plus the next decompressed chunk would cross [`MAX_BODY_BYTES`].
/// Saturating arithmetic so a huge chunk length can't wrap the sum.
fn check_body_ceiling(buffered: usize, next_chunk: usize) -> Result<(), FetchError> {
    let total = (buffered as u64).saturating_add(next_chunk as u64);
    if total > MAX_BODY_BYTES {
        return Err(FetchError::BodyDecode(format!(
            "response body exceeds cap {MAX_BODY_BYTES} bytes (decompressed)"
        )));
    }
    Ok(())
}

impl Response {
    /// Buffer a wreq response into an owned Response.
    ///
    /// Rejects bodies that advertise a Content-Length beyond
    /// [`MAX_BODY_BYTES`] before we pay any allocation, then streams the
    /// body chunk-by-chunk while enforcing a running ceiling. `chunk()`
    /// yields *post-decompression* bytes (gzip/brotli/zstd/deflate are
    /// negotiated), so a tiny compressed payload that inflates to
    /// gigabytes is aborted as soon as the accumulated size crosses the
    /// cap — it never gets fully buffered in memory.
    async fn from_wreq(
        resp: wreq::Response,
        mut attempt: crate::transfer::Attempt,
        text: bool,
    ) -> Result<Self, FetchError> {
        attempt.transfer.status = Some(resp.status().as_u16());
        if let Some(len) = resp.content_length()
            && len > MAX_BODY_BYTES
        {
            return Err(FetchError::BodyDecode(format!(
                "response body {len} bytes exceeds cap {MAX_BODY_BYTES}"
            )));
        }
        let status = resp.status().as_u16();
        let url = resp.uri().to_string();
        let version = resp.version();
        let ip = resp.remote_addr().map(|addr| addr.ip());
        let headers = resp.headers().clone();

        // wreq 6.0.0-rc.29 dropped `Response::chunk()`. Stream post-decompression
        // bytes via `bytes_stream()` and keep enforcing the running ceiling so a
        // compression bomb is aborted before it is fully buffered in memory.
        // No capacity hint on purpose — see `into_text` and the note below.
        let mut buf: Vec<u8> = Vec::new();
        let mut sniffed = !text;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| FetchError::BodyDecode(e.to_string()))?;
            attempt.transfer.decoded_bytes = attempt
                .transfer
                .decoded_bytes
                .saturating_add(chunk.len() as u64);
            check_body_ceiling(buf.len(), chunk.len())?;
            note_body_bytes(chunk.len());
            buf.extend_from_slice(&chunk);
            if !sniffed && buf.len() >= SNIFF_BYTES {
                sniffed = true;
                reject_unextractable_binary(&headers, &url, &buf)?;
            }
        }
        if !sniffed && !buf.is_empty() {
            reject_unextractable_binary(&headers, &url, &buf)?;
        }

        attempt.transfer.complete = true;
        Ok(Self {
            status,
            url,
            version,
            ip,
            headers,
            body: buf,
        })
    }

    fn status(&self) -> u16 {
        self.status
    }
    fn url(&self) -> &str {
        &self.url
    }
    fn headers(&self) -> &http::HeaderMap {
        &self.headers
    }
    fn body(&self) -> &[u8] {
        &self.body
    }

    fn into_text(self) -> String {
        let bytes = match String::from_utf8(self.body) {
            Ok(text) => return text,
            Err(e) => e.into_bytes(),
        };
        match declared_encoding(&self.headers, &bytes) {
            Some(encoding) => encoding.decode(&bytes).0.into_owned(),
            None => String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    /// Consume the response and return the raw, undecoded body bytes.
    /// Used by [`FetchClient::fetch_raw`] for binary payloads (e.g. gzipped
    /// sitemaps) that must not be run through lossy UTF-8 decoding.
    fn into_body(self) -> bytes::Bytes {
        // `Bytes::from(Vec<u8>)` adopts the allocation; still no copy.
        bytes::Bytes::from(self.body)
    }
}

/// Internal representation of the client pool strategy.
struct ObservedClient {
    client: wreq::Client,
    proxy: Option<String>,
    sends: Option<http::HeaderMap>,
}
impl std::ops::Deref for ObservedClient {
    type Target = wreq::Client;
    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

enum ClientPool {
    /// Pre-built clients with a fixed proxy (or no proxy).
    /// Fingerprint rotation still works via the pool when `random` is true.
    Static {
        clients: Vec<ObservedClient>,
        random: bool,
    },
    /// Pre-built pool of clients, each with a different proxy + fingerprint.
    /// Requests pick a client deterministically by host for HTTP/2 connection reuse.
    Rotating { clients: Vec<ObservedClient> },
}

/// HTTP client with browser TLS + HTTP/2 fingerprinting via wreq.
///
/// Operates in two modes:
/// - **Static pool**: pre-built clients, optionally with fingerprint rotation.
///   Used when no `proxy_pool` is configured. Fast (no per-request construction).
/// - **Rotating pool**: pre-built clients, one per proxy in the pool.
///   Same-host URLs are routed to the same client for HTTP/2 multiplexing.
pub struct FetchClient {
    pool: ClientPool,
    pdf_mode: PdfMode,
    /// Optional cloud-fallback client. Extractors that need to
    /// escalate past bot protection call `client.cloud()` to get this
    /// out. Stored as `Arc` so cloning a `FetchClient` (common in
    /// axum state) doesn't clone the underlying reqwest pool.
    cloud: Option<std::sync::Arc<crate::cloud::CloudClient>>,
    /// Ceiling on one complete `fetch`. See [`FetchConfig::total_timeout`].
    total_timeout: Option<Duration>,
    stall: Duration,
    cache: Option<crate::cache::ResponseCache>,
    archive: Option<crate::warc::Archive>,
    redirects: Option<u32>,
    has_referer: bool,
    #[cfg(feature = "browser")]
    render: Option<crate::render::RenderConfig>,
    #[cfg(feature = "browser")]
    headers: Vec<(String, String)>,
    follow_redirects: bool,
}

impl FetchClient {
    async fn within_budget<F, T>(
        &self,
        started: Instant,
        url: &str,
        attempt: F,
    ) -> Result<T, FetchError>
    where
        F: std::future::Future<Output = Result<T, FetchError>>,
    {
        let Some(total) = self.total_timeout else {
            return attempt.await;
        };
        let remaining = total.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(FetchError::Build(format!(
                "fetch budget of {}ms exhausted for {url}",
                total.as_millis()
            )));
        }
        let bytes = Arc::new(AtomicU64::new(0));
        let attempt = BODY_BYTES.scope(bytes.clone(), attempt);
        tokio::pin!(attempt);
        let cap = tokio::time::Instant::from_std(started + STREAMING_BODY_CAP);
        let mut deadline = tokio::time::Instant::now() + remaining;
        let mut seen = 0;
        loop {
            if let Ok(res) = tokio::time::timeout_at(deadline, &mut attempt).await {
                return res;
            }
            let now = bytes.load(Ordering::Relaxed);
            if now == seen || tokio::time::Instant::now() >= cap {
                return Err(FetchError::Build(format!(
                    "fetch exceeded its {}ms budget for {url}",
                    total.as_millis()
                )));
            }
            seen = now;
            deadline = (tokio::time::Instant::now() + self.stall).min(cap);
        }
    }

    /// Build a new client from config.
    pub fn new(config: FetchConfig) -> Result<Self, FetchError> {
        #[cfg(feature = "browser")]
        if config.render.as_ref().is_some_and(|render| render.solve)
            && !matches!(
                config.browser,
                BrowserProfile::Chrome
                    | BrowserProfile::ChromeMacos
                    | BrowserProfile::Edge
                    | BrowserProfile::Chrome149
                    | BrowserProfile::ChromeMacos149
                    | BrowserProfile::Edge149
            )
        {
            return Err(FetchError::Build(
                "solving Cloudflare challenges sends Chrome's User-Agent over HTTP, so it needs a chrome, chrome-macos or edge browser profile".into(),
            ));
        }
        let variants = collect_variants(&config.browser);
        let pdf_mode = config.pdf_mode.clone();

        let pool = if config.proxy_pool.is_empty() {
            let clients = variants
                .into_iter()
                .map(|v| {
                    crate::tls::build_client(
                        v,
                        config.timeout,
                        &config.headers,
                        config.proxy.as_deref(),
                        config.follow_redirects && config.archive.is_none(),
                        config.max_redirects,
                    )
                    .map(|client| ObservedClient {
                        client,
                        proxy: config.proxy.as_deref().and_then(crate::transfer::authority),
                        sends: config
                            .archive
                            .as_ref()
                            .map(|_| crate::tls::request_headers(v, &config.headers)),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            let random = matches!(config.browser, BrowserProfile::Random);
            debug!(
                count = clients.len(),
                random, "fetch client ready (static pool)"
            );

            ClientPool::Static { clients, random }
        } else {
            let mut rng = rand::thread_rng();

            let clients = config
                .proxy_pool
                .iter()
                .map(|proxy| {
                    let v = *variants.choose(&mut rng).unwrap();
                    crate::tls::build_client(
                        v,
                        config.timeout,
                        &config.headers,
                        Some(proxy),
                        config.follow_redirects && config.archive.is_none(),
                        config.max_redirects,
                    )
                    .map(|client| ObservedClient {
                        client,
                        proxy: crate::transfer::authority(proxy),
                        sends: config
                            .archive
                            .as_ref()
                            .map(|_| crate::tls::request_headers(v, &config.headers)),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            debug!(
                clients = clients.len(),
                "fetch client ready (pre-built rotating pool)"
            );

            ClientPool::Rotating { clients }
        };

        let cache = config.cache.clone().map(|dir| {
            let mut headers: Vec<_> = config.headers.iter().collect();
            headers.sort();
            crate::cache::ResponseCache::new(
                dir,
                &(
                    format!("{:?}", config.browser),
                    headers,
                    config.follow_redirects,
                    config.max_redirects,
                ),
            )
        });

        Ok(Self {
            pool,
            pdf_mode,
            cloud: None,
            total_timeout: config.total_timeout,
            stall: config.timeout,
            cache,
            archive: config.archive.clone(),
            redirects: (config.follow_redirects && config.archive.is_some())
                .then_some(config.max_redirects),
            has_referer: config
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("referer")),
            #[cfg(feature = "browser")]
            render: config.render.clone(),
            #[cfg(feature = "browser")]
            headers: config.headers.clone().into_iter().collect(),
            follow_redirects: config.follow_redirects,
        })
    }

    /// Attach a cloud-fallback client. Returns `self` so it composes in
    /// a builder-ish way:
    ///
    /// ```ignore
    /// let client = FetchClient::new(config)?
    ///     .with_cloud(CloudClient::from_env()?);
    /// ```
    ///
    /// Extractors that can escalate past bot protection will call
    /// `client.cloud()` internally. Sets the field regardless of
    /// whether `cloud` is configured to bypass anything specific —
    /// attachment is cheap (just wraps in `Arc`).
    pub fn with_cloud(mut self, cloud: crate::cloud::CloudClient) -> Self {
        self.cloud = Some(std::sync::Arc::new(cloud));
        self
    }

    /// Optional cloud-fallback client, if one was attached via
    /// [`Self::with_cloud`]. Extractors that handle antibot sites
    /// pass this into `cloud::smart_fetch_html`.
    pub fn cloud(&self) -> Option<&crate::cloud::CloudClient> {
        self.cloud.as_deref()
    }

    /// Fetch a URL with per-site rescue paths: Reddit URLs are fetched as
    /// their Atom feed (the result keeps the requested URL), and Akamai-style
    /// challenge responses trigger a homepage cookie warmup and a retry whose result, error included, is the answer.
    /// The whole call shares one [`FetchConfig::total_timeout`]. Returns the same `FetchResult` shape as
    /// [`Self::fetch`] so every caller (CLI, MCP, OSS server, production
    /// server) benefits without shape churn.
    ///
    /// This is the method most callers want. Use plain [`Self::fetch`] only
    /// when you need literal no-rescue behavior (e.g. inside the rescue
    /// logic itself to avoid recursion).
    pub async fn fetch_smart(&self, url: &str) -> Result<FetchResult, FetchError> {
        self.fetch_smart_with_headers(url, &[]).await
    }

    /// Smart fetch with request-specific headers, including rescue retries.
    pub async fn fetch_smart_with_headers(
        &self,
        url: &str,
        extra: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        if crate::reddit::is_reddit_url(url) && !crate::reddit::is_challenge_answer(url) {
            return self
                .fetch_reddit(url, |at, exit| async move {
                    self.fetch_from(&at, extra, exit).await
                })
                .await;
        }
        self.within_budget(Instant::now(), url, async {
            let resp = self.fetch_with_headers(url, extra).await?;
            let resp = if resp.status == 403
                && !is_challenge_html(&resp.html)
                && !crate::cloud::is_bot_protected(&resp.html, &resp.headers)
                && !self.has_referer
                && !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("referer"))
            {
                let mut with_referer: Vec<(&str, &str)> = extra
                    .iter()
                    .copied()
                    .filter(|(k, _)| !k.eq_ignore_ascii_case("sec-fetch-site"))
                    .collect();
                with_referer.push(("referer", "https://www.google.com/"));
                with_referer.push(("sec-fetch-site", "cross-site"));
                debug!(
                    url,
                    "HTTP 403 without Referer, retrying with search referer"
                );
                match self.fetch_with_headers(url, &with_referer).await {
                    Ok(next) if next.status < 400 => next,
                    _ => resp,
                }
            } else {
                resp
            };
            let resp = match meta_refresh(&resp.html, &resp.url).filter(|_| resp.status < 400) {
                Some((delay, target)) => {
                    debug!(url, %target, "following a meta refresh");
                    tokio::time::sleep(delay).await;
                    match self.fetch_with_headers(&target, extra).await {
                        Ok(next) => next,
                        Err(e) => {
                            debug!(url, error = %e, "meta refresh target failed");
                            resp
                        }
                    }
                }
                None => resp,
            };
            let Some(homepage) = extract_homepage(url).filter(|_| is_challenge_html(&resp.html))
            else {
                return Ok(resp);
            };
            debug!("challenge detected, warming cookies via {homepage}");
            let _ = self.fetch_uncached(&homepage, extra).await;
            self.fetch_with_headers(url, extra).await
        })
        .await
    }

    /// The requests behind one Reddit page share a session, so one attempt
    /// keeps one proxy. A proxy pool repeats the whole flow through another.
    async fn fetch_reddit<F, Fut>(&self, url: &str, get: F) -> Result<FetchResult, FetchError>
    where
        F: Fn(String, Option<usize>) -> Fut,
        Fut: std::future::Future<Output = Result<FetchResult, FetchError>>,
    {
        let get = &get;
        if self.proxy_pool_size() < 2 {
            return crate::reddit::fetch(url, |at| get(at, None)).await;
        }
        self.with_retries(url, |exit| {
            crate::reddit::fetch(url, move |at| get(at, exit))
        })
        .await
    }

    /// Fetch a URL and return the raw HTML + response metadata.
    ///
    /// Retries once on transient failures (network errors, 429, 502-504,
    /// 520-524). The pause is 1s, or the response's `Retry-After` when it is
    /// longer and still fits the remaining [`FetchConfig::total_timeout`];
    /// a `Retry-After` that does not fit falls back to the 1s pause.
    /// No per-site rescue logic; use [`Self::fetch_smart`] for that.
    #[instrument(skip(self), fields(url = %url))]
    pub async fn fetch(&self, url: &str) -> Result<FetchResult, FetchError> {
        self.fetch_with_headers(url, &[]).await
    }

    async fn fetch_once_with_headers(
        &self,
        url: &str,
        extra: &[(&str, &str)],
        pick: Option<usize>,
    ) -> Result<FetchResult, FetchError> {
        let parsed_url = crate::url_security::validate_public_http_url(url).await?;
        let url = parsed_url.as_str();
        let start = Instant::now();
        let client = self.client_for(url, pick);

        let mut sent: Vec<(&str, String)> =
            extra.iter().map(|(k, v)| (*k, v.to_string())).collect();
        let has_cookie = extra
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        if !has_cookie && skips_google_consent(&parsed_url) {
            sent.push(("cookie", GOOGLE_CONSENT_DECLINED.to_string()));
        }
        #[cfg(feature = "browser")]
        let sent = {
            let mut sent = sent;
            if let Some(render) = self.render.as_ref().filter(|render| render.solve)
                && let Some((cookies, agent)) = render.pool.clearance(url)
            {
                debug!(url, "sending the clearance from a solved challenge");
                let own = self
                    .headers
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .chain(extra.iter().copied())
                    .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                    .map(|(_, value)| value);
                let cookies = own
                    .chain(std::iter::once(cookies.as_str()))
                    .collect::<Vec<_>>()
                    .join("; ");
                let hints: Vec<_> = crate::tls::chrome_client_hints(&agent)
                    .into_iter()
                    .flatten()
                    .collect();
                sent.retain(|(name, _)| {
                    !name.eq_ignore_ascii_case("cookie")
                        && !name.eq_ignore_ascii_case("user-agent")
                        && !hints
                            .iter()
                            .any(|(hint, _)| name.eq_ignore_ascii_case(hint))
                });
                sent.push(("cookie", cookies));
                sent.push(("user-agent", agent));
                sent.extend(hints);
            }
            sent
        };
        let response = self.send(client, url, &sent, true).await?;
        response_to_result(response, start)
    }

    /// Fetch a URL with extra per-request headers appended after the
    /// browser-profile defaults. Same retry semantics as `fetch`.
    ///
    /// Use this when an upstream API requires a header the global
    /// `FetchConfig.headers` shouldn't carry to other hosts (Instagram's
    /// `x-ig-app-id`, GitHub's `Authorization` once we wire `GITHUB_TOKEN`,
    /// Reddit's compliant UA when we add OAuth, etc.).
    ///
    /// With a render pool on a persistent browser profile, an HTML page is
    /// then loaded in the browser with the profile's cookies; see
    /// `render::RenderPool::load_in_profile` in a `browser` build.
    #[instrument(skip(self, extra), fields(url = %url, extra_count = extra.len()))]
    pub async fn fetch_with_headers(
        &self,
        url: &str,
        extra: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        self.fetch_from(url, extra, None).await
    }

    async fn fetch_from(
        &self,
        url: &str,
        extra: &[(&str, &str)],
        exit: Option<usize>,
    ) -> Result<FetchResult, FetchError> {
        let fetched = self.fetch_over_http(url, extra, exit).await?;
        #[cfg(feature = "browser")]
        if let Some(render) = &self.render {
            return render
                .pool
                .load_in_profile(url, fetched, render, &self.headers, self.follow_redirects)
                .await;
        }
        Ok(fetched)
    }

    async fn fetch_over_http(
        &self,
        url: &str,
        extra: &[(&str, &str)],
        exit: Option<usize>,
    ) -> Result<FetchResult, FetchError> {
        let cached = self
            .cache
            .as_ref()
            .map(|cache| (cache.clone(), cache.key(url, extra)));
        if let Some((cache, key)) = cached.clone() {
            let request = url.to_string();
            let hit = tokio::task::spawn_blocking(move || cache.read(&key, &request))
                .await
                .ok()
                .flatten();
            if let Some(hit) = hit {
                debug!(url, "answered from the cache");
                return Ok(hit);
            }
        }
        let fetched = match exit {
            Some(_) => self.fetch_once_with_headers(url, extra, exit).await?,
            None => self.fetch_uncached(url, extra).await?,
        };
        if let Some((cache, key)) = cached
            && fetched.status < 400
            && !is_challenge_html(&fetched.html)
            && !crate::cloud::is_bot_protected(&fetched.html, &fetched.headers)
            && !crate::reddit::is_check(&fetched.html, url)
        {
            let request = url.to_string();
            let stored = fetched.clone();
            let _ = tokio::task::spawn_blocking(move || cache.write(&key, &request, &stored)).await;
        }
        Ok(fetched)
    }

    async fn fetch_uncached(
        &self,
        url: &str,
        extra: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        self.with_retries(url, |pick| self.fetch_once_with_headers(url, extra, pick))
            .await
    }

    /// Retries an attempt the [`Failure`] classifier calls transient. With a
    /// proxy pool every retry leaves through a proxy this request has not
    /// used yet, straight away and up to [`ROTATING_ATTEMPTS`] times, and a
    /// 403 is retried too; a single exit retries once after a pause and keeps
    /// a 403, which the same address would only get again.
    async fn with_retries<T, F, Fut>(&self, url: &str, mut attempt: F) -> Result<T, FetchError>
    where
        T: Reply,
        F: FnMut(Option<usize>) -> Fut,
        Fut: std::future::Future<Output = Result<T, FetchError>>,
    {
        let started = Instant::now();
        let rotating = self.proxy_pool_size() > 1;
        let attempts = if rotating {
            ROTATING_ATTEMPTS
        } else {
            MAX_ATTEMPTS
        };
        let mut tried = Vec::new();
        for attempt_no in 1.. {
            let pick = self.rotating_pick(&tried);
            tried.extend(pick);
            let outcome = self.within_budget(started, url, attempt(pick)).await;
            let failure = match &outcome {
                Ok(reply) => Failure::of_status(reply.status()),
                Err(e) => Failure::of_error(e),
            };
            let wait = match failure {
                _ if attempt_no == attempts => None,
                Some(f) if f.needs_another_exit() && !rotating => None,
                Some(_) if rotating => self.next_exit_wait(started),
                Some(_) => {
                    self.retry_wait(started, outcome.as_ref().ok().and_then(Reply::retry_after))
                }
                None => None,
            };
            let (Some(wait), Some(failure)) = (wait, failure) else {
                return outcome;
            };
            match &outcome {
                Ok(reply) => warn!(
                    url,
                    status = reply.status(),
                    failure = failure.label(),
                    attempt_no,
                    rotating,
                    wait_ms = wait.as_millis() as u64,
                    "retryable status, will retry"
                ),
                Err(e) => warn!(
                    url,
                    error = %e,
                    failure = failure.label(),
                    attempt_no,
                    rotating,
                    wait_ms = wait.as_millis() as u64,
                    "transient error, will retry"
                ),
            }
            tokio::time::sleep(wait).await;
        }
        unreachable!("the loop returns on the last attempt")
    }

    fn next_exit_wait(&self, started: Instant) -> Option<Duration> {
        let spent = self
            .total_timeout
            .is_some_and(|total| total.saturating_sub(started.elapsed()).is_zero());
        (!spent).then_some(Duration::ZERO)
    }

    fn retry_wait(&self, started: Instant, retry_after: Option<Duration>) -> Option<Duration> {
        let wait = retry_after.map_or(RETRY_PAUSE, |d| d.max(RETRY_PAUSE));
        let ceiling = self.total_timeout.map_or(RETRY_AFTER_CAP, |total| {
            total.saturating_sub(started.elapsed())
        });
        [wait, RETRY_PAUSE].into_iter().find(|w| *w < ceiling)
    }

    async fn send(
        &self,
        client: &ObservedClient,
        url: &str,
        sent: &[(&str, String)],
        text: bool,
    ) -> Result<Response, FetchError> {
        let Some(archive) = &self.archive else {
            let mut req = client.get(url);
            for (k, v) in sent {
                req = req.header(*k, v.as_str());
            }
            let attempt = crate::transfer::Attempt::new(url, client.proxy.as_deref());
            return Response::from_wreq(req.send().await?, attempt, text).await;
        };
        let mut headers = client.sends.clone().unwrap_or_default();
        for (name, value) in sent {
            if let (Ok(name), Ok(value)) = (
                http::header::HeaderName::from_bytes(name.as_bytes()),
                http::header::HeaderValue::from_str(value),
            ) {
                headers.insert(name, value);
            }
        }
        let mut url = url::Url::parse(url).map_err(|_| FetchError::InvalidUrl(url.into()))?;
        let mut hops = 0;
        loop {
            let attempt = crate::transfer::Attempt::new(url.as_str(), client.proxy.as_deref());
            let mut req = client
                .get(url.as_str())
                .default_headers(false)
                .headers(headers.clone());
            if let Some(max) = self.redirects {
                req = req.redirect(crate::tls::stop_at_redirect(hops < max));
            }
            let resp = req.send().await?;
            let response = Response::from_wreq(resp, attempt, text).await?;
            (archive.0)(&crate::warc::Exchange {
                url: &response.url,
                request_headers: &headers,
                status: response.status,
                version: response.version,
                headers: &response.headers,
                body: &response.body,
                ip: response.ip,
            });
            let next = self
                .redirects
                .filter(|_| matches!(response.status, 301 | 302 | 303 | 307 | 308))
                .and_then(|_| response.headers.get(http::header::LOCATION)?.to_str().ok())
                .and_then(|location| url.join(location).ok());
            let Some(next) = next else {
                return Ok(response);
            };
            hops += 1;
            let next = crate::url_security::validate_public_http_url(next.as_str()).await?;
            if next.origin() != url.origin() {
                for name in [
                    http::header::AUTHORIZATION,
                    http::header::COOKIE,
                    http::header::HeaderName::from_static("cookie2"),
                    http::header::PROXY_AUTHORIZATION,
                    http::header::WWW_AUTHENTICATE,
                ] {
                    headers.remove(name);
                }
            }
            headers.remove(http::header::REFERER);
            if !(url.scheme() == "https" && next.scheme() == "http") {
                let mut referer = url.clone();
                let _ = referer.set_username("");
                let _ = referer.set_password(None);
                referer.set_fragment(None);
                if let Ok(value) = http::HeaderValue::from_str(referer.as_str()) {
                    headers.insert(http::header::REFERER, value);
                }
            }
            url = next;
        }
    }

    /// POST `body` as JSON with extra headers. One attempt within
    /// [`FetchConfig::total_timeout`], through the same SSRF check and client
    /// pool as [`Self::fetch`], without the cache or any rescue.
    pub async fn post_json(
        &self,
        url: &str,
        body: &str,
        extra: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        self.post_encoded(url, body, "application/json", extra)
            .await
    }

    /// Submit URL-encoded fields once. Use a client with redirects disabled
    /// so the form data cannot be resubmitted to another origin.
    pub async fn post_form(
        &self,
        url: &str,
        fields: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        if self.follow_redirects {
            return Err(FetchError::Build(
                "form submission requires redirects disabled".into(),
            ));
        }
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .finish();
        self.post_encoded(url, &body, "application/x-www-form-urlencoded", &[])
            .await
    }

    async fn post_encoded(
        &self,
        url: &str,
        body: &str,
        content_type: &str,
        extra: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        self.within_budget(Instant::now(), url, async {
            let parsed_url = crate::url_security::validate_public_http_url(url).await?;
            let url = parsed_url.as_str();
            let start = Instant::now();
            let client = self.pick_client(url);
            let mut req = client
                .post(url)
                .header("content-type", content_type)
                .body(body.to_string());
            for (name, value) in extra {
                req = req.header(*name, *value);
            }
            let attempt = crate::transfer::Attempt::new(url, client.proxy.as_deref());
            response_to_result(
                Response::from_wreq(req.send().await?, attempt, true).await?,
                start,
            )
        })
        .await
    }

    /// Fetch a URL and return the raw, undecoded response body as bytes.
    ///
    /// Unlike [`fetch`](Self::fetch), this does **not** run the body through
    /// `String::from_utf8_lossy`, so binary payloads survive intact. This is
    /// required for gzipped sitemaps (`.xml.gz`): such files are served with
    /// `Content-Type: application/gzip` and *no* `Content-Encoding`, so wreq
    /// never auto-inflates them — the bytes arrive as raw gzip and the lossy
    /// String path would mangle them. Callers detect the gzip magic
    /// (`0x1f 0x8b`) and gunzip before parsing.
    ///
    /// One attempt, bounded by [`FetchConfig::total_timeout`], for callers
    /// that run their own fallback on a failure. Returns `(status, body)`.
    pub async fn fetch_raw(&self, url: &str) -> Result<(u16, bytes::Bytes), FetchError> {
        self.within_budget(Instant::now(), url, self.fetch_raw_once(url, None))
            .await
    }

    pub(crate) async fn fetch_raw_with_retries(
        &self,
        url: &str,
    ) -> Result<(u16, bytes::Bytes), FetchError> {
        self.with_retries(url, |pick| self.fetch_raw_once(url, pick))
            .await
    }

    async fn fetch_raw_once(
        &self,
        url: &str,
        pick: Option<usize>,
    ) -> Result<(u16, bytes::Bytes), FetchError> {
        let parsed_url = crate::url_security::validate_public_http_url(url).await?;
        let url = parsed_url.as_str();
        let client = self.client_for(url, pick);
        let response = self.send(client, url, &[], false).await?;
        Ok((response.status(), response.into_body()))
    }

    /// Fetch a URL then extract structured content.
    #[instrument(skip(self), fields(url = %url))]
    pub async fn fetch_and_extract(
        &self,
        url: &str,
    ) -> Result<webclaw_core::ExtractionResult, FetchError> {
        self.fetch_and_extract_with_options(url, &webclaw_core::ExtractionOptions::default())
            .await
    }

    /// Fetch a URL then extract structured content with custom extraction options.
    #[instrument(skip(self, options), fields(url = %url))]
    pub async fn fetch_and_extract_with_options(
        &self,
        url: &str,
        options: &webclaw_core::ExtractionOptions,
    ) -> Result<webclaw_core::ExtractionResult, FetchError> {
        let fetched = self.fetch_smart(url).await?;
        self.extract_page(fetched, options).await.1
    }

    /// [`Self::extract`], then, with `FetchConfig::render` set, render the
    /// page when it seems to need JavaScript and keep whichever extraction
    /// has more text. Returns the page that extraction came from.
    pub async fn extract_page(
        &self,
        fetched: FetchResult,
        options: &webclaw_core::ExtractionOptions,
    ) -> (
        FetchResult,
        Result<webclaw_core::ExtractionResult, FetchError>,
    ) {
        if let Some(solved) = self.solve_challenge(&fetched).await {
            return match solved {
                Ok(page) => {
                    let extracted = self.extract(&page, options);
                    (page, extracted)
                }
                Err(e) => (fetched, Err(e)),
            };
        }
        let extracted = self.extract(&fetched, options);
        let words = match &extracted {
            Ok(result) => result.metadata.word_count,
            Err(FetchError::Content(_)) => 0,
            Err(_) => return (fetched, extracted),
        };
        let Some(rendered) = self.render_if_needed(&fetched, words).await else {
            return (fetched, extracted);
        };
        let from_render = self.extract(&rendered, options);
        let rendered_words = from_render.as_ref().map_or(0, |r| r.metadata.word_count);
        if rendered_words > words {
            (rendered, from_render)
        } else {
            (fetched, extracted)
        }
    }

    /// Get past the Cloudflare challenge that `fetched` is, when
    /// `FetchConfig::render` solves challenges: `None` when it does not or
    /// `fetched` is no challenge, and the render's error when the challenge
    /// stays.
    pub async fn solve_challenge(
        &self,
        fetched: &FetchResult,
    ) -> Option<Result<FetchResult, FetchError>> {
        if fetched.document_bytes.is_some()
            || !crate::cloud::is_cloudflare_challenge(&fetched.html, &fetched.headers)
        {
            return None;
        }
        #[cfg(feature = "browser")]
        if let Some(render) = self.render.as_ref().filter(|render| render.solve) {
            return Some(render.pool.solve(fetched, render, &self.headers).await);
        }
        None
    }

    /// Render `fetched` with `FetchConfig::render` when it is set and the
    /// page seems to need it; `http_words` is the word count extracted over HTTP.
    pub async fn render_if_needed(
        &self,
        fetched: &FetchResult,
        http_words: usize,
    ) -> Option<FetchResult> {
        #[cfg(feature = "browser")]
        if let Some(render) = &self.render {
            return render
                .pool
                .render_if_needed(fetched, http_words, render, &self.headers)
                .await;
        }
        let _ = (fetched, http_words);
        None
    }

    /// Extract an already fetched page exactly as
    /// [`Self::fetch_and_extract_with_options`] does: an HTTP error status
    /// fails, PDFs and office documents go through their parsers, LinkedIn
    /// posts use their embedded data, and an empty extraction fails unless
    /// the options allow it.
    pub fn extract(
        &self,
        fetched: &FetchResult,
        options: &webclaw_core::ExtractionOptions,
    ) -> Result<webclaw_core::ExtractionResult, FetchError> {
        FetchError::check_status(fetched.status)?;
        if fetched.document_bytes.is_some() {
            return extract_fetched(fetched, options, self.pdf_mode.clone());
        }
        if crate::linkedin::is_linkedin_post(&fetched.url)
            && let Some(result) =
                crate::linkedin::extract_linkedin_post(&fetched.html, &fetched.url)
        {
            return Ok(result);
        }
        let extraction = extract_fetched(fetched, options, self.pdf_mode.clone())?;
        if let Some(issue) = webclaw_core::quality::content_issue(&extraction)
            && (issue != webclaw_core::quality::ContentIssue::Empty
                || !webclaw_core::quality::allows_empty_content(&fetched.html, options))
        {
            return Err(issue.into());
        }
        Ok(extraction)
    }

    /// Fetch multiple URLs concurrently with bounded parallelism.
    pub async fn fetch_batch(
        self: &Arc<Self>,
        urls: &[&str],
        concurrency: usize,
    ) -> Vec<BatchResult> {
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::with_capacity(urls.len());

        for (idx, url) in urls.iter().enumerate() {
            let permit = Arc::clone(&semaphore);
            let client = Arc::clone(self);
            let url = url.to_string();

            handles.push(crate::transfer::spawn(async move {
                // Don't panic if the semaphore has been closed under us
                // (adversarial runtime state or shutdown race). Surface a
                // typed error instead so the caller sees one failed URL in
                // the batch instead of a silently-dropped task.
                let result = match permit.acquire().await {
                    Ok(_permit) => client.fetch(&url).await,
                    Err(_) => Err(FetchError::Build("semaphore closed before acquire".into())),
                };
                (idx, BatchResult { url, result })
            }));
        }

        collect_ordered(handles, urls.len()).await
    }

    /// Fetch and extract multiple URLs concurrently with bounded parallelism.
    pub async fn fetch_and_extract_batch(
        self: &Arc<Self>,
        urls: &[&str],
        concurrency: usize,
    ) -> Vec<BatchExtractResult> {
        self.fetch_and_extract_batch_with_options(
            urls,
            concurrency,
            &webclaw_core::ExtractionOptions::default(),
        )
        .await
    }

    /// Fetch and extract multiple URLs concurrently with custom extraction options.
    pub async fn fetch_and_extract_batch_with_options(
        self: &Arc<Self>,
        urls: &[&str],
        concurrency: usize,
        options: &webclaw_core::ExtractionOptions,
    ) -> Vec<BatchExtractResult> {
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::with_capacity(urls.len());

        for (idx, url) in urls.iter().enumerate() {
            let permit = Arc::clone(&semaphore);
            let client = Arc::clone(self);
            let url = url.to_string();
            let opts = options.clone();

            handles.push(crate::transfer::spawn(async move {
                let result = match permit.acquire().await {
                    Ok(_permit) => client.fetch_and_extract_with_options(&url, &opts).await,
                    Err(_) => Err(FetchError::Build("semaphore closed before acquire".into())),
                };
                (idx, BatchExtractResult { url, result })
            }));
        }

        collect_ordered(handles, urls.len()).await
    }

    /// Fetch and extract many URLs, yielding each result as it completes.
    ///
    /// Prefer this over [`fetch_and_extract_batch`](Self::fetch_and_extract_batch)
    /// for large inputs. That one spawns a task per URL up front and collects
    /// everything into a `Vec`, so both task count and memory scale with the
    /// input — which is what forces callers to impose an arbitrary maximum
    /// batch size. This polls at most `concurrency` futures at a time and hands
    /// each result straight to the consumer, so a batch of ten URLs and a batch
    /// of ten thousand cost the same at rest and no cap is needed.
    ///
    /// Results arrive in **completion order**, not input order — that is the
    /// point of streaming. Use `fetch_and_extract_batch` when order matters and
    /// the input is small enough to buffer.
    ///
    /// ```ignore
    /// use futures_util::StreamExt;
    /// let mut s = client.fetch_and_extract_batch_stream(urls, 10, opts);
    /// while let Some(res) = s.next().await {
    ///     // write it out; nothing accumulates
    /// }
    /// ```
    pub fn fetch_and_extract_batch_stream(
        self: &Arc<Self>,
        urls: Vec<String>,
        concurrency: usize,
        options: webclaw_core::ExtractionOptions,
        // `use<>`: the stream clones the Arc internally and borrows nothing,
        // so it must not capture `&self`'s lifetime — otherwise callers cannot
        // return it from the scope that built it (e.g. an axum handler
        // streaming a response body).
    ) -> impl futures_util::Stream<Item = BatchExtractResult> + use<> {
        let client = Arc::clone(self);
        let options = Arc::new(options);
        futures_util::stream::iter(urls.into_iter().map(move |url| {
            let client = Arc::clone(&client);
            let options = Arc::clone(&options);
            async move {
                let result = client.fetch_and_extract_with_options(&url, &options).await;
                BatchExtractResult { url, result }
            }
        }))
        // Bounds in-flight work without materialising a task per URL.
        .buffer_unordered(concurrency.max(1))
    }

    /// Returns the number of proxies in the rotation pool, or 0 if static mode.
    pub fn proxy_pool_size(&self) -> usize {
        match &self.pool {
            ClientPool::Static { .. } => 0,
            ClientPool::Rotating { clients } => clients.len(),
        }
    }

    fn rotating_pick(&self, tried: &[usize]) -> Option<usize> {
        use rand::Rng;
        let ClientPool::Rotating { clients } = &self.pool else {
            return None;
        };
        let n = clients.len();
        let start = rand::thread_rng().gen_range(0..n);
        (0..n)
            .map(|k| (start + k) % n)
            .find(|i| !tried.contains(i))
            .or(Some(start))
    }

    fn client_for(&self, url: &str, pick: Option<usize>) -> &ObservedClient {
        match (&self.pool, pick) {
            (ClientPool::Rotating { clients }, Some(i)) if i < clients.len() => &clients[i],
            _ => self.pick_client(url),
        }
    }

    /// Pick a client from the pool for a given URL.
    fn pick_client(&self, url: &str) -> &ObservedClient {
        match &self.pool {
            ClientPool::Static { clients, random } => {
                if *random {
                    let host = extract_host(url);
                    pick_for_host(clients, &host)
                } else {
                    &clients[0]
                }
            }
            ClientPool::Rotating { clients } => pick_random(clients),
        }
    }
}

// ---------------------------------------------------------------------------
// Fetcher trait implementation
//
// Vertical extractors consume the [`crate::fetcher::Fetcher`] trait
// rather than `FetchClient` directly, which is what lets the production
// API server swap in a tls-sidecar-backed implementation without
// pulling wreq into its dependency graph. For everyone else (CLI, MCP,
// self-hosted OSS server) this impl means "pass the FetchClient you
// already have; nothing changes".
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
impl crate::fetcher::Fetcher for FetchClient {
    async fn fetch_reddit_thread(&self, url: &str) -> Result<FetchResult, FetchError> {
        self.fetch_smart(url).await
    }

    async fn fetch(&self, url: &str) -> Result<FetchResult, FetchError> {
        FetchClient::fetch(self, url).await
    }

    async fn fetch_with_headers(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        FetchClient::fetch_with_headers(self, url, headers).await
    }

    async fn post_json(
        &self,
        url: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> Result<FetchResult, FetchError> {
        FetchClient::post_json(self, url, body, headers).await
    }

    fn cloud(&self) -> Option<&crate::cloud::CloudClient> {
        FetchClient::cloud(self)
    }

    async fn render_if_needed(
        &self,
        fetched: &FetchResult,
        http_words: usize,
    ) -> Option<FetchResult> {
        FetchClient::render_if_needed(self, fetched, http_words).await
    }

    async fn solve_challenge(
        &self,
        fetched: &FetchResult,
    ) -> Option<Result<FetchResult, FetchError>> {
        FetchClient::solve_challenge(self, fetched).await
    }

    fn solves_challenges(&self) -> bool {
        #[cfg(feature = "browser")]
        if let Some(render) = &self.render {
            return render.solve;
        }
        false
    }
}

/// Collect the browser variants to use based on the browser profile.
fn collect_variants(profile: &BrowserProfile) -> Vec<BrowserVariant> {
    match profile {
        BrowserProfile::Random => browser::all_variants(),
        BrowserProfile::Chrome => vec![browser::latest_chrome()],
        BrowserProfile::ChromeMacos => vec![BrowserVariant::ChromeMacos],
        BrowserProfile::Firefox => vec![browser::latest_firefox()],
        BrowserProfile::Safari => vec![BrowserVariant::Safari],
        BrowserProfile::Edge => vec![BrowserVariant::Edge],
        BrowserProfile::SafariIos => vec![BrowserVariant::SafariIos26],
        BrowserProfile::Chrome149 => vec![BrowserVariant::Chrome149],
        BrowserProfile::ChromeMacos149 => vec![BrowserVariant::ChromeMacos149],
        BrowserProfile::Edge149 => vec![BrowserVariant::Edge149],
        BrowserProfile::Firefox151 => vec![BrowserVariant::Firefox151],
        BrowserProfile::Safari26 => vec![BrowserVariant::Safari26],
    }
}

/// Convert a buffered Response into a FetchResult.
fn response_to_result(response: Response, start: Instant) -> Result<FetchResult, FetchError> {
    let status = response.status();
    let final_url = response.url().to_string();
    let headers = response.headers().clone();
    let binary = is_pdf_content_type(&headers)
        || response.body().starts_with(b"%PDF-")
        || crate::document::is_document_content_type(&headers, &final_url).is_some();
    let (html, document_bytes) = if binary {
        (String::new(), Some(bytes::Bytes::from(response.body)))
    } else {
        (response.into_text(), None)
    };
    let elapsed = start.elapsed();

    debug!(status, elapsed_ms = %elapsed.as_millis(), "fetch complete");

    Ok(FetchResult {
        document_bytes,
        html,
        status,
        url: final_url,
        headers,
        elapsed,
    })
}

/// Extract the host from a URL, returning empty string on parse failure.
fn extract_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_default()
}

/// Pick a client deterministically based on a host string.
/// Same host always gets the same client, enabling HTTP/2 connection reuse.
fn pick_for_host<'a>(clients: &'a [ObservedClient], host: &str) -> &'a ObservedClient {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    host.hash(&mut hasher);
    let idx = (hasher.finish() as usize) % clients.len();
    &clients[idx]
}

/// Pick a random client from the pool for per-request rotation.
fn pick_random(clients: &[ObservedClient]) -> &ObservedClient {
    use rand::Rng;
    let idx = rand::thread_rng().gen_range(0..clients.len());
    &clients[idx]
}

const MAX_ATTEMPTS: usize = 2;
const ROTATING_ATTEMPTS: usize = 3;

trait Reply {
    fn status(&self) -> u16;
    fn retry_after(&self) -> Option<Duration> {
        None
    }
}

impl Reply for FetchResult {
    fn status(&self) -> u16 {
        self.status
    }
    fn retry_after(&self) -> Option<Duration> {
        retry_after(&self.headers)
    }
}

impl Reply for (u16, bytes::Bytes) {
    fn status(&self) -> u16 {
        self.0
    }
}
const MAX_REFRESH_DELAY: Duration = Duration::from_secs(10);
const MAX_REFRESH_PAGE_BYTES: usize = 64 * 1024;

fn meta_refresh(html: &str, base: &str) -> Option<(Duration, String)> {
    static NOSCRIPT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static REFRESH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if html.len() > MAX_REFRESH_PAGE_BYTES {
        return None;
    }
    let visible = NOSCRIPT
        .get_or_init(|| regex::Regex::new(r"(?is)<noscript\b.*?</noscript\s*>").unwrap())
        .replace_all(html, "");
    let content = REFRESH
        .get_or_init(|| {
            regex::Regex::new(
                r#"(?is)<meta\b[^>]*\bhttp-equiv\s*=\s*["']?refresh\b[^>]*\bcontent\s*=\s*(?:"([^"]*)"|'([^']*)')"#,
            )
            .unwrap()
        })
        .captures(&visible)
        .and_then(|c| c.get(1).or_else(|| c.get(2)))?
        .as_str();
    let (delay, target) = content.split_once([';', ','])?;
    let delay = Duration::try_from_secs_f64(delay.trim().parse().ok()?).ok()?;
    let target = target.trim();
    let target = match target.get(..3) {
        Some(key) if key.eq_ignore_ascii_case("url") => {
            target[3..].trim_start().strip_prefix('=')?
        }
        _ => target,
    };
    let target = target.trim().trim_matches(['"', '\'']);
    let base = url::Url::parse(base).ok()?;
    let next = base.join(target).ok()?;
    let followable =
        delay <= MAX_REFRESH_DELAY && matches!(next.scheme(), "http" | "https") && next != base;
    followable.then(|| (delay, next.to_string()))
}

const RETRY_PAUSE: Duration = Duration::from_secs(1);
const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

// ponytail: delta-seconds only; the HTTP-date form falls back to RETRY_PAUSE. Parse it if a target needs it.
fn retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    let value = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse().ok().map(Duration::from_secs)
}

const SNIFF_BYTES: usize = 1024;

fn reject_unextractable_binary(
    headers: &http::HeaderMap,
    url: &str,
    head: &[u8],
) -> Result<(), FetchError> {
    if !is_unextractable_binary(headers, url, head) {
        return Ok(());
    }
    let mime = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("unknown type");
    Err(FetchError::Binary(mime.to_string()))
}

fn is_unextractable_binary(headers: &http::HeaderMap, url: &str, head: &[u8]) -> bool {
    if is_pdf_content_type(headers)
        || head.starts_with(b"%PDF-")
        || crate::document::is_document_content_type(headers, url).is_some()
    {
        return false;
    }
    let mime = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("text/") || ["html", "xml", "json"].iter().any(|t| mime.ends_with(t)) {
        return false;
    }
    if ["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|p| mime.starts_with(p))
    {
        return true;
    }
    head.iter().take(SNIFF_BYTES).any(|&b| b == 0)
}

fn is_pdf_content_type(headers: &http::HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .map(|ct| {
            let mime = ct.split(';').next().unwrap_or("").trim();
            mime.eq_ignore_ascii_case("application/pdf")
        })
        .unwrap_or(false)
}

/// Same as `is_challenge_response`, operating on a body string directly
/// so callers holding a `FetchResult` can reuse the heuristic.
fn is_challenge_html(html: &str) -> bool {
    let len = html.len();
    if len > 15_000 || len == 0 {
        return false;
    }
    let lower = html.to_lowercase();
    if lower.contains("<title>challenge page</title>") {
        return true;
    }
    if lower.contains("bazadebezolkohpepadr") && len < 5_000 {
        return true;
    }
    false
}

/// Extract the homepage URL (scheme + host[:port]) from a full URL.
fn extract_homepage(url: &str) -> Option<String> {
    url::Url::parse(url).ok().map(|u| {
        let host = u.host_str().unwrap_or("");
        // `port()` is `Some` only for a non-default port; include it so a
        // host like example.com:8443 is warmed on the right port.
        match u.port() {
            Some(port) => format!("{}://{}:{}/", u.scheme(), host, port),
            None => format!("{}://{}/", u.scheme(), host),
        }
    })
}

/// Convert a webclaw-pdf PdfResult into a webclaw-core ExtractionResult.
fn pdf_to_extraction_result(
    pdf: &webclaw_pdf::PdfResult,
    url: &str,
) -> webclaw_core::ExtractionResult {
    let mut result = text_extraction_result(webclaw_pdf::to_markdown(pdf), pdf.text.clone(), url);
    result.metadata.title = pdf.metadata.title.clone();
    result.metadata.description = pdf.metadata.subject.clone();
    result.metadata.author = pdf.metadata.author.clone();
    result
}

fn text_extraction_result(
    markdown: String,
    plain_text: String,
    url: &str,
) -> webclaw_core::ExtractionResult {
    let word_count = markdown.split_whitespace().count();

    webclaw_core::ExtractionResult {
        metadata: webclaw_core::Metadata {
            title: None,
            description: None,
            author: None,
            published_date: None,
            language: None,
            url: Some(url.to_string()),
            site_name: None,
            image: None,
            favicon: None,
            word_count,
        },
        content: webclaw_core::Content {
            markdown,
            plain_text,
            links: Vec::new(),
            images: Vec::new(),
            code_blocks: Vec::new(),
            raw_html: None,
        },
        domain_data: None,
        structured_data: vec![],
    }
}

/// Collect spawned tasks and reorder results to match input order.
async fn collect_ordered<T>(
    handles: Vec<tokio::task::JoinHandle<(usize, T)>>,
    len: usize,
) -> Vec<T> {
    let mut slots: Vec<Option<T>> = (0..len).map(|_| None).collect();

    for handle in handles {
        match handle.await {
            Ok((idx, result)) => {
                slots[idx] = Some(result);
            }
            Err(e) => {
                warn!(error = %e, "batch task panicked");
            }
        }
    }

    slots.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_source_files_are_returned_verbatim() {
        let source = "@model HomeVm\n<div class=\"row\">\n  @foreach (var v in Model.Vehicles) { <span>@v.Name</span> }\n</div>\n";
        let mut response = resp_with_body(source.as_bytes().to_vec());
        response
            .headers
            .insert("content-type", "text/plain; charset=utf-8".parse().unwrap());
        let fetched = response_to_result(response, Instant::now()).unwrap();
        let result = fetched.extract_with_options(&Default::default()).unwrap();
        assert_eq!(result.content.markdown, source);
        assert!(result.metadata.word_count > 5);

        let mut mislabeled = resp_with_body(
            b"<!DOCTYPE html><html><body><p>Hello there friend</p></body></html>".to_vec(),
        );
        mislabeled
            .headers
            .insert("content-type", "text/plain".parse().unwrap());
        let fetched = response_to_result(mislabeled, Instant::now()).unwrap();
        let result = fetched.extract_with_options(&Default::default()).unwrap();
        assert!(!result.content.markdown.contains("<p>"));
    }

    #[test]
    fn json_bodies_come_back_as_json() {
        let body = r#"[{"id":18446744073709551617,"price":1.10,"description":"<table><tr><td><p>cell<\/p><\/td><\/tr>"}]"#;
        let mut response = resp_with_body(body.as_bytes().to_vec());
        response.headers.insert(
            "content-type",
            "application/json; charset=UTF-8".parse().unwrap(),
        );
        let fetched = response_to_result(response, Instant::now()).unwrap();
        let result = fetched.extract_with_options(&Default::default()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.content.plain_text).unwrap();
        assert!(
            result
                .content
                .plain_text
                .contains(r#""id":18446744073709551617,"price":1.10"#)
        );
        assert_eq!(
            parsed[0]["description"],
            "<table><tr><td><p>cell</p></td></tr>"
        );
        assert!(result.content.markdown.starts_with("```json\n"));

        let token = webclaw_core::CancelToken::new();
        token.cancel();
        let cancelled = fetched.extract_with_options(&webclaw_core::ExtractionOptions {
            cancel: Some(token),
            ..Default::default()
        });
        assert!(matches!(
            cancelled,
            Err(FetchError::Extraction(
                webclaw_core::ExtractError::Cancelled
            ))
        ));

        let mut html_labeled_json =
            resp_with_body(b"<html><body><p>not json</p></body></html>".to_vec());
        html_labeled_json
            .headers
            .insert("content-type", "application/json".parse().unwrap());
        let fetched = response_to_result(html_labeled_json, Instant::now()).unwrap();
        let result = fetched.extract_with_options(&Default::default()).unwrap();
        assert!(!result.content.markdown.starts_with("```json"));
    }

    #[test]
    fn google_hosts_get_the_declined_consent_cookie() {
        for host in [
            "https://chromewebstore.google.com/detail/x",
            "https://www.google.de/maps",
            "https://www.youtube.com/watch?v=x",
        ] {
            assert!(
                skips_google_consent(&url::Url::parse(host).unwrap()),
                "{host}"
            );
        }
        for host in ["https://googleblog.example/", "https://example.com/google"] {
            assert!(
                !skips_google_consent(&url::Url::parse(host).unwrap()),
                "{host}"
            );
        }
    }

    #[test]
    fn executables_and_other_binaries_are_refused_not_extracted() {
        let mut exe =
            b"MZ\x90\x00\x03\x00\x00\x00\x04\x00This program cannot be run in DOS mode.".to_vec();
        exe.extend(std::iter::repeat_n(0u8, 64));
        let mut response = resp_with_body(exe);
        response
            .headers
            .insert("content-type", "application/octet-stream".parse().unwrap());
        let fetched = response_to_result(response, Instant::now()).unwrap();
        let err = fetched
            .extract_with_options(&Default::default())
            .unwrap_err();
        assert!(
            matches!(&err, FetchError::Binary(mime) if mime == "application/octet-stream"),
            "{err:?}"
        );
    }

    #[test]
    fn unextractable_binary_is_detected_from_the_first_bytes() {
        let typed = |ct: &str| {
            let mut h = http::HeaderMap::new();
            h.insert("content-type", ct.parse().unwrap());
            h
        };
        let mut exe = b"MZ\x90\x00\x03\x00\x00\x00".to_vec();
        exe.resize(1024, 0);
        let octet = typed("application/octet-stream");
        assert!(is_unextractable_binary(
            &octet,
            "https://example.com/setup.exe",
            &exe
        ));
        assert!(is_unextractable_binary(
            &typed("image/png"),
            "https://example.com/a",
            &exe
        ));
        assert!(is_unextractable_binary(
            &http::HeaderMap::new(),
            "https://example.com/a",
            &exe
        ));
        assert!(!is_unextractable_binary(
            &octet,
            "https://example.com/r",
            b"%PDF-1.7\x00\x00"
        ));
        assert!(!is_unextractable_binary(
            &octet,
            "https://example.com/r.xlsx",
            &exe
        ));
        assert!(!is_unextractable_binary(
            &typed("text/html"),
            "https://example.com/",
            &exe
        ));
        assert!(!is_unextractable_binary(
            &octet,
            "https://example.com/",
            b"<html><body>hi</body></html>"
        ));
        assert_eq!(
            Failure::of_error(&FetchError::Binary("application/octet-stream".into())),
            None
        );
    }

    #[test]
    fn office_formats_without_an_extractor_are_not_exempt_as_xml() {
        let mut h = http::HeaderMap::new();
        h.insert(
            "content-type",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                .parse()
                .unwrap(),
        );
        let mut pptx = b"PK\x03\x04\x14\x00\x06\x00".to_vec();
        pptx.resize(1024, 0);
        assert!(is_unextractable_binary(
            &h,
            "https://example.com/deck",
            &pptx
        ));
    }

    #[test]
    fn declared_media_types_are_binary_without_a_nul_byte() {
        let typed = |ct: &str| {
            let mut h = http::HeaderMap::new();
            h.insert("content-type", ct.parse().unwrap());
            h
        };
        let head = [0xFFu8; 1024];
        for ct in ["image/jpeg", "video/mp4", "audio/mpeg", "font/woff2"] {
            assert!(
                is_unextractable_binary(&typed(ct), "https://example.com/a", &head),
                "{ct}"
            );
        }
        assert!(!is_unextractable_binary(
            &typed("image/svg+xml"),
            "https://example.com/a.svg",
            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"
        ));
    }

    #[test]
    fn binary_response_retains_original_bytes_and_rejects_invalid_pdf() {
        for content_type in ["application/pdf", "application/octet-stream"] {
            let bytes = b"%PDF-1.7\n\xFF\xFE malformed".to_vec();
            let mut response = resp_with_body(bytes.clone());
            response
                .headers
                .insert("content-type", content_type.parse().unwrap());
            let fetched = response_to_result(response, Instant::now()).unwrap();
            assert!(fetched.html.is_empty());
            assert_eq!(fetched.document_bytes.as_deref(), Some(bytes.as_slice()));
            assert!(fetched.extract_with_options(&Default::default()).is_err());
        }
        let fetched =
            response_to_result(resp_with_body(b"<h1>Hello</h1>".to_vec()), Instant::now()).unwrap();
        assert!(fetched.document_bytes.is_none());
        assert_eq!(fetched.html, "<h1>Hello</h1>");
    }

    #[tokio::test]
    async fn smart_request_headers_keep_url_safety_guard() {
        let client = FetchClient::new(FetchConfig::default()).unwrap();
        assert!(matches!(
            client
                .fetch_smart_with_headers("http://127.0.0.1/", &[("Cookie", "fixture=1")])
                .await,
            Err(FetchError::InvalidUrl(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn reused_client_applies_headers_and_counts_each_proxy_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            for (language, cookie) in [("it-IT", "fixture=one"), ("fr-FR", "fixture=two")] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                loop {
                    let mut chunk = [0; 1024];
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    buffer.extend_from_slice(&chunk[..n]);
                    if buffer.ends_with(b"\r\n\r\n") {
                        break;
                    }
                    assert!(buffer.len() < 8192);
                }
                let request = String::from_utf8(buffer).unwrap().to_ascii_lowercase();
                assert!(request.contains(&format!(
                    "accept-language: {}\r\n",
                    language.to_ascii_lowercase()
                )));
                assert!(request.contains(&format!("cookie: {cookie}\r\n")));
                assert_eq!(request.matches("accept-language:").count(), 1);
                assert_eq!(request.matches("cookie:").count(), 1);
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 16\r\nConnection: close\r\n\r\n<p>Fixture</p>  ").await.unwrap();
            }
        });
        let client = FetchClient::new(FetchConfig {
            proxy: Some(proxy),
            headers: HashMap::new(),
            ..Default::default()
        })
        .unwrap();
        let rows = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = rows.clone();
        crate::transfer::observe(
            Some(Arc::new(move |row| sink.lock().unwrap().push(row))),
            async {
                for (language, cookie) in [("it-IT", "fixture=one"), ("fr-FR", "fixture=two")] {
                    let response = client
                        .fetch_smart_with_headers(
                            "http://example.com/headers",
                            &[("Accept-Language", language), ("Cookie", cookie)],
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.html, "<p>Fixture</p>  ");
                }
            },
        )
        .await;
        peer.await.unwrap();
        let rows = rows.lock().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|row| row.complete && row.decoded_bytes == 16 && row.proxy.is_some())
        );
    }

    async fn counting_proxy(
        body: fn(usize) -> &'static str,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body(counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
                let mut buffer = [0; 4096];
                let _ = socket.read(&mut buffer).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (proxy, hits)
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn an_archive_gets_each_response_decoded_with_the_request_headers() {
        use std::io::Write as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let _ = socket.read(&mut buffer).await;
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gz.write_all(b"<p>caf\xe9</p>").unwrap();
            let body = gz.finish().unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=latin1\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
        });
        type Seen = (String, u16, http::HeaderMap, http::HeaderMap, Vec<u8>);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Seen>::new()));
        let sink = seen.clone();
        let client = FetchClient::new(FetchConfig {
            proxy: Some(proxy),
            headers: HashMap::from([("X-Configured".to_string(), "yes".to_string())]),
            archive: Some(crate::warc::Archive(Arc::new(move |exchange| {
                sink.lock().unwrap().push((
                    exchange.url.to_string(),
                    exchange.status,
                    exchange.request_headers.clone(),
                    exchange.headers.clone(),
                    exchange.body.to_vec(),
                ));
            }))),
            ..Default::default()
        })
        .unwrap();
        client
            .fetch_with_headers("http://example.com/archived", &[("X-Request", "also")])
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (url, status, sent, headers, body) = &seen[0];
        assert_eq!(url, "http://example.com/archived");
        assert_eq!(*status, 200);
        assert_eq!(body, b"<p>caf\xe9</p>");
        assert!(headers.get("content-encoding").is_none());
        assert!(headers.get("content-length").is_none());
        assert_eq!(headers["content-type"], "text/html; charset=latin1");
        assert_eq!(sent["x-configured"], "yes");
        assert_eq!(sent["x-request"], "also");
        assert!(sent["user-agent"].to_str().unwrap().contains("Chrome/"));
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn an_archive_gets_every_redirect_hop_and_cookies_stay_on_their_origin() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let wire = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in [
                "HTTP/1.1 301 Moved Permanently\r\nLocation: /b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 302 Found\r\nLocation: http://example.org/c\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 9\r\nConnection: close\r\n\r\n<p>c</p>\n",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                while !buffer.ends_with(b"\r\n\r\n") {
                    let mut chunk = [0; 4096];
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    buffer.extend_from_slice(&chunk[..n]);
                }
                requests.push(String::from_utf8(buffer).unwrap().to_ascii_lowercase());
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        type Hop = (String, u16, http::HeaderMap);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Hop>::new()));
        let sink = seen.clone();
        let client = FetchClient::new(FetchConfig {
            proxy: Some(proxy),
            headers: HashMap::new(),
            archive: Some(crate::warc::Archive(Arc::new(move |exchange| {
                sink.lock().unwrap().push((
                    exchange.url.to_string(),
                    exchange.status,
                    exchange.request_headers.clone(),
                ));
            }))),
            ..Default::default()
        })
        .unwrap();
        let page = client
            .fetch_with_headers("http://example.com/a", &[("Cookie", "session=1")])
            .await
            .unwrap();
        let wire = wire.await.unwrap();
        assert_eq!(page.url, "http://example.org/c");
        assert_eq!(page.html, "<p>c</p>\n");
        let seen = seen.lock().unwrap();
        let hops: Vec<_> = seen
            .iter()
            .map(|(url, status, _)| (url.as_str(), *status))
            .collect();
        assert_eq!(
            hops,
            [
                ("http://example.com/a", 301),
                ("http://example.com/b", 302),
                ("http://example.org/c", 200)
            ]
        );
        assert_eq!(seen[1].2["cookie"], "session=1");
        assert!(seen[2].2.get("cookie").is_none());
        assert_eq!(seen[2].2["referer"], "http://example.com/b");
        assert!(wire[1].contains("cookie: session=1\r\n"));
        assert!(!wire[2].contains("cookie:"), "{}", wire[2]);
        assert!(wire[2].contains("referer: http://example.com/b\r\n"));
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn smart_fetch_follows_a_meta_refresh_with_the_cookies_it_set() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let refresh = "<html><head><meta http-equiv=\"refresh\" content=\"0; URL='/shop?verify=abc'\"></head><body></body></html>";
        let wire = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in [
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: gate=open; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refresh}",
                    refresh.len()
                ),
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 14\r\nConnection: close\r\n\r\n<p>catalog</p>".to_string(),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                while !buffer.ends_with(b"\r\n\r\n") {
                    let mut chunk = [0; 4096];
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    buffer.extend_from_slice(&chunk[..n]);
                }
                requests.push(String::from_utf8(buffer).unwrap().to_ascii_lowercase());
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        let client = FetchClient::new(FetchConfig {
            proxy: Some(proxy),
            headers: HashMap::new(),
            ..Default::default()
        })
        .unwrap();
        let page = client.fetch_smart("http://example.com/shop").await.unwrap();
        let wire = wire.await.unwrap();
        assert_eq!(page.html, "<p>catalog</p>");
        assert!(
            wire[1].starts_with("get http://example.com/shop?verify=abc "),
            "{}",
            wire[1]
        );
        assert!(wire[1].contains("cookie: gate=open\r\n"), "{}", wire[1]);
    }

    #[test]
    fn meta_refresh_only_follows_short_visible_redirects_elsewhere() {
        let base = "https://example.com/a";
        let page = |meta: &str| format!("<html><head>{meta}</head><body></body></html>");
        assert_eq!(
            meta_refresh(
                &page(r#"<meta http-equiv="refresh" content="5; URL='/a?t=1'">"#),
                base
            ),
            Some((
                Duration::from_secs(5),
                "https://example.com/a?t=1".to_string()
            ))
        );
        assert_eq!(
            meta_refresh(
                &page(r#"<META HTTP-EQUIV=Refresh CONTENT="0;url=https://example.org/new">"#),
                base
            ),
            Some((Duration::ZERO, "https://example.org/new".to_string()))
        );
        assert_eq!(
            meta_refresh(
                &page(
                    r#"<noscript><meta http-equiv="refresh" content="0;url=/no-js.html"></noscript>"#
                ),
                base
            ),
            None
        );
        assert_eq!(
            meta_refresh(&page(r#"<meta http-equiv="refresh" content="300">"#), base),
            None
        );
        assert_eq!(
            meta_refresh(
                &page(r#"<meta http-equiv="refresh" content="60;url=/b">"#),
                base
            ),
            None
        );
        assert_eq!(
            meta_refresh(
                &page(r#"<meta http-equiv="refresh" content="0;url=/a">"#),
                base
            ),
            None
        );
        assert_eq!(
            meta_refresh(
                &page(r#"<meta http-equiv="refresh" content="0;url=javascript:alert(1)">"#),
                base
            ),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn too_many_redirects_fail_the_same_way_with_an_archive() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut outcomes = Vec::new();
        for archive in [None, Some(crate::warc::Archive(Arc::new(|_| {})))] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = format!("http://{}", listener.local_addr().unwrap());
            let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = hits.clone();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut buffer = [0; 4096];
                    let _ = socket.read(&mut buffer).await;
                    let reply = format!(
                        "HTTP/1.1 302 Found\r\nLocation: /r{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                }
            });
            let client = FetchClient::new(FetchConfig {
                proxy: Some(proxy),
                max_redirects: 2,
                archive,
                ..Default::default()
            })
            .unwrap();
            let error = client.fetch("http://example.com/start").await.unwrap_err();
            let redirect = matches!(&error, FetchError::Request(e) if e.is_redirect());
            outcomes.push((
                redirect,
                error.to_string().contains("too many redirects"),
                hits.load(std::sync::atomic::Ordering::SeqCst),
            ));
        }
        assert_eq!(outcomes[0], (true, true, 6), "{outcomes:?}");
        assert_eq!(outcomes[1], outcomes[0]);
    }

    fn cached_config(proxy: String, dir: &std::path::Path) -> FetchConfig {
        FetchConfig {
            proxy: Some(proxy),
            cache: Some(dir.into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn a_cached_page_is_fetched_once() {
        let (proxy, hits) =
            counting_proxy(|n| if n == 0 { "<p>one</p>" } else { "<p>two</p>" }).await;
        let dir = tempfile::tempdir().unwrap();
        let first = FetchClient::new(cached_config(proxy.clone(), dir.path())).unwrap();
        assert_eq!(
            first.fetch("http://example.com/c").await.unwrap().html,
            "<p>one</p>"
        );
        let second = FetchClient::new(cached_config(proxy, dir.path())).unwrap();
        assert_eq!(
            second.fetch("http://example.com/c").await.unwrap().html,
            "<p>one</p>"
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            second.fetch("http://example.com/d").await.unwrap().html,
            "<p>two</p>"
        );
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn a_challenge_page_is_never_cached() {
        let challenge = "<html><body>_cf_chl_opt loaded</body></html>";
        assert!(crate::cloud::is_bot_protected(
            challenge,
            &http::HeaderMap::new()
        ));
        let (proxy, hits) = counting_proxy(|n| {
            if n == 0 {
                "<html><body>_cf_chl_opt loaded</body></html>"
            } else {
                "<p>through</p>"
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let first = FetchClient::new(cached_config(proxy.clone(), dir.path())).unwrap();
        assert_eq!(
            first.fetch("http://example.com/c").await.unwrap().html,
            challenge
        );
        let second = FetchClient::new(cached_config(proxy, dir.path())).unwrap();
        assert_eq!(
            second.fetch("http://example.com/c").await.unwrap().html,
            "<p>through</p>"
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn forms_require_a_non_redirecting_client_and_a_public_target() {
        let default = FetchClient::new(FetchConfig::default()).unwrap();
        assert!(
            matches!(default.post_form("https://example.com/", &[]).await,
            Err(FetchError::Build(message)) if message.contains("redirects disabled"))
        );
        let client = FetchClient::new(FetchConfig {
            follow_redirects: false,
            ..Default::default()
        })
        .unwrap();
        assert!(
            client
                .post_form("http://127.0.0.1/", &[("cursor", "test")])
                .await
                .is_err()
        );
    }

    #[test]
    fn redirect_settings_are_part_of_the_cache_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = |follow_redirects| {
            let client = FetchClient::new(FetchConfig {
                follow_redirects,
                cache: Some(dir.path().into()),
                ..Default::default()
            })
            .unwrap();
            client
                .cache
                .as_ref()
                .unwrap()
                .key("https://example.com/", &[])
        };
        assert_ne!(key(true), key(false));
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets"]
    async fn binary_body_shorter_than_the_sniff_window_is_rejected() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            let body = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        });
        let url = format!("http://{addr}/icon");
        let attempt = crate::transfer::Attempt::new(&url, None);
        let response = wreq::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();
        assert!(matches!(
            Response::from_wreq(response, attempt, true).await,
            Err(FetchError::Binary(_))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets"]
    async fn transfer_observer_counts_partial_body_when_stream_fails() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Missing terminator: the body read must fail after these 3 bytes.
        });
        let rows = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = rows.clone();
        let observer: crate::transfer::Observer = Arc::new(move |t| sink.lock().unwrap().push(t));
        crate::transfer::observe(Some(observer), async {
            let url = format!("http://{addr}/");
            let attempt = crate::transfer::Attempt::new(&url, Some("proxy.example:123"));
            let response = wreq::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(&url)
                .send()
                .await
                .unwrap();
            assert!(Response::from_wreq(response, attempt, true).await.is_err());
        })
        .await;
        server.await.unwrap();
        let rows = rows.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].decoded_bytes, 3);
        assert_eq!(rows[0].status, Some(200));
        assert!(!rows[0].complete);
    }

    /// Build a `Response` around a raw body so the decode path can be tested
    /// without a network round trip.
    fn resp_with_body(body: Vec<u8>) -> Response {
        Response {
            status: 200,
            url: "https://example.com/".to_string(),
            version: http::Version::HTTP_11,
            ip: None,
            headers: http::HeaderMap::new(),
            body,
        }
    }

    #[tokio::test]
    async fn batch_stream_yields_every_url_without_buffering_them() {
        use futures_util::StreamExt;

        // All unroutable, so each fails fast — the point here is the stream
        // contract (every input yields exactly one result), not the fetching.
        let urls: Vec<String> = (0..25)
            .map(|i| format!("https://nonexistent-{i}.invalid/"))
            .collect();
        let expected: std::collections::HashSet<String> = urls.iter().cloned().collect();

        let client = Arc::new(FetchClient::new(FetchConfig::default()).expect("build client"));
        let mut seen = std::collections::HashSet::new();
        let mut stream = client.fetch_and_extract_batch_stream(
            urls,
            8,
            webclaw_core::ExtractionOptions::default(),
        );
        while let Some(res) = stream.next().await {
            assert!(
                seen.insert(res.url),
                "each URL must be yielded exactly once"
            );
        }
        assert_eq!(seen, expected, "every input URL must produce a result");
    }

    #[tokio::test]
    async fn batch_stream_survives_zero_concurrency() {
        use futures_util::StreamExt;
        let client = Arc::new(FetchClient::new(FetchConfig::default()).expect("build client"));
        // `buffer_unordered(0)` would stall forever; the API clamps it.
        let mut stream = client.fetch_and_extract_batch_stream(
            vec!["https://nonexistent.invalid/".to_string()],
            0,
            webclaw_core::ExtractionOptions::default(),
        );
        assert!(
            stream.next().await.is_some(),
            "must not deadlock at concurrency 0"
        );
    }

    #[test]
    fn total_timeout_defaults_to_twice_the_per_attempt_timeout() {
        let c = FetchConfig::default();
        assert_eq!(c.timeout, Duration::from_secs(12));
        assert_eq!(c.total_timeout, Some(Duration::from_secs(24)));
    }

    #[tokio::test]
    async fn within_budget_refuses_an_attempt_once_the_budget_is_spent() {
        let client = FetchClient::new(FetchConfig {
            total_timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        })
        .expect("build client");

        // Pretend the call started long ago: the next attempt must not run.
        let started = Instant::now() - Duration::from_secs(5);
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran2 = std::sync::Arc::clone(&ran);
        let res: Result<(), FetchError> = client
            .within_budget(started, "https://example.com", async move {
                ran2.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;

        assert!(
            res.is_err(),
            "an exhausted budget must not start an attempt"
        );
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "the attempt future must never be polled once the budget is gone"
        );
    }

    #[tokio::test]
    async fn within_budget_bounds_a_hanging_attempt() {
        let client = FetchClient::new(FetchConfig {
            total_timeout: Some(Duration::from_millis(80)),
            ..Default::default()
        })
        .expect("build client");

        let began = Instant::now();
        let res: Result<(), FetchError> = client
            .within_budget(Instant::now(), "https://example.com", async {
                // Far longer than the budget.
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            })
            .await;

        assert!(res.is_err());
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "must abort at the budget, not run to completion"
        );
    }

    #[tokio::test]
    async fn within_budget_lets_a_body_that_keeps_arriving_finish() {
        let client = FetchClient::new(FetchConfig {
            timeout: Duration::from_millis(60),
            total_timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        })
        .expect("build client");
        let res: Result<u8, FetchError> = client
            .within_budget(Instant::now(), "https://example.com", async {
                for _ in 0..15 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    note_body_bytes(1024);
                }
                Ok(7)
            })
            .await;
        assert_eq!(res.expect("a steady body must not be cut at the budget"), 7);
    }

    async fn trickle_server(chunks: usize, gap: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let len = chunks * 1000;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {len}\r\n\r\n"
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            for _ in 0..chunks {
                tokio::time::sleep(gap).await;
                if socket.write_all(&[b'a'; 1000]).await.is_err() {
                    return;
                }
            }
        });
        format!("http://127.0.0.1:{port}/")
    }

    #[tokio::test]
    async fn fetch_finishes_a_trickling_body_past_the_total_budget() {
        let proxy = trickle_server(20, Duration::from_millis(30)).await;
        let client = FetchClient::new(FetchConfig {
            proxy: Some(proxy),
            timeout: Duration::from_millis(200),
            total_timeout: Some(Duration::from_millis(250)),
            ..Default::default()
        })
        .unwrap();
        let result = client.fetch("http://93.184.215.14/").await;
        assert_eq!(
            result.expect("a steady body must finish").html.len(),
            20_000
        );
    }

    #[tokio::test]
    async fn within_budget_cuts_a_body_that_stalls() {
        let client = FetchClient::new(FetchConfig {
            timeout: Duration::from_millis(60),
            total_timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        })
        .expect("build client");
        let began = Instant::now();
        let res: Result<u8, FetchError> = client
            .within_budget(Instant::now(), "https://example.com", async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                note_body_bytes(1024);
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(7)
            })
            .await;
        assert!(res.is_err());
        assert!(began.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn no_total_timeout_restores_uncapped_behaviour() {
        let client = FetchClient::new(FetchConfig {
            total_timeout: None,
            ..Default::default()
        })
        .expect("build client");
        let started = Instant::now() - Duration::from_secs(600);
        let res: Result<u8, FetchError> = client
            .within_budget(started, "https://example.com", async { Ok(7) })
            .await;
        assert_eq!(res.expect("should run"), 7);
    }

    fn canned(status: u16, retry_after: Option<&str>) -> FetchResult {
        let mut headers = http::HeaderMap::new();
        if let Some(value) = retry_after {
            headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());
        }
        FetchResult {
            html: String::new(),
            document_bytes: None,
            status,
            url: "https://example.com/".into(),
            headers,
            elapsed: Duration::ZERO,
        }
    }

    fn client_with_budget(total_timeout: Option<Duration>) -> FetchClient {
        FetchClient::new(FetchConfig {
            total_timeout,
            ..Default::default()
        })
        .unwrap()
    }

    async fn run_retries(
        client: &FetchClient,
        mut responses: Vec<Result<FetchResult, FetchError>>,
    ) -> (Result<FetchResult, FetchError>, usize, Duration) {
        responses.reverse();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let responses = std::sync::Mutex::new(responses);
        let began = Instant::now();
        let outcome = client
            .with_retries("https://example.com/", |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let next = responses.lock().unwrap().pop().unwrap();
                async move { next }
            })
            .await;
        (outcome, calls.into_inner(), began.elapsed())
    }

    #[tokio::test]
    async fn waits_for_retry_after_before_the_second_attempt() {
        let client = client_with_budget(Some(Duration::from_secs(24)));
        let (outcome, calls, waited) = run_retries(
            &client,
            vec![Ok(canned(429, Some("2"))), Ok(canned(200, None))],
        )
        .await;
        assert_eq!(outcome.unwrap().status, 200);
        assert_eq!(calls, 2);
        assert!(waited >= Duration::from_secs(2), "waited only {waited:?}");
    }

    #[tokio::test]
    async fn retries_after_the_short_pause_when_retry_after_exceeds_the_budget() {
        let client = client_with_budget(Some(Duration::from_secs(3)));
        let (outcome, calls, waited) = run_retries(
            &client,
            vec![Ok(canned(429, Some("120"))), Ok(canned(200, None))],
        )
        .await;
        assert_eq!(outcome.unwrap().status, 200);
        assert_eq!(calls, 2);
        assert!(waited >= RETRY_PAUSE && waited < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn returns_the_rate_limited_response_when_no_pause_fits_the_budget() {
        let client = client_with_budget(Some(Duration::from_millis(500)));
        let (outcome, calls, waited) =
            run_retries(&client, vec![Ok(canned(429, Some("120")))]).await;
        assert_eq!(outcome.unwrap().status, 429);
        assert_eq!(calls, 1);
        assert!(waited < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn caps_retry_after_when_there_is_no_budget() {
        let client = client_with_budget(None);
        let (outcome, calls, waited) = run_retries(
            &client,
            vec![Ok(canned(503, Some("3600"))), Ok(canned(503, None))],
        )
        .await;
        assert_eq!(outcome.unwrap().status, 503);
        assert_eq!(calls, 2);
        assert!(waited < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn retries_a_transient_error_once_then_gives_up() {
        let client = client_with_budget(Some(Duration::from_secs(24)));
        let (outcome, calls, waited) = run_retries(
            &client,
            vec![
                Err(FetchError::BodyDecode("reset".into())),
                Err(FetchError::BodyDecode("reset again".into())),
            ],
        )
        .await;
        assert!(matches!(outcome, Err(FetchError::BodyDecode(m)) if m == "reset again"));
        assert_eq!(calls, 2);
        assert!(waited >= RETRY_PAUSE);
    }

    fn rotating_client(proxies: usize) -> FetchClient {
        FetchClient::new(FetchConfig {
            proxy_pool: (1..=proxies)
                .map(|port| format!("http://127.0.0.1:{port}"))
                .collect(),
            ..Default::default()
        })
        .unwrap()
    }

    async fn run_rotating(
        client: &FetchClient,
        mut responses: Vec<Result<FetchResult, FetchError>>,
    ) -> (
        Result<FetchResult, FetchError>,
        Vec<Option<usize>>,
        Duration,
    ) {
        responses.reverse();
        let picks = std::sync::Mutex::new(Vec::new());
        let responses = std::sync::Mutex::new(responses);
        let began = Instant::now();
        let outcome = client
            .with_retries("https://example.com/", |pick| {
                picks.lock().unwrap().push(pick);
                let next = responses.lock().unwrap().pop().unwrap();
                async move { next }
            })
            .await;
        (outcome, picks.into_inner().unwrap(), began.elapsed())
    }

    #[tokio::test]
    async fn a_proxy_pool_retries_a_403_through_three_different_proxies() {
        let client = rotating_client(5);
        let (outcome, picks, waited) = run_rotating(
            &client,
            vec![
                Ok(canned(403, None)),
                Ok(canned(429, Some("30"))),
                Ok(canned(200, None)),
            ],
        )
        .await;
        assert_eq!(outcome.unwrap().status, 200);
        assert_eq!(picks.len(), 3);
        let mut distinct: Vec<_> = picks.iter().map(|p| p.unwrap()).collect();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 3, "{picks:?}");
        assert!(
            waited < RETRY_PAUSE,
            "a new exit should not wait: {waited:?}"
        );
    }

    #[tokio::test]
    async fn a_proxy_pool_keeps_one_exit_for_every_hop_of_a_reddit_page() {
        const SHELL: &str = r#"<script>(async e=>e+e)("ab12");</script><form action="/r/rust/"><input name="solution"/><input name="jsc_token" value="t1"/></form>"#;
        const BLOCK: &str = "<title>Reddit - Prove your humanity</title>";
        const PAGE: &str = "<shreddit-post></shreddit-post>";
        let hops = std::sync::Mutex::new(Vec::new());
        let client = rotating_client(5);
        let resp = client
            .fetch_reddit("https://www.reddit.com/r/rust/", |at, exit| {
                let mut hops = hops.lock().unwrap();
                let first = *hops.first().unwrap_or(&exit);
                hops.push(exit);
                let (status, html) = match at {
                    at if at.contains(".rss") => (429, ""),
                    _ if exit == first => (200, BLOCK),
                    at if at.contains("jsc_token") => (200, PAGE),
                    _ => (200, SHELL),
                };
                let reply = FetchResult {
                    html: html.into(),
                    ..canned(status, None)
                };
                async move { Ok(reply) }
            })
            .await
            .unwrap();
        assert_eq!((resp.status, resp.html.as_str()), (200, PAGE));
        let hops = hops.into_inner().unwrap();
        assert_eq!(hops.len(), 6, "{hops:?}");
        assert!(hops[0].is_some() && hops[3].is_some());
        assert!(hops[..3].iter().all(|exit| *exit == hops[0]), "{hops:?}");
        assert!(hops[3..].iter().all(|exit| *exit == hops[3]), "{hops:?}");
        assert_ne!(hops[0], hops[3]);
    }

    #[tokio::test]
    async fn a_proxy_pool_gives_up_after_three_attempts_and_returns_the_last_answer() {
        let client = rotating_client(5);
        let (outcome, picks, _) = run_rotating(
            &client,
            vec![
                Err(FetchError::BodyDecode("reset".into())),
                Ok(canned(502, None)),
                Ok(canned(403, None)),
            ],
        )
        .await;
        assert_eq!(outcome.unwrap().status, 403);
        assert_eq!(picks.len(), 3);
    }

    #[tokio::test]
    async fn a_two_proxy_pool_reuses_a_proxy_only_after_trying_both() {
        let client = rotating_client(2);
        let (_, picks, _) = run_rotating(
            &client,
            vec![
                Ok(canned(503, None)),
                Ok(canned(503, None)),
                Ok(canned(503, None)),
            ],
        )
        .await;
        assert_eq!(picks.len(), 3);
        assert_ne!(picks[0], picks[1]);
    }

    #[tokio::test]
    async fn a_single_exit_keeps_a_403_because_the_same_address_would_get_it_again() {
        let client = client_with_budget(Some(Duration::from_secs(24)));
        let (outcome, calls, _) = run_retries(&client, vec![Ok(canned(403, None))]).await;
        assert_eq!(outcome.unwrap().status, 403);
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn a_proxy_pool_does_not_retry_a_final_status() {
        let client = rotating_client(5);
        let (outcome, picks, _) = run_rotating(&client, vec![Ok(canned(404, None))]).await;
        assert_eq!(outcome.unwrap().status, 404);
        assert_eq!(picks.len(), 1);
    }

    #[tokio::test]
    async fn does_not_retry_a_final_status() {
        let client = client_with_budget(Some(Duration::from_secs(24)));
        let (outcome, calls, _) = run_retries(&client, vec![Ok(canned(404, None))]).await;
        assert_eq!(outcome.unwrap().status, 404);
        assert_eq!(calls, 1);
    }

    #[test]
    fn parses_retry_after_seconds_only() {
        let parse = |v: &str| retry_after(&canned(429, Some(v)).headers);
        assert_eq!(parse("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse(" 7 "), Some(Duration::from_secs(7)));
        assert_eq!(parse("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse("soon"), None);
        assert_eq!(retry_after(&http::HeaderMap::new()), None);
    }

    #[test]
    fn into_text_matches_lossy_decoding_byte_for_byte() {
        // `into_text` swapped `from_utf8_lossy(..).into_owned()` for a
        // consuming `String::from_utf8`. The valid case must be identical and
        // the INVALID case must still produce the same replacement characters
        // in the same positions — that is the whole hazard of the change.
        let mut cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"plain ascii".to_vec(),
            "héllo wörld — em dash".as_bytes().to_vec(),
            "日本語のテキスト".as_bytes().to_vec(),
            b"\xEF\xBB\xBFleading BOM".to_vec(),
            b"truncated 2-byte: \xC3".to_vec(),
            b"truncated 3-byte: \xE2\x82".to_vec(),
            b"truncated 4-byte: \xF0\x9F\x98".to_vec(),
            b"lone surrogate: \xED\xA0\x80".to_vec(),
            b"overlong NUL: \xC0\x80".to_vec(),
            b"beyond U+10FFFF: \xF5\x80\x80\x80".to_vec(),
            b"windows-1252 quotes: \x93hi\x94".to_vec(),
            vec![0xFF, 0xFE, 0xFD],
        ];
        // A bad byte at several offsets, including around common buffer edges.
        for off in [0usize, 1, 4095, 4096, 4097, 65535] {
            let mut v = vec![b'a'; 70_000];
            v[off] = 0xFF;
            cases.push(v);
        }

        for body in cases {
            let expected = String::from_utf8_lossy(&body).into_owned();
            let got = resp_with_body(body.clone()).into_text();
            assert_eq!(
                got,
                expected,
                "decode diverged for body prefix {:?}",
                &body[..body.len().min(24)]
            );
        }
    }

    #[test]
    fn into_text_decodes_the_declared_charset_when_the_body_is_not_utf8() {
        let with_type = |content_type: &str, body: Vec<u8>| {
            let mut resp = resp_with_body(body);
            resp.headers
                .insert("content-type", content_type.parse().unwrap());
            resp.into_text()
        };
        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode("<p>Akihabara (秋葉原)</p>");
        assert_eq!(
            with_type("text/html;charset=shift-jis", sjis.to_vec()),
            "<p>Akihabara (秋葉原)</p>"
        );

        let latin = b"<html><head><meta charset=\"windows-1252\"></head><p>caf\xe9 \x93hi\x94</p>";
        assert_eq!(
            resp_with_body(latin.to_vec()).into_text(),
            "<html><head><meta charset=\"windows-1252\"></head><p>café “hi”</p>"
        );
        let http_equiv = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=ISO-8859-1\"><p>Z\xfcrich</p>";
        assert!(
            resp_with_body(http_equiv.to_vec())
                .into_text()
                .ends_with("<p>Zürich</p>")
        );

        assert_eq!(
            with_type("text/html; charset=iso-8859-1", "café".as_bytes().to_vec()),
            "café"
        );
        assert_eq!(
            with_type("text/html; charset=utf-8", b"bad \xff byte".to_vec()),
            "bad \u{fffd} byte"
        );
    }

    #[test]
    fn into_text_reuses_the_buffer_for_valid_utf8() {
        // The point of the change: no second allocation, no copy. Proven by
        // the String landing on the same address the Vec occupied.
        let body = "a reasonably sized valid utf-8 body".repeat(4096);
        let bytes = body.into_bytes();
        let ptr = bytes.as_ptr();
        let text = resp_with_body(bytes).into_text();
        assert_eq!(text.as_ptr(), ptr, "valid UTF-8 must not be re-allocated");
    }

    #[test]
    fn into_body_still_returns_the_bytes_unchanged() {
        let raw = vec![0x1f, 0x8b, 0x08, 0x00, 0xff, 0xfe];
        assert_eq!(resp_with_body(raw.clone()).into_body().as_ref(), &raw[..]);
    }

    #[test]
    fn test_batch_result_struct() {
        let ok = BatchResult {
            url: "https://example.com".to_string(),
            result: Ok(FetchResult {
                document_bytes: None,
                html: "<html></html>".to_string(),
                status: 200,
                url: "https://example.com".to_string(),
                headers: http::HeaderMap::new(),
                elapsed: Duration::from_millis(42),
            }),
        };
        assert_eq!(ok.url, "https://example.com");
        assert!(ok.result.is_ok());
        assert_eq!(ok.result.unwrap().status, 200);

        let err = BatchResult {
            url: "https://bad.example".to_string(),
            result: Err(FetchError::InvalidUrl("bad url".into())),
        };
        assert!(err.result.is_err());
    }

    #[test]
    fn body_ceiling_allows_under_cap() {
        assert!(check_body_ceiling(0, 1024).is_ok());
        assert!(check_body_ceiling(MAX_BODY_BYTES as usize - 1, 1).is_ok());
    }

    #[test]
    fn body_ceiling_rejects_at_and_over_cap() {
        // Exactly at the cap is allowed; one byte over is rejected.
        assert!(check_body_ceiling(MAX_BODY_BYTES as usize, 1).is_err());
        // A small buffer plus a huge inflated chunk (decompression bomb)
        // is caught on the very first oversized chunk.
        let err = check_body_ceiling(16, 64 * 1024 * 1024).unwrap_err();
        assert!(matches!(err, FetchError::BodyDecode(_)));
    }

    #[test]
    fn body_ceiling_saturates_on_overflow() {
        // usize::MAX chunk must not wrap the running sum to a small value.
        assert!(check_body_ceiling(usize::MAX, usize::MAX).is_err());
    }

    #[test]
    fn test_batch_extract_result_struct() {
        let err = BatchExtractResult {
            url: "https://example.com".to_string(),
            result: Err(FetchError::BodyDecode("timeout".into())),
        };
        assert_eq!(err.url, "https://example.com");
        assert!(err.result.is_err());
    }

    #[tokio::test]
    async fn test_batch_preserves_order() {
        let handles: Vec<tokio::task::JoinHandle<(usize, String)>> = vec![
            tokio::spawn(async { (2, "c".to_string()) }),
            tokio::spawn(async { (0, "a".to_string()) }),
            tokio::spawn(async { (1, "b".to_string()) }),
        ];

        let results = collect_ordered(handles, 3).await;
        assert_eq!(results, vec!["a", "b", "c"]);
    }

    #[tokio::test]
    async fn test_collect_ordered_handles_gaps() {
        let handles: Vec<tokio::task::JoinHandle<(usize, String)>> = vec![
            tokio::spawn(async { (0, "first".to_string()) }),
            tokio::spawn(async { (2, "third".to_string()) }),
        ];

        let results = collect_ordered(handles, 3).await;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], "first");
        assert_eq!(results[1], "third");
    }

    #[test]
    fn test_is_pdf_content_type() {
        let mut headers = http::HeaderMap::new();
        headers.insert("content-type", "application/pdf".parse().unwrap());
        assert!(is_pdf_content_type(&headers));

        headers.insert(
            "content-type",
            "application/pdf; charset=utf-8".parse().unwrap(),
        );
        assert!(is_pdf_content_type(&headers));

        headers.insert("content-type", "Application/PDF".parse().unwrap());
        assert!(is_pdf_content_type(&headers));

        headers.insert("content-type", "text/html".parse().unwrap());
        assert!(!is_pdf_content_type(&headers));

        let empty = http::HeaderMap::new();
        assert!(!is_pdf_content_type(&empty));
    }

    #[test]
    fn test_pdf_to_extraction_result() {
        let pdf = webclaw_pdf::PdfResult {
            text: "Hello from PDF.".into(),
            page_count: 2,
            metadata: webclaw_pdf::PdfMetadata {
                title: Some("My Doc".into()),
                author: Some("Author".into()),
                subject: Some("Testing".into()),
                creator: None,
            },
        };

        let result = pdf_to_extraction_result(&pdf, "https://example.com/doc.pdf");

        assert_eq!(result.metadata.title.as_deref(), Some("My Doc"));
        assert_eq!(result.metadata.author.as_deref(), Some("Author"));
        assert_eq!(result.metadata.description.as_deref(), Some("Testing"));
        assert_eq!(
            result.metadata.url.as_deref(),
            Some("https://example.com/doc.pdf")
        );
        assert!(result.content.markdown.contains("# My Doc"));
        assert!(result.content.markdown.contains("Hello from PDF."));
        assert_eq!(result.content.plain_text, "Hello from PDF.");
        assert!(result.content.links.is_empty());
        assert!(result.domain_data.is_none());
        assert!(result.metadata.word_count > 0);
    }

    #[test]
    fn test_static_pool_no_proxy() {
        let config = FetchConfig::default();
        let client = FetchClient::new(config).unwrap();
        assert_eq!(client.proxy_pool_size(), 0);
    }

    #[test]
    fn test_rotating_pool_prebuilds_clients() {
        let config = FetchConfig {
            proxy_pool: vec![
                "http://proxy1:8080".into(),
                "http://proxy2:8080".into(),
                "http://proxy3:8080".into(),
            ],
            ..Default::default()
        };
        let client = FetchClient::new(config).unwrap();
        assert_eq!(client.proxy_pool_size(), 3);
    }

    #[test]
    fn test_pick_for_host_deterministic() {
        let config = FetchConfig {
            browser: BrowserProfile::Random,
            ..Default::default()
        };
        let client = FetchClient::new(config).unwrap();

        let clients = match &client.pool {
            ClientPool::Static { clients, .. } => clients,
            ClientPool::Rotating { clients } => clients,
        };

        let a1 = pick_for_host(clients, "example.com") as *const _;
        let a2 = pick_for_host(clients, "example.com") as *const _;
        let a3 = pick_for_host(clients, "example.com") as *const _;
        assert_eq!(a1, a2);
        assert_eq!(a2, a3);
    }

    #[test]
    fn test_pick_for_host_distributes() {
        let config = FetchConfig {
            proxy_pool: (0..10).map(|i| format!("http://proxy{i}:8080")).collect(),
            ..Default::default()
        };
        let client = FetchClient::new(config).unwrap();

        let clients = match &client.pool {
            ClientPool::Static { clients, .. } | ClientPool::Rotating { clients } => clients,
        };

        let hosts = [
            "example.com",
            "google.com",
            "github.com",
            "rust-lang.org",
            "crates.io",
        ];

        let indices: Vec<usize> = hosts
            .iter()
            .map(|h| {
                let ptr = pick_for_host(clients, h) as *const _;
                clients.iter().position(|c| std::ptr::eq(c, ptr)).unwrap()
            })
            .collect();

        let unique: std::collections::HashSet<_> = indices.iter().collect();
        assert!(
            unique.len() >= 2,
            "expected host distribution across clients, got indices: {indices:?}"
        );
    }

    #[test]
    fn test_extract_host() {
        assert_eq!(extract_host("https://example.com/path"), "example.com");
        assert_eq!(
            extract_host("https://sub.example.com:8080/foo"),
            "sub.example.com"
        );
        assert_eq!(extract_host("not-a-url"), "");
    }

    #[test]
    fn test_default_config_has_empty_proxy_pool() {
        let config = FetchConfig::default();
        assert!(config.proxy_pool.is_empty());
        assert!(config.proxy.is_none());
    }
}

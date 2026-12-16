//! HTTP response buffering, decompression-bomb capping, encoding detection, and retry/refresh helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tracing::debug;

use super::FetchResult;
use super::extract::{SNIFF_BYTES, is_pdf_content_type, reject_unextractable_binary};
use crate::error::FetchError;

/// Buffered response that owns its body. Provides the same sync API
/// that webclaw-http::Response used to provide.
pub(super) struct Response {
    pub(super) status: u16,
    pub(super) url: String,
    pub(super) version: http::Version,
    pub(super) ip: Option<std::net::IpAddr>,
    pub(super) headers: http::HeaderMap,
    pub(super) body: Vec<u8>,
}

pub(super) fn declared_encoding(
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

pub(super) fn charset_label(text: &str) -> Option<String> {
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
pub(super) const MAX_BODY_BYTES: u64 = 50 * 1024 * 1024;

/// Longest a fetch may run while its body is still arriving.
pub const STREAMING_BODY_CAP: Duration = Duration::from_secs(60);

tokio::task_local! { pub(super) static BODY_BYTES: Arc<AtomicU64>; }

pub(super) fn note_body_bytes(len: usize) {
    let _ = BODY_BYTES.try_with(|bytes| bytes.fetch_add(len as u64, Ordering::Relaxed));
}

/// Running decompression-bomb guard: reject as soon as the bytes already
/// buffered plus the next decompressed chunk would cross [`MAX_BODY_BYTES`].
/// Saturating arithmetic so a huge chunk length can't wrap the sum.
pub(super) fn check_body_ceiling(buffered: usize, next_chunk: usize) -> Result<(), FetchError> {
    let total = (buffered as u64).saturating_add(next_chunk as u64);
    if total > MAX_BODY_BYTES {
        return Err(FetchError::BodyDecode(format!(
            "response body exceeds cap {MAX_BODY_BYTES} bytes (decompressed)"
        )));
    }
    Ok(())
}

/// Read a `wreq::Response` body into memory while enforcing a hard byte cap
/// across decompressed chunks.
pub(crate) async fn read_wreq_body_capped(
    resp: wreq::Response,
    max_bytes: u64,
) -> Result<Vec<u8>, FetchError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(FetchError::BodyDecode(format!(
            "response body {len} bytes exceeds cap {max_bytes}"
        )));
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| FetchError::BodyDecode(format!("response read error: {e}")))?;
        let total = (buf.len() as u64).saturating_add(chunk.len() as u64);
        if total > max_bytes {
            return Err(FetchError::BodyDecode(format!(
                "response body exceeds cap {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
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
    pub(super) async fn from_wreq(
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

    pub(super) fn status(&self) -> u16 {
        self.status
    }
    pub(super) fn url(&self) -> &str {
        &self.url
    }
    pub(super) fn headers(&self) -> &http::HeaderMap {
        &self.headers
    }
    pub(super) fn body(&self) -> &[u8] {
        &self.body
    }

    pub(super) fn into_text(self) -> String {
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
    pub(super) fn into_body(self) -> bytes::Bytes {
        // `Bytes::from(Vec<u8>)` adopts the allocation; still no copy.
        bytes::Bytes::from(self.body)
    }
}

pub(super) fn response_to_result(
    response: Response,
    start: Instant,
) -> Result<FetchResult, FetchError> {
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

pub(super) const MAX_ATTEMPTS: usize = 2;
pub(super) const MAX_REFRESH_DELAY: Duration = Duration::from_secs(10);
pub(super) const MAX_REFRESH_PAGE_BYTES: usize = 64 * 1024;

pub(super) fn meta_refresh(html: &str, base: &str) -> Option<(Duration, String)> {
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

pub(super) const RETRY_PAUSE: Duration = Duration::from_secs(1);
pub(super) const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

// ponytail: delta-seconds only; the HTTP-date form falls back to RETRY_PAUSE. Parse it if a target needs it.
pub(super) fn retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    let value = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse().ok().map(Duration::from_secs)
}

/// Status codes worth retrying: server errors + rate limiting.
pub(super) fn is_retryable_status(status: u16) -> bool {
    status == 429
        || status == 502
        || status == 503
        || status == 504
        || status == 520
        || status == 521
        || status == 522
        || status == 523
        || status == 524
}

/// Errors worth retrying: network/connection failures (not client errors).
pub(super) fn is_retryable_error(err: &FetchError) -> bool {
    matches!(err, FetchError::Request(_) | FetchError::BodyDecode(_))
}

/// Same as `is_challenge_response`, operating on a body string directly
/// so callers holding a `FetchResult` can reuse the heuristic.
pub(super) fn is_challenge_html(html: &str) -> bool {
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

pub mod anthropic;
pub mod atlascloud;
pub mod gemini;
pub mod ollama;
pub mod openai;
pub mod orcarouter;

use std::sync::LazyLock;
use std::time::Duration;

use crate::error::LlmError;

/// Shared `reqwest::Client` (Arc-backed connection pool) reused across all LLM
/// providers so constructing a `ProviderChain` does not spin up four separate
/// TLS/HTTP connection pools.
pub(crate) fn shared_http_client() -> reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    });
    CLIENT.clone()
}

/// Load an API key from an explicit override or an environment variable.
/// Returns `None` if neither is set or the value is empty.
pub(crate) fn load_api_key(override_key: Option<String>, env_var: &str) -> Option<String> {
    let key = override_key.or_else(|| std::env::var(env_var).ok())?;
    if key.is_empty() { None } else { Some(key) }
}

/// Maximum bytes we'll pull from an LLM provider response. 5 MB is already
/// ~5× the largest real payload any of these providers emits for normal
/// completions; anything bigger is either a streaming bug on their end or
/// an adversarial response aimed at exhausting our memory.
pub(crate) const MAX_RESPONSE_BYTES: u64 = 5 * 1024 * 1024;

pub(crate) async fn response_json_capped(
    mut resp: reqwest::Response,
) -> Result<serde_json::Value, LlmError> {
    if let Some(len) = resp.content_length()
        && len > MAX_RESPONSE_BYTES
    {
        return Err(LlmError::ProviderError(format!(
            "response body {len} bytes exceeds cap {MAX_RESPONSE_BYTES}"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if (bytes.len() + chunk.len()) as u64 > MAX_RESPONSE_BYTES {
            return Err(LlmError::ProviderError(format!(
                "response body exceeds cap {MAX_RESPONSE_BYTES}"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|e| LlmError::InvalidJson(format!("response body: {e}")))
}

pub(crate) async fn error_snippet(mut resp: reqwest::Response) -> String {
    const MAX_SNIPPET_BYTES: usize = 4096;
    let mut bytes = Vec::new();
    while bytes.len() < MAX_SNIPPET_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_SNIPPET_BYTES - bytes.len();
                bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&bytes).chars().take(500).collect()
}

/// Cap an untrusted payload snippet included in error messages so huge
/// malformed responses never bloat errors or logs.
pub(crate) fn truncate_for_error(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn endless_body_stops_at_the_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            let chunk = format!("10000\r\n{}\r\n", " ".repeat(0x10000));
            while sock.write_all(chunk.as_bytes()).await.is_ok() {}
        });
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            response_json_capped(resp),
        )
        .await
        .expect("reader must stop at the cap instead of waiting for the end");
        assert!(matches!(result, Err(LlmError::ProviderError(m)) if m.contains("exceeds cap")));
    }

    #[test]
    fn override_key_takes_precedence() {
        assert_eq!(
            load_api_key(Some("explicit".into()), "NONEXISTENT_VAR"),
            Some("explicit".into())
        );
    }

    #[test]
    fn empty_override_returns_none() {
        assert_eq!(load_api_key(Some(String::new()), "NONEXISTENT_VAR"), None);
    }

    #[test]
    fn none_override_with_no_env_returns_none() {
        assert_eq!(
            load_api_key(None, "WEBCLAW_TEST_NONEXISTENT_KEY_12345"),
            None
        );
    }
}

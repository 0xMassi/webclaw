//! CDP network response capture, quiet-wait detection, and credential redaction.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::network::{
    EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent, EventResponseReceived,
    GetResponseBodyParams, ResourceType,
};
use futures_util::{FutureExt, StreamExt};

use super::percent_decode;
use super::ssrf::private_address;

/// A response a rendered page received, as [`Renderer::capture`] keeps it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct NetworkResponse {
    /// The response's URL, after redirects.
    pub url: String,
    pub method: String,
    pub status: u16,
    /// The browser's resource type in lowercase, such as `xhr`, `fetch` or `script`.
    pub resource_type: String,
    pub mime_type: String,
    /// The headers the page set on the request. Cookies are added by the
    /// browser afterwards and are never here; headers that carry credentials
    /// are left out unless the capture asked for them.
    pub request_headers: std::collections::BTreeMap<String, String>,
    /// The body of a text response (JSON, HTML, JavaScript, XML, plain text),
    /// cut to the capture's size limits. `None` for binary responses and for
    /// bodies the browser no longer holds.
    pub body: Option<String>,
    /// Whether the size limits cut `body` short.
    pub truncated: bool,
}

/// Which of a rendered page's network responses to keep.
///
/// At most 100 responses are kept. Each body is cut to 1 MB and all bodies
/// together to 5 MB, unless [`NetworkCapture::limit_bytes`] sets other limits.
#[derive(Debug, Clone)]
pub struct NetworkCapture {
    pattern: Option<regex::Regex>,
    types: Vec<String>,
    credentials: bool,
    max_body: usize,
    max_total: usize,
}

pub(super) const RESOURCE_TYPES: &[&str] = &[
    "xhr",
    "fetch",
    "document",
    "script",
    "stylesheet",
    "image",
    "font",
    "media",
    "texttrack",
    "eventsource",
    "websocket",
    "manifest",
    "prefetch",
    "preflight",
    "ping",
    "signedexchange",
    "cspviolationreport",
    "fedcm",
    "other",
];
pub(super) const MAX_RESPONSES: usize = 100;
pub(super) const QUIET: Duration = Duration::from_secs(1);
pub(super) const MAX_BODY_BYTES: usize = 1_000_000;
pub(super) const MAX_TOTAL_BYTES: usize = 5_000_000;

impl NetworkCapture {
    /// Keep the responses whose URL matches the regular expression `pattern`
    /// (every URL when it is `None` or empty) and whose resource type is in
    /// the comma list `types` (`xhr,fetch` when `None`, `all` for every type).
    /// Without `credentials`, request headers whose name looks like a
    /// credential, such as `Authorization` or `X-Api-Key`, are left out and
    /// URL query parameters named that way read `REDACTED`.
    pub fn new(
        pattern: Option<&str>,
        types: Option<&str>,
        credentials: bool,
    ) -> Result<Self, String> {
        let pattern = pattern
            .filter(|p| !p.is_empty())
            .map(|p| regex::RegexBuilder::new(p).size_limit(1 << 20).build())
            .transpose()
            .map_err(|e| format!("invalid capture pattern: {e}"))?;
        let mut types: Vec<String> = types
            .unwrap_or("xhr,fetch")
            .split(',')
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if types.is_empty() {
            return Err(format!(
                "no resource types to capture: use all or a comma list of {}",
                RESOURCE_TYPES.join(", ")
            ));
        }
        if let Some(unknown) = types
            .iter()
            .find(|t| *t != "all" && !RESOURCE_TYPES.contains(&t.as_str()))
        {
            return Err(format!(
                "unknown resource type \"{unknown}\": use all or a comma list of {}",
                RESOURCE_TYPES.join(", ")
            ));
        }
        if types.iter().any(|t| t == "all") {
            types.clear();
        }
        Ok(Self {
            pattern,
            types,
            credentials,
            max_body: MAX_BODY_BYTES,
            max_total: MAX_TOTAL_BYTES,
        })
    }

    /// Cut each body to `body` bytes and all bodies together to `total`
    /// bytes, for output that has to fit in a smaller space, such as a
    /// model's context.
    pub fn limit_bytes(mut self, body: usize, total: usize) -> Self {
        self.max_body = body;
        self.max_total = total;
        self
    }

    pub(super) fn cut(&self, bodies: Vec<Option<String>>) -> Vec<(Option<String>, bool)> {
        let mut budget = self.max_total;
        bodies
            .into_iter()
            .map(|body| {
                let limit = self.max_body.min(budget);
                let truncated = body.as_ref().is_some_and(|text| text.len() > limit);
                let body = body.map(|mut text| {
                    text.truncate(char_floor(&text, limit));
                    text
                });
                budget -= body.as_ref().map_or(0, String::len);
                (body, truncated)
            })
            .collect()
    }

    pub(super) fn wants(&self, kind: &ResourceType, url: &str) -> bool {
        (self.types.is_empty()
            || self
                .types
                .iter()
                .any(|t| t.eq_ignore_ascii_case(kind.as_ref())))
            && self.pattern.as_ref().is_none_or(|p| p.is_match(url))
    }

    pub(super) fn keeps(&self, event: &EventResponseReceived, check_addresses: bool) -> bool {
        self.wants(&event.r#type, &event.response.url)
            && !(check_addresses && private_address(&event.response).is_some())
    }

    pub(super) async fn collect(
        &self,
        page: &chromiumoxide::Page,
        mut sent: impl futures_util::Stream<Item = Arc<EventRequestWillBeSent>> + Unpin,
        mut received: impl futures_util::Stream<Item = Arc<EventResponseReceived>> + Unpin,
        check_addresses: bool,
    ) -> Vec<NetworkResponse> {
        let (requests, kept) = tokio::task::unconstrained(async {
            let mut requests = HashMap::new();
            while let Some(Some(event)) = sent.next().now_or_never() {
                requests.insert(event.request_id.clone(), event);
            }
            let mut kept = Vec::new();
            while let Some(Some(event)) = received.next().now_or_never() {
                if kept.len() < MAX_RESPONSES && self.keeps(&event, check_addresses) {
                    kept.push(event);
                }
            }
            (requests, kept)
        })
        .await;
        let bodies =
            futures_util::future::join_all(kept.iter().map(|event| response_body(page, event)))
                .await;
        kept.iter()
            .zip(self.cut(bodies))
            .map(|(event, (body, truncated))| {
                let request = requests.get(&event.request_id).map(|sent| &sent.request);
                NetworkResponse {
                    url: if self.credentials {
                        event.response.url.clone()
                    } else {
                        redact_query(&event.response.url)
                    },
                    method: request.map(|r| r.method.clone()).unwrap_or_default(),
                    status: u16::try_from(event.response.status).unwrap_or_default(),
                    resource_type: event.r#type.as_ref().to_ascii_lowercase(),
                    mime_type: event.response.mime_type.clone(),
                    request_headers: request
                        .map(|r| self.headers(r.headers.inner()))
                        .unwrap_or_default(),
                    body,
                    truncated,
                }
            })
            .collect()
    }

    pub(super) fn headers(
        &self,
        sent: &serde_json::Value,
    ) -> std::collections::BTreeMap<String, String> {
        sent.as_object()
            .into_iter()
            .flatten()
            .filter(|(name, _)| self.credentials || !is_credential(name))
            .filter_map(|(name, value)| {
                let value = value.as_str()?;
                let value = if !self.credentials && name.eq_ignore_ascii_case("referer") {
                    redact_query(value)
                } else {
                    value.to_string()
                };
                Some((name.clone(), value))
            })
            .collect()
    }
}

pub(super) async fn response_body(
    page: &chromiumoxide::Page,
    event: &EventResponseReceived,
) -> Option<String> {
    let mime = event.response.mime_type.to_ascii_lowercase();
    if ["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|kind| mime.starts_with(kind))
    {
        return None;
    }
    let body = page
        .execute(GetResponseBodyParams::new(event.request_id.clone()))
        .await
        .ok()?
        .result;
    (!body.base64_encoded).then_some(body.body)
}

pub(super) async fn network_quiet(
    capture: &NetworkCapture,
    mut sent: impl futures_util::Stream<Item = Arc<EventRequestWillBeSent>> + Unpin,
    finished: impl futures_util::Stream<Item = Arc<EventLoadingFinished>> + Unpin,
    failed: impl futures_util::Stream<Item = Arc<EventLoadingFailed>> + Unpin,
) {
    let mut done = futures_util::stream::select(
        finished.map(|event| event.request_id.clone()),
        failed.map(|event| event.request_id.clone()),
    );
    let mut in_flight = std::collections::HashSet::new();
    let quiet = tokio::time::sleep(QUIET);
    tokio::pin!(quiet);
    loop {
        tokio::select! {
            biased;
            Some(event) = sent.next() => {
                let kept = event
                    .r#type
                    .as_ref()
                    .is_some_and(|kind| capture.wants(kind, &event.request.url));
                if kept && in_flight.insert(event.request_id.clone()) {
                    quiet.as_mut().reset(tokio::time::Instant::now() + QUIET);
                }
            }
            Some(id) = done.next() => {
                if in_flight.remove(&id) {
                    quiet.as_mut().reset(tokio::time::Instant::now() + QUIET);
                }
            }
            _ = &mut quiet, if in_flight.is_empty() => return,
            else => return,
        }
    }
}

pub(super) fn is_credential(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "access",
        "apikey",
        "appcheck",
        "auth",
        "authorization",
        "bearer",
        "cookie",
        "credential",
        "credentials",
        "csrf",
        "jwt",
        "key",
        "passwd",
        "password",
        "secret",
        "session",
        "sessionid",
        "sig",
        "signature",
        "token",
        "xsrf",
    ];
    let name = name.to_ascii_lowercase();
    if name == "x-client-data" {
        return true;
    }
    if name.starts_with("access-control-") {
        return false;
    }
    name.split(['-', '_', '.']).any(|word| {
        WORDS.contains(&word)
            || ["token", "secret", "password", "apikey"]
                .iter()
                .any(|end| word.ends_with(end))
    })
}

pub(super) fn redact_query(url: &str) -> String {
    let (rest, fragment) = match url.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (url, None),
    };
    let (base, query) = match rest.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (rest, None),
    };
    let mut out = base.to_string();
    if let Some(query) = query {
        out.push('?');
        out.push_str(&redact_pairs(query));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(&redact_pairs(fragment));
    }
    out
}

pub(super) fn redact_pairs(pairs: &str) -> String {
    pairs
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, _)) if is_credential(&percent_decode(name)) => format!("{name}=REDACTED"),
            _ => pair.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

pub(super) fn char_floor(text: &str, at: usize) -> usize {
    (0..=at.min(text.len()))
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_capture_rejects_oversized_regex_dfa() {
        let err = NetworkCapture::new(Some("a{10000000}"), None, false).unwrap_err();
        assert!(err.contains("invalid capture pattern"), "{err}");
    }
}

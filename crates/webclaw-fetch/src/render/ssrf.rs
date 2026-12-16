//! Browser-level SSRF guards, non-HTTP URL blocking, and cookie/origin matching.

use std::sync::Arc;

use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EventRequestPaused, FailRequestParams,
};
use chromiumoxide::cdp::browser_protocol::network::{
    BlockPattern, ErrorReason, SetBlockedUrLsParams,
};
use futures_util::StreamExt;
use url::Url;

pub(super) async fn keep_public(
    browser: std::sync::Weak<Browser>,
    paused: impl futures_util::Stream<Item = Arc<EventRequestPaused>>,
) {
    let browser = &browser;
    paused
        .for_each_concurrent(None, |event| async move {
            let Some(browser) = browser.upgrade() else {
                return;
            };
            let id = event.request_id.clone();
            if is_public(event.request.url.as_str()).await {
                let _ = browser.execute(ContinueRequestParams::new(id)).await;
            } else {
                let _ = browser
                    .execute(FailRequestParams::new(id, ErrorReason::BlockedByClient))
                    .await;
            }
        })
        .await;
}

pub(super) fn private_address(
    response: &chromiumoxide::cdp::browser_protocol::network::Response,
) -> Option<std::net::IpAddr> {
    response
        .remote_ip_address
        .as_deref()
        .and_then(|ip| ip.trim_matches(['[', ']']).parse().ok())
        .filter(|ip| crate::url_security::is_blocked_ip(*ip))
}

pub(super) fn blocked_non_http_urls() -> SetBlockedUrLsParams {
    SetBlockedUrLsParams::builder()
        .url_patterns([
            BlockPattern::new("ws://*:*/*", true),
            BlockPattern::new("wss://*:*/*", true),
            BlockPattern::new("file:///*", true),
            BlockPattern::new("ftp://*:*/*", true),
        ])
        .build()
}

pub(super) async fn is_public(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "http" | "https" => crate::url_security::validate_public_http_url(url)
            .await
            .is_ok(),
        "about" => parsed.as_str() == "about:blank",
        "data" => true,
        _ => false,
    }
}

pub(super) fn same_document(request: &str, target: &Url) -> bool {
    let Ok(mut request) = Url::parse(request) else {
        return false;
    };
    let mut target = target.clone();
    request.set_fragment(None);
    target.set_fragment(None);
    request == target
}

pub(super) fn cookie_domain_matches(domain: &str, host: &str) -> bool {
    let (domain, host) = (domain.to_ascii_lowercase(), host.to_ascii_lowercase());
    let bare = domain.trim_start_matches('.');
    host == bare || (domain.starts_with('.') && host.ends_with(&format!(".{bare}")))
}

pub(super) fn host(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

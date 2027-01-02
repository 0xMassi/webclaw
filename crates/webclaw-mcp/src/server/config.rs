//! MCP tool parameter validation, browser/render config parsing, and size-capped binary output.

use std::time::Duration;

#[cfg(feature = "browser")]
use std::sync::Arc;

#[cfg(feature = "browser")]
use rmcp::model::CallToolResult;
use webclaw_fetch::cloud::{CREDIT_CAP_ENV, CloudClient, SmartFetchResult};

use crate::tools::{ScreenshotParams, SelectParams};

pub(super) fn parse_browser(
    browser: Option<&str>,
) -> Result<webclaw_fetch::BrowserProfile, String> {
    use webclaw_fetch::BrowserProfile;
    Ok(match browser {
        None | Some("chrome") => BrowserProfile::Chrome,
        Some("chrome-macos") => BrowserProfile::ChromeMacos,
        Some("firefox") => BrowserProfile::Firefox,
        Some("safari") => BrowserProfile::Safari,
        Some("safari-ios") => BrowserProfile::SafariIos,
        Some("edge") => BrowserProfile::Edge,
        Some("random") => BrowserProfile::Random,
        Some(other) => {
            return Err(format!(
                "unknown browser \"{other}\": use chrome, chrome-macos, firefox, safari, safari-ios, edge or random"
            ));
        }
    })
}

#[cfg(feature = "browser")]
pub(super) fn render_from_env(
    config: &webclaw_fetch::FetchConfig,
) -> Option<webclaw_fetch::render::RenderConfig> {
    use webclaw_fetch::render::{BrowserSource, RenderConfig, RenderPool};
    let mode = std::env::var("WEBCLAW_RENDER").unwrap_or_default();
    if mode == "never" {
        return None;
    }
    let source = match std::env::var("WEBCLAW_CDP_URL") {
        Ok(endpoint) if !endpoint.is_empty() => BrowserSource::Connect(endpoint),
        _ => BrowserSource::launch_for(config).with_profile(
            std::env::var_os("WEBCLAW_BROWSER_PROFILE")
                .filter(|dir| !dir.is_empty())
                .map(Into::into),
        ),
    };
    Some(RenderConfig {
        pool: Arc::new(RenderPool::new(source, LOCAL_FETCH_TIMEOUT)),
        always: mode == "always",
        wait_for: None,
        block: webclaw_fetch::Block::default(),
        solve: false,
    })
}

#[cfg(feature = "browser")]
pub(super) fn apply_render(
    config: &mut webclaw_fetch::FetchConfig,
    mode: Option<&str>,
    wait_for: Option<String>,
    block: Option<&str>,
    solve: Option<bool>,
) -> Result<(), String> {
    if !matches!(mode, None | Some("auto" | "always" | "never")) {
        return Err("render must be \"auto\", \"always\" or \"never\"".into());
    }
    let block = block.map(str::parse::<webclaw_fetch::Block>).transpose()?;
    if mode == Some("never") {
        if solve == Some(true) {
            return Err("solve needs rendering, so it cannot run with render \"never\"".into());
        }
        config.render = None;
        return Ok(());
    }
    let Some(render) = config.render.as_mut() else {
        return match (mode, &wait_for, solve) {
            (None | Some("auto"), None, None | Some(false)) => Ok(()),
            _ => Err("rendering is turned off for this server (WEBCLAW_RENDER=never)".into()),
        };
    };
    if let Some(mode) = mode {
        render.always = mode == "always";
    }
    if wait_for.is_some() {
        render.wait_for = wait_for;
    }
    if let Some(block) = block {
        render.block = block;
    }
    if let Some(solve) = solve {
        render.solve = solve;
    }
    Ok(())
}

#[cfg(not(feature = "browser"))]
pub(super) fn apply_render(
    _config: &mut webclaw_fetch::FetchConfig,
    _mode: Option<&str>,
    _wait_for: Option<String>,
    block: Option<&str>,
    _solve: Option<bool>,
) -> Result<(), String> {
    block
        .map(str::parse::<webclaw_fetch::Block>)
        .transpose()
        .map(drop)
}

#[cfg(not(feature = "browser"))]
pub(super) fn unrendered_notice(
    result: &SmartFetchResult,
    cloud: Option<&CloudClient>,
) -> Option<&'static str> {
    matches!(result, SmartFetchResult::Unrendered(_)).then_some(match cloud {
        Some(_) => crate::hosted::CAPPED_NOTICE,
        None => crate::hosted::UNRENDERED_NOTICE,
    })
}

#[cfg(feature = "browser")]
pub(super) fn unrendered_notice(
    _result: &SmartFetchResult,
    _cloud: Option<&CloudClient>,
) -> Option<&'static str> {
    None
}

pub(super) const SESSION_ACCESS_ENV: &str = "WEBCLAW_ALLOW_SESSION_ACCESS";

pub(super) fn session_access_allowed() -> bool {
    std::env::var_os(SESSION_ACCESS_ENV).is_some_and(|v| v == "1")
}

#[cfg(feature = "browser")]
pub(super) fn parse_actions(
    actions: Option<&[serde_json::Value]>,
    persistent: bool,
    allowed: bool,
) -> Result<Vec<webclaw_fetch::render::Action>, String> {
    let actions = match actions {
        None | Some([]) => Vec::new(),
        Some(actions) => webclaw_fetch::render::parse_actions(
            &serde_json::to_string(actions).map_err(|e| e.to_string())?,
        )?,
    };
    if persistent
        && !allowed
        && actions
            .iter()
            .any(|a| matches!(a, webclaw_fetch::render::Action::ExecuteJavascript { .. }))
    {
        return Err(format!(
            "executeJavascript would run in the persistent browser profile's logged-in sessions; the operator must set {SESSION_ACCESS_ENV}=1 to allow it"
        ));
    }
    Ok(actions)
}

/// Validate that a URL is public HTTP(S), matching the fetch-layer SSRF guard.
pub(super) async fn validate_url(url: &str) -> Result<(), String> {
    webclaw_fetch::url_security::validate_public_http_url(url)
        .await
        .map(|_| ())
        .map_err(|e| format!("Invalid URL: {e}"))
}

/// Timeout for local fetch calls (prevents hanging on tarpitting servers).
pub(crate) const LOCAL_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_CRAWL_QUERY_CHARS: usize = 1000;
pub(super) const CLOUD_NOTICE: &str = "Fetched through the webclaw cloud API, which spends credits of the WEBCLAW_API_KEY account. The usage tool shows the balance.";

pub(super) fn cloud_notice(cloud: Option<&CloudClient>) -> String {
    match cloud.and_then(CloudClient::credit_cap) {
        Some((used, limit)) => {
            format!(
                "{CLOUD_NOTICE} {used} of the {limit} credits {CREDIT_CAP_ENV} allows are used."
            )
        }
        None => CLOUD_NOTICE.into(),
    }
}

pub(super) const INDEX_BUDGET: Duration = Duration::from_secs(60);
pub(super) const MAP_CRAWL_BUDGET: Duration = Duration::from_secs(45);
#[cfg(feature = "browser")]
pub(super) const MCP_BODY_BYTES: usize = 100_000;
#[cfg(feature = "browser")]
pub(super) const MCP_CAPTURE_BYTES: usize = 1_000_000;

#[cfg(feature = "browser")]
pub(super) const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;

#[cfg(feature = "browser")]
pub(super) struct Capped(pub(super) Vec<u8>, pub(super) &'static str);

#[cfg(feature = "browser")]
impl std::io::Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.0.len() + buf.len() > MAX_FILE_BYTES {
            return Err(std::io::Error::other(format!(
                "the {} is over the {} MiB this tool returns; save it with the webclaw CLI's --save-{} instead",
                self.1,
                MAX_FILE_BYTES >> 20,
                self.1.to_lowercase()
            )));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "browser")]
pub(super) fn file_result(
    data: Vec<u8>,
    mime: &str,
    url: String,
    js_results: &[serde_json::Value],
) -> CallToolResult {
    let mut content = vec![
        rmcp::model::ContentBlock::resource(
            rmcp::model::ResourceContents::blob(webclaw_fetch::render::base64(&data), url.clone())
                .with_mime_type(mime),
        ),
        rmcp::model::ContentBlock::text(url),
    ];
    if !js_results.is_empty() {
        content.push(rmcp::model::ContentBlock::text(
            serde_json::to_string_pretty(js_results).unwrap_or_default(),
        ));
    }
    CallToolResult::success(content)
}

#[derive(Debug, PartialEq)]
pub(super) enum Capture {
    Image { full_page: bool, jpeg: bool },
    Pdf { a4: bool, print_background: bool },
    Mhtml,
}

pub(super) fn capture(params: &ScreenshotParams) -> Result<Capture, String> {
    let full_page = params.full_page.unwrap_or(false);
    let jpeg = match params.format.as_deref() {
        None | Some("png") => false,
        Some("jpeg" | "jpg") => true,
        Some("pdf") => {
            if full_page {
                return Err("full_page is for images: a PDF always holds the whole page".into());
            }
            let a4 = match params.paper.as_deref() {
                None | Some("letter") => false,
                Some("a4") => true,
                Some(other) => {
                    return Err(format!(
                        "paper must be \"letter\" or \"a4\", got \"{other}\""
                    ));
                }
            };
            return Ok(Capture::Pdf {
                a4,
                print_background: params.print_background.unwrap_or(false),
            });
        }
        Some("mhtml") => {
            if full_page {
                return Err("full_page is for images: MHTML always holds the whole page".into());
            }
            if params.paper.is_some() || params.print_background.is_some() {
                return Err("paper and print_background are for format \"pdf\"".into());
            }
            return Ok(Capture::Mhtml);
        }
        Some(other) => {
            return Err(format!(
                "format must be \"png\", \"jpeg\", \"pdf\" or \"mhtml\", got \"{other}\""
            ));
        }
    };
    if params.paper.is_some() || params.print_background.is_some() {
        return Err("paper and print_background are for format \"pdf\"".into());
    }
    Ok(Capture::Image { full_page, jpeg })
}

pub(super) fn check_select(
    params: &SelectParams,
) -> Result<Option<webclaw_core::TextMatch>, String> {
    let tables = params.tables.unwrap_or(false);
    let given = [
        params.selector.is_some(),
        params.xpath.is_some(),
        tables,
        params.text.is_some(),
        params.regex.is_some(),
    ];
    if given.iter().filter(|g| **g).count() != 1 {
        return Err("give exactly one of `selector`, `xpath`, `tables`, `text` and `regex`".into());
    }
    if tables && params.similar.unwrap_or(false) {
        return Err(
            "`similar` works with `selector`, `xpath`, `text` or `regex`, not `tables`".into(),
        );
    }
    if tables && params.fields.as_ref().is_some_and(|f| !f.is_empty()) {
        return Err("`fields` works with `selector`, `xpath` or `similar`, not `tables`".into());
    }
    if params.exact.is_some() && params.text.is_none() {
        return Err("`exact` works with `text`".into());
    }
    if params.case_sensitive.is_some() && params.text.is_none() && params.regex.is_none() {
        return Err("`case_sensitive` works with `text` or `regex`".into());
    }
    let has_fields = params.fields.as_ref().is_some_and(|f| !f.is_empty());
    if (params.text.is_some() || params.regex.is_some())
        && !params.similar.unwrap_or(false)
        && has_fields
    {
        return Err("`fields` works with `selector`, `xpath` or `similar`".into());
    }
    let case_sensitive = params.case_sensitive.unwrap_or(false);
    match (&params.text, &params.regex) {
        (Some(text), _) => {
            webclaw_core::TextMatch::text(text, params.exact.unwrap_or(false), case_sensitive)
                .map(Some)
        }
        (None, Some(regex)) => webclaw_core::TextMatch::regex(regex, case_sensitive).map(Some),
        (None, None) => Ok(None),
    }
    .map_err(|e| e.to_string())
}

pub(super) fn pick(
    params: &SelectParams,
    text: Option<&webclaw_core::TextMatch>,
    similar: bool,
    fields: &[(String, String)],
    html: &str,
    url: &str,
) -> Result<String, String> {
    let url = Some(url);
    let json = match (&params.selector, &params.xpath, text) {
        _ if similar => {
            let example = match (&params.selector, &params.xpath, text) {
                (Some(css), _, _) => webclaw_core::FindExample::Css(css),
                (_, Some(xpath), _) => webclaw_core::FindExample::XPath(xpath),
                (_, _, Some(text)) => webclaw_core::FindExample::Text(text),
                _ => return Err("`similar` needs an example".into()),
            };
            let similar = webclaw_core::find_similar(html, example)
                .map_err(|e| e.to_string())?
                .ok_or("nothing on the page matches the example")?;
            if fields.is_empty() {
                serde_json::to_string_pretty(&similar)
            } else {
                let records = webclaw_core::select_records(html, url, &similar.selector, fields)
                    .map_err(|e| format!("with `similar`, fields are CSS selectors: {e}"))?;
                serde_json::to_string_pretty(
                    &serde_json::json!({"selector": similar.selector, "records": records}),
                )
            }
        }
        (_, _, Some(text)) => serde_json::to_string_pretty(&webclaw_core::find_text(html, text)),
        (Some(css), _, _) if fields.is_empty() => serde_json::to_string_pretty(
            &webclaw_core::select(html, url, css).map_err(|e| e.to_string())?,
        ),
        (Some(css), _, _) => serde_json::to_string_pretty(
            &webclaw_core::select_records(html, url, css, fields).map_err(|e| e.to_string())?,
        ),
        (_, Some(xpath), _) if fields.is_empty() => serde_json::to_string_pretty(
            &webclaw_core::select_xpath(html, url, xpath).map_err(|e| e.to_string())?,
        ),
        (_, Some(xpath), _) => serde_json::to_string_pretty(
            &webclaw_core::select_xpath_records(html, url, xpath, fields)
                .map_err(|e| e.to_string())?,
        ),
        (None, None, None) => return Err("nothing to pick".into()),
    };
    json.map_err(|e| e.to_string())
}

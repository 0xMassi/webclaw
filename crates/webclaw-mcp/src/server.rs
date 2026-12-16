/// MCP server implementation for webclaw.
/// Exposes web extraction capabilities as tools for AI agents.
///
/// Uses a local-first architecture: fetches pages directly, then falls back
/// to the webclaw cloud API (api.webclaw.io) when bot protection or
/// JS rendering is detected. Set WEBCLAW_API_KEY for automatic fallback.
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde_json::json;
use tracing::{error, info, warn};

use webclaw_fetch::cloud::{self, CloudClient, SmartFetchResult};

use crate::tools::*;

#[derive(Clone)]
pub struct WebclawMcp {
    /// Holds the registered MCP tools. `rmcp >= 1.3` reads this through a
    /// derived trait impl (not by name), so rustc's dead-code lint can't
    /// see the usage and fires a spurious `field tool_router is never
    /// read` on `cargo install`. The field is essential — dropping it
    /// would unregister every tool. See issue #30.
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
    fetch_config: webclaw_fetch::FetchConfig,
    fetch_client: Arc<webclaw_fetch::FetchClient>,
    /// Lazily-initialized Firefox client, reused across all tool calls that
    /// request the Firefox profile with no cookies. Building a FetchClient
    /// allocates a reqwest pool + TLS state, so tools that repeatedly hit
    /// the same profile used to pay that cost per call.
    ///
    /// We don't cache the default Chrome client (already lives at
    /// `fetch_client`), we don't cache Random (by design rotates per call),
    /// and we don't cache cookie-bearing clients (the cookie header is
    /// part of the shape and varies per call). So a single OnceLock for
    /// Firefox covers the one real cacheable case without a full LRU.
    firefox_client: Arc<OnceLock<Arc<webclaw_fetch::FetchClient>>>,
    llm_chain: Option<Arc<webclaw_llm::ProviderChain>>,
    cloud: Option<CloudClient>,
}

fn parse_browser(browser: Option<&str>) -> Result<webclaw_fetch::BrowserProfile, String> {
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
fn render_from_env(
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
fn apply_render(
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
fn apply_render(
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
fn unrendered_notice(result: &SmartFetchResult) -> Option<&'static str> {
    matches!(result, SmartFetchResult::Unrendered(_)).then_some(crate::hosted::UNRENDERED_NOTICE)
}

#[cfg(feature = "browser")]
fn unrendered_notice(_result: &SmartFetchResult) -> Option<&'static str> {
    None
}

const SESSION_ACCESS_ENV: &str = "WEBCLAW_ALLOW_SESSION_ACCESS";

fn session_access_allowed() -> bool {
    std::env::var_os(SESSION_ACCESS_ENV).is_some_and(|v| v == "1")
}

#[cfg(feature = "browser")]
fn parse_actions(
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

fn citations(on: Option<bool>, format: &str, chunk: bool, tool: &str) -> Result<bool, String> {
    let on = on.unwrap_or(false);
    if on && (chunk || matches!(format, "llm" | "text" | "raw_html")) {
        let takes = match tool {
            "scrape" => "the markdown or json format, without chunk",
            "crawl" => "the markdown format, without chunk",
            _ => "the markdown format",
        };
        return Err(format!(
            "citations rewrites the markdown, so {tool} takes it with {takes}"
        ));
    }
    Ok(on)
}

async fn cited<T>(mut extraction: T) -> Result<T, String>
where
    T: std::borrow::BorrowMut<webclaw_core::ExtractionResult> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let page = extraction.borrow_mut();
        page.content.markdown =
            webclaw_core::to_citations(&page.content.markdown, page.metadata.url.as_deref());
        extraction
    })
    .await
    .map_err(|e| e.to_string())
}

fn fetched_key(format: &str) -> &str {
    if format == "raw_html" {
        "rawHtml"
    } else {
        format
    }
}

fn format_page(extraction: webclaw_core::ExtractionResult, format: &str, url: &str) -> String {
    match format {
        "llm" => webclaw_core::to_llm_text(&extraction, Some(url)),
        "text" => extraction.content.plain_text,
        "json" => serde_json::to_string_pretty(&extraction).unwrap_or_default(),
        "raw_html" => extraction.content.raw_html.unwrap_or_default(),
        _ => extraction.content.markdown,
    }
}

/// Validate that a URL is public HTTP(S), matching the fetch-layer SSRF guard.
async fn validate_url(url: &str) -> Result<(), String> {
    webclaw_fetch::url_security::validate_public_http_url(url)
        .await
        .map(|_| ())
        .map_err(|e| format!("Invalid URL: {e}"))
}

/// Timeout for local fetch calls (prevents hanging on tarpitting servers).
pub(crate) const LOCAL_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CRAWL_QUERY_CHARS: usize = 1000;
const CLOUD_NOTICE: &str = "Fetched through the webclaw cloud API, which spends credits of the WEBCLAW_API_KEY account. The usage tool shows the balance.";
const INDEX_BUDGET: Duration = Duration::from_secs(60);
const MAP_CRAWL_BUDGET: Duration = Duration::from_secs(45);
#[cfg(feature = "browser")]
const MCP_BODY_BYTES: usize = 100_000;
#[cfg(feature = "browser")]
const MCP_CAPTURE_BYTES: usize = 1_000_000;

#[cfg(feature = "browser")]
const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;

#[cfg(feature = "browser")]
struct Capped(Vec<u8>, &'static str);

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
fn file_result(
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
enum Capture {
    Image { full_page: bool, jpeg: bool },
    Pdf { a4: bool, print_background: bool },
    Mhtml,
}

fn capture(params: &ScreenshotParams) -> Result<Capture, String> {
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

#[tool_router]
impl WebclawMcp {
    pub async fn new() -> Self {
        let mut config = webclaw_fetch::FetchConfig::default();

        if let Ok(proxy) = std::env::var("WEBCLAW_PROXY") {
            info!("using single proxy from WEBCLAW_PROXY");
            config.proxy = Some(proxy);
        }

        if let Ok(proxy_file) = std::env::var("WEBCLAW_PROXY_FILE")
            && let Ok(pool) = webclaw_fetch::parse_proxy_file(&proxy_file)
            && !pool.is_empty()
        {
            info!(count = pool.len(), file = %proxy_file, "loaded proxy pool");
            config.proxy_pool = pool;
        }
        #[cfg(feature = "browser")]
        {
            config.render = render_from_env(&config);
        }

        let cloud = CloudClient::from_env();
        let mut fetch_client = match webclaw_fetch::FetchClient::new(config.clone()) {
            Ok(client) => client,
            Err(e) => {
                error!("failed to build FetchClient: {e}");
                std::process::exit(1);
            }
        };
        if let Some(c) = &cloud {
            fetch_client = fetch_client.with_cloud(c.clone());
        }

        let chain = webclaw_llm::ProviderChain::default().await;
        let llm_chain = if chain.is_empty() {
            warn!("no LLM providers available -- extract/summarize tools will fail");
            None
        } else {
            info!(providers = chain.len(), "LLM provider chain ready");
            Some(Arc::new(chain))
        };

        if cloud.is_some() {
            info!("cloud API fallback enabled (WEBCLAW_API_KEY set)");
        } else {
            warn!(
                "WEBCLAW_API_KEY not set -- bot-protected sites will return challenge pages. \
                 Get a key at https://webclaw.io"
            );
        }

        Self {
            tool_router: Self::tool_router(),
            fetch_config: config,
            fetch_client: Arc::new(fetch_client),
            firefox_client: Arc::new(OnceLock::new()),
            llm_chain,
            cloud,
        }
    }

    /// Shuts down the browser this server launched for rendering, once awaited.
    pub fn close_browser(&self) -> impl std::future::Future<Output = ()> + use<> {
        let config = self.fetch_config.clone();
        async move {
            #[cfg(feature = "browser")]
            if let Some(render) = &config.render {
                render.pool.close().await;
            }
            let _ = config;
        }
    }

    #[cfg(feature = "browser")]
    fn persistent(&self) -> bool {
        self.fetch_config
            .render
            .as_ref()
            .is_some_and(|r| r.pool.persistent())
    }

    #[cfg(feature = "browser")]
    async fn take_screenshot(
        &self,
        url: &str,
        wait_for: Option<&str>,
        capture: Capture,
        actions: Option<&[serde_json::Value]>,
    ) -> Result<CallToolResult, String> {
        let actions = parse_actions(actions, self.persistent(), session_access_allowed())?;
        let render = self
            .fetch_config
            .render
            .as_ref()
            .ok_or("screenshots need the browser, which is turned off for this server (WEBCLAW_RENDER=never)")?;
        let (full_page, jpeg) = match capture {
            Capture::Image { full_page, jpeg } => (full_page, jpeg),
            Capture::Pdf {
                a4,
                print_background,
            } => {
                let mut pdf = webclaw_fetch::render::PdfOptions::default();
                pdf.print_background = print_background;
                if a4 {
                    pdf.paper = webclaw_fetch::render::Paper::A4;
                }
                let mut data = Capped(Vec::new(), "PDF");
                let (printed, js_results) = render
                    .pool
                    .pdf_actions(url, wait_for, &[], pdf, &actions, &mut data)
                    .await
                    .map_err(|e| format!("PDF failed: {e}"))?;
                webclaw_fetch::FetchError::check_status(printed.status)
                    .map_err(|e| e.to_string())?;
                return Ok(file_result(
                    data.0,
                    "application/pdf",
                    printed.url,
                    &js_results,
                ));
            }
            Capture::Mhtml => {
                let mut data = Capped(Vec::new(), "MHTML");
                let (saved, js_results) = render
                    .pool
                    .mhtml_actions(url, wait_for, &[], &actions, &mut data)
                    .await
                    .map_err(|e| format!("MHTML failed: {e}"))?;
                webclaw_fetch::FetchError::check_status(saved.status).map_err(|e| e.to_string())?;
                return Ok(file_result(
                    data.0,
                    "multipart/related",
                    saved.url,
                    &js_results,
                ));
            }
        };
        let (shot, js_results) = render
            .pool
            .screenshot_actions(
                url,
                wait_for,
                &[],
                webclaw_fetch::render::ScreenshotOptions { full_page, jpeg },
                &actions,
            )
            .await
            .map_err(|e| format!("Screenshot failed: {e}"))?;
        webclaw_fetch::FetchError::check_status(shot.status).map_err(|e| e.to_string())?;
        let mime = if jpeg { "image/jpeg" } else { "image/png" };
        let mut content = vec![
            rmcp::model::ContentBlock::image(shot.base64(), mime),
            rmcp::model::ContentBlock::text(shot.url),
        ];
        if !js_results.is_empty() {
            content.push(rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&js_results).unwrap_or_default(),
            ));
        }
        Ok(CallToolResult::success(content))
    }

    #[cfg(feature = "browser")]
    async fn act_and_scrape(
        &self,
        params: &ScrapeParams,
        sizes: Option<(usize, usize)>,
    ) -> Result<String, String> {
        let actions = parse_actions(
            params.actions.as_deref(),
            self.persistent(),
            session_access_allowed(),
        )?;
        if sizes.is_some()
            && actions
                .iter()
                .any(|a| matches!(a, webclaw_fetch::render::Action::ExecuteJavascript { .. }))
        {
            return Err("chunk returns only the page's chunks, so it cannot carry js_results: drop the executeJavascript steps or chunk".into());
        }
        let capture = params
            .capture_network
            .as_deref()
            .map(|pattern| {
                webclaw_fetch::render::NetworkCapture::new(
                    Some(pattern),
                    params.capture_types.as_deref(),
                    params.capture_credentials.unwrap_or(false),
                )
                .map(|capture| capture.limit_bytes(MCP_BODY_BYTES, MCP_CAPTURE_BYTES))
            })
            .transpose()?;
        if sizes.is_some() && capture.is_some() {
            return Err("chunk returns only the page's chunks, so it cannot carry captured responses: drop capture_network or chunk".into());
        }
        let mut config = self.fetch_config.clone();
        apply_render(
            &mut config,
            params.render.as_deref(),
            params.wait_for.clone(),
            params.block.as_deref(),
            params.solve,
        )?;
        let render = config
            .render
            .as_ref()
            .ok_or("actions and capture_network run in the browser, which is turned off for this call or server")?;
        let mut headers: Vec<(String, String)> = config.headers.clone().into_iter().collect();
        if let Some(cookies) = params.cookies.as_ref().filter(|c| !c.is_empty()) {
            headers.push(("Cookie".into(), cookies.join("; ")));
        }
        let webclaw_fetch::render::Captured {
            mut page,
            js_results: results,
            network,
        } = match &capture {
            Some(capture) => {
                render
                    .pool
                    .capture(
                        &params.url,
                        render.wait_for.as_deref(),
                        &headers,
                        render.block,
                        render.solve,
                        &actions,
                        capture,
                    )
                    .await
            }
            None => render
                .pool
                .render_actions(
                    &params.url,
                    None,
                    render.wait_for.as_deref(),
                    &headers,
                    render.block,
                    render.solve,
                    &actions,
                )
                .await
                .map(|(page, js_results)| webclaw_fetch::render::Captured {
                    page,
                    js_results,
                    network: Vec::new(),
                }),
        }
        .map_err(|e| format!("Render failed: {e}"))?;
        webclaw_fetch::FetchError::check_status(page.status).map_err(|e| e.to_string())?;
        let options = webclaw_core::ExtractionOptions {
            include_selectors: params.include_selectors.clone().unwrap_or_default(),
            exclude_selectors: params.exclude_selectors.clone().unwrap_or_default(),
            only_main_content: params.only_main_content.unwrap_or(false),
            include_raw_html: false,
            cancel: None,
        };
        let mut extraction =
            webclaw_core::extract_with_options(&page.html, Some(&page.url), &options)
                .map_err(|e| format!("Extraction failed: {e}"))?;
        if params.format.as_deref() == Some("raw_html") {
            extraction.content.raw_html = Some(std::mem::take(&mut page.html));
        }
        if let Some(ref query) = params.query {
            webclaw_core::focus_extraction(&mut extraction, query);
        }
        if params.citations == Some(true) {
            extraction = cited(extraction).await?;
        }
        if let Some((size, overlap)) = sizes {
            let (url, markdown) = (params.url.clone(), extraction.content.markdown);
            return tokio::task::spawn_blocking(move || {
                chunks_json(&[(&url, &markdown)], size, overlap)
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        let format = params.format.as_deref().unwrap_or("markdown");
        let network = capture.is_some().then_some(network);
        if format == "json" && (!results.is_empty() || network.is_some()) {
            let mut value = serde_json::to_value(&extraction).map_err(|e| e.to_string())?;
            if !results.is_empty() {
                value["js_results"] = serde_json::Value::Array(results);
            }
            if let Some(network) = network {
                value["network"] = serde_json::to_value(network).map_err(|e| e.to_string())?;
            }
            return serde_json::to_string_pretty(&value).map_err(|e| e.to_string());
        }
        let mut output = format_page(extraction, format, &params.url);
        if !results.is_empty() {
            output = format!(
                "{output}\n\njs_results:\n```json\n{}\n```",
                serde_json::to_string_pretty(&results).unwrap_or_default()
            );
        }
        if let Some(network) = network {
            output = format!(
                "{output}\n\nnetwork:\n```json\n{}\n```",
                serde_json::to_string_pretty(&network).unwrap_or_default()
            );
        }
        Ok(output)
    }

    #[cfg(not(feature = "browser"))]
    async fn take_screenshot(
        &self,
        url: &str,
        wait_for: Option<&str>,
        capture: Capture,
        actions: Option<&[serde_json::Value]>,
    ) -> Result<CallToolResult, String> {
        let cloud = self.cloud.as_ref().ok_or(crate::hosted::NO_BROWSER)?;
        let Capture::Image {
            full_page,
            jpeg: false,
        } = capture
        else {
            return Err(crate::hosted::PNG_ONLY.into());
        };
        let body = crate::hosted::screenshot_body(url, wait_for, full_page, actions)?;
        crate::hosted::screenshot_result(
            &crate::hosted::render(cloud, body, wait_for.is_some()).await?,
        )
    }

    /// Return the cached Firefox client, building it on first use. Any
    /// subsequent call with the same profile (and no cookies) reuses the
    /// pool instead of allocating a fresh reqwest + TLS stack.
    fn firefox_or_build(&self) -> Result<Arc<webclaw_fetch::FetchClient>, String> {
        if let Some(c) = self.firefox_client.get() {
            return Ok(c.clone());
        }
        let config = webclaw_fetch::FetchConfig {
            browser: webclaw_fetch::BrowserProfile::Firefox,
            ..self.fetch_config.clone()
        };
        let mut client = webclaw_fetch::FetchClient::new(config)
            .map_err(|e| format!("Failed to build firefox client: {e}"))?;
        if let Some(c) = &self.cloud {
            client = client.with_cloud(c.clone());
        }
        let client = Arc::new(client);
        let _ = self.firefox_client.set(client.clone());
        Ok(self.firefox_client.get().cloned().unwrap_or(client))
    }

    /// Helper: smart fetch with LLM format for extract/summarize tools.
    async fn smart_fetch_llm(&self, url: &str) -> Result<SmartFetchResult, String> {
        cloud::smart_fetch(
            &self.fetch_client,
            self.cloud.as_ref(),
            url,
            &[],
            &[],
            false,
            &["llm", "markdown"],
        )
        .await
    }

    /// Scrape a single URL and extract its content as markdown, LLM-optimized text, plain text, or full JSON, or return its raw HTML.
    /// Pages whose content needs JavaScript are rendered in a local Chrome when this server has browser support; otherwise, and on bot protection, it falls back to the webclaw cloud API when WEBCLAW_API_KEY is set.
    /// A server without browser support sends `render` "always", `wait_for`, `solve` and `actions` to the hosted API when WEBCLAW_API_KEY is set, and without a key returns a page that needs JavaScript with a notice saying so.
    /// With `actions`, in the hosted API's format, the page is rendered and the steps (click, type, press, scroll, wait, waitForSelector, executeJavascript) run before it is read, for infinite scroll, "load more" buttons, tabs and forms.
    /// With `capture_network`, the page is rendered in the local Chrome and the XHR and fetch responses it loaded (the JSON a single-page app gets from its API) come back after the content.
    #[tool]
    async fn scrape(
        &self,
        Parameters(params): Parameters<ScrapeParams>,
    ) -> Result<CallToolResult, String> {
        validate_url(&params.url).await?;
        let sizes = chunk_sizes(params.chunk, params.chunk_overlap)?;
        let format = params.format.as_deref().unwrap_or("markdown");
        if format == "raw_html" && sizes.is_some() {
            return Err(
                "chunk splits the markdown, so scrape takes it without the raw_html format".into(),
            );
        }
        let cite_links = citations(params.citations, format, sizes.is_some(), "scrape")?;
        let fetched = if sizes.is_some() {
            "markdown"
        } else {
            fetched_key(format)
        };
        let browser = parse_browser(params.browser.as_deref())?;
        #[cfg(feature = "browser")]
        if let (Some(render), Some(cookies)) = (
            &self.fetch_config.render,
            params.cookies.as_ref().filter(|c| !c.is_empty()),
        ) {
            render.pool.save_cookies(&params.url, &cookies.join("; "));
            if render.pool.persistent() {
                render.pool.open().await.map_err(|e| e.to_string())?;
            }
        }
        if params.capture_network.is_none()
            && (params.capture_types.is_some() || params.capture_credentials.is_some())
        {
            return Err("capture_types and capture_credentials need capture_network".into());
        }
        if params.capture_credentials == Some(true) && !session_access_allowed() {
            return Err(format!(
                "capture_credentials returns Authorization and API-key headers; the operator must set {SESSION_ACCESS_ENV}=1 to allow it"
            ));
        }
        #[cfg(feature = "browser")]
        if params.actions.as_ref().is_some_and(|a| !a.is_empty())
            || params.capture_network.is_some()
        {
            return Ok(CallToolResult::success(vec![
                rmcp::model::ContentBlock::text(self.act_and_scrape(&params, sizes).await?),
            ]));
        }
        #[cfg(not(feature = "browser"))]
        if let Some(body) = crate::hosted::scrape_body(&params, fetched, self.cloud.is_some())? {
            let cloud = self.cloud.as_ref().ok_or(crate::hosted::NO_BROWSER)?;
            let resp = crate::hosted::render(cloud, body, params.wait_for.is_some()).await?;
            let page = scraped(
                SmartFetchResult::Cloud(resp),
                &params.url,
                params.query.as_deref(),
                format,
                sizes,
                cite_links,
            )
            .await?;
            return Ok(CallToolResult::success(vec![
                rmcp::model::ContentBlock::text(page),
                rmcp::model::ContentBlock::text(CLOUD_NOTICE),
            ]));
        }
        let include = params.include_selectors.unwrap_or_default();
        let exclude = params.exclude_selectors.unwrap_or_default();
        let main_only = params.only_main_content.unwrap_or(false);

        let cookie_header = params
            .cookies
            .as_ref()
            .filter(|c| !c.is_empty())
            .map(|c| c.join("; "));
        let shared = cookie_header.is_none()
            && params.render.is_none()
            && params.wait_for.is_none()
            && params.block.is_none()
            && params.solve.is_none();

        let custom_client;
        let cached_firefox;
        let client: &webclaw_fetch::FetchClient =
            if shared && matches!(browser, webclaw_fetch::BrowserProfile::Chrome) {
                &self.fetch_client
            } else if shared && matches!(browser, webclaw_fetch::BrowserProfile::Firefox) {
                cached_firefox = self.firefox_or_build()?;
                &cached_firefox
            } else {
                let mut headers = std::collections::HashMap::new();
                headers.insert("Accept-Language".to_string(), "en-US,en;q=0.9".to_string());
                if let Some(ref cookies) = cookie_header {
                    headers.insert("Cookie".to_string(), cookies.clone());
                }
                let mut config = webclaw_fetch::FetchConfig {
                    browser,
                    headers,
                    ..self.fetch_config.clone()
                };
                apply_render(
                    &mut config,
                    params.render.as_deref(),
                    params.wait_for.clone(),
                    params.block.as_deref(),
                    params.solve,
                )?;
                custom_client = webclaw_fetch::FetchClient::new(config)
                    .map_err(|e| format!("Failed to build client: {e}"))?;
                &custom_client
            };

        let formats = [fetched];
        let result = cloud::smart_fetch(
            client,
            self.cloud.as_ref(),
            &params.url,
            &include,
            &exclude,
            main_only,
            &formats,
        )
        .await?;

        let notice = unrendered_notice(&result);
        let used_cloud = matches!(result, SmartFetchResult::Cloud(_));
        let page = scraped(
            result,
            &params.url,
            params.query.as_deref(),
            format,
            sizes,
            cite_links,
        )
        .await?;
        let mut content = vec![rmcp::model::ContentBlock::text(page)];
        content.extend(notice.map(rmcp::model::ContentBlock::text));
        if used_cloud {
            content.push(rmcp::model::ContentBlock::text(CLOUD_NOTICE));
        }
        Ok(CallToolResult::success(content))
    }

    /// Crawl a website starting from a seed URL, following links breadth-first up to a configurable depth and page limit. With `query`, the links most likely to answer it are followed first and pages come back best match first, each cut to the parts that answer it.
    #[tool]
    async fn crawl(&self, Parameters(params): Parameters<CrawlParams>) -> Result<String, String> {
        validate_url(&params.url).await?;
        let sizes = chunk_sizes(params.chunk, params.chunk_overlap)?;

        if let Some(max) = params.max_pages
            && max > 500
        {
            return Err("max_pages cannot exceed 500".into());
        }

        if params
            .query
            .as_ref()
            .is_some_and(|q| q.chars().count() > MAX_CRAWL_QUERY_CHARS)
        {
            return Err(format!(
                "query cannot exceed {MAX_CRAWL_QUERY_CHARS} characters"
            ));
        }

        let format = params.format.as_deref().unwrap_or("markdown");
        let cite_links = citations(params.citations, format, sizes.is_some(), "crawl")?;

        let mut fetch = self.fetch_config.clone();
        apply_render(&mut fetch, None, None, params.block.as_deref(), None)?;
        #[cfg(feature = "browser")]
        if let Some(render) = &fetch.render
            && render.pool.persistent()
        {
            render.pool.open().await.map_err(|e| e.to_string())?;
        }
        let config = webclaw_fetch::CrawlConfig {
            fetch,
            max_depth: (params.depth.unwrap_or(2) as usize).min(10),
            max_pages: match params.max_pages {
                Some(0) => Some(500),
                Some(n) => Some(n.min(500)),
                None => Some(50),
            },
            concurrency: params.concurrency.unwrap_or(5).clamp(1, 20),
            use_sitemap: params.use_sitemap.unwrap_or(false),
            respect_robots: !params.ignore_robots.unwrap_or(false),
            query: params.query.clone(),
            stop_when_answered: params.stop_when_answered.unwrap_or(false),
            include_patterns: params.include_paths.clone().unwrap_or_default(),
            exclude_patterns: params.exclude_paths.clone().unwrap_or_default(),
            ..Default::default()
        };

        let crawler = webclaw_fetch::Crawler::new(&params.url, config)
            .map_err(|e| format!("Crawler init failed: {e}"))?;

        let mut result = crawler.crawl(&params.url, None).await;
        result.pages.sort_by(|a, b| {
            b.relevance
                .unwrap_or(0.0)
                .total_cmp(&a.relevance.unwrap_or(0.0))
        });

        if let Some((size, overlap)) = sizes {
            return tokio::task::spawn_blocking(move || crawl_chunks_json(&result, size, overlap))
                .await
                .map_err(|e| e.to_string())?;
        }

        if cite_links {
            result = tokio::task::spawn_blocking(move || {
                let mut last = 0;
                for page in &mut result.pages {
                    if let Some(extraction) = page.extraction.as_mut() {
                        let (markdown, high) = webclaw_core::to_citations_after(
                            &extraction.content.markdown,
                            Some(&page.url),
                            last,
                        );
                        extraction.content.markdown = markdown;
                        last = high;
                    }
                }
                result
            })
            .await
            .map_err(|e| e.to_string())?;
        }

        let mut output = format!(
            "Crawled {} pages ({} ok, {} errors, {} disallowed by robots.txt) in {:.1}s\n\n",
            result.total, result.ok, result.errors, result.skipped_by_robots, result.elapsed_secs
        );

        for page in &result.pages {
            match page.relevance {
                Some(r) => output.push_str(&format!(
                    "--- {} (depth {}, relevance {r:.2}) ---\n",
                    page.url, page.depth
                )),
                None => output.push_str(&format!("--- {} (depth {}) ---\n", page.url, page.depth)),
            }
            if let Some(ref extraction) = page.extraction {
                let content = match format {
                    "llm" => webclaw_core::to_llm_text(extraction, Some(&page.url)),
                    "text" => extraction.content.plain_text.clone(),
                    _ => extraction.content.markdown.clone(),
                };
                output.push_str(&content);
            } else if let Some(ref err) = page.error {
                output.push_str(&format!("Error: {err}"));
            }
            output.push_str("\n\n");
        }

        Ok(output)
    }

    /// Pick values out of a web page with a CSS selector or an XPath 1.0 expression and return them as a JSON array: text by default, or an attribute or HTML with a "::attr(NAME)" or "::html" ending (CSS), or "@attr" (XPath). With `fields`, return one JSON object per match, each field a selector run inside that match. With `tables`, return the page's data tables as headers and rows. With `text` or `regex`, find the elements holding that text instead. With `similar`, take the first element picked as an example and return every element like it, with a CSS selector that picks them all.
    /// Pages whose content needs JavaScript are rendered first when this server has browser support.
    #[tool]
    async fn select(
        &self,
        Parameters(mut params): Parameters<SelectParams>,
    ) -> Result<String, String> {
        let text = check_select(&params)?;
        let similar = params.similar.unwrap_or(false);
        let fields: Vec<(String, String)> = params
            .fields
            .take()
            .unwrap_or_default()
            .into_iter()
            .collect();
        validate_url(&params.url).await?;
        let fetched = tokio::time::timeout(
            LOCAL_FETCH_TIMEOUT,
            self.fetch_client.fetch_smart(&params.url),
        )
        .await
        .map_err(|_| format!("Fetch timed out for {}", params.url))?
        .map_err(|e| format!("Fetch failed: {e}"))?;
        let (page, _) = self
            .fetch_client
            .extract_page(fetched, &webclaw_core::ExtractionOptions::default())
            .await;
        webclaw_fetch::FetchError::check_status(page.status).map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || {
            if params.tables.unwrap_or(false) {
                return serde_json::to_string_pretty(&webclaw_core::tables(&page.html))
                    .map_err(|e| e.to_string());
            }
            pick(
                &params,
                text.as_ref(),
                similar,
                &fields,
                &page.html,
                &page.url,
            )
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Capture a web page after its scripts ran, as an image, a PDF or an MHTML archive, in the local Chrome when this server has browser support. A server without it captures PNG images through the hosted API when WEBCLAW_API_KEY is set. Images (PNG, or JPEG with `format`) show the 1280x720 viewport, or the whole page with `full_page`. With format "pdf" the whole page is printed to a Letter or A4 PDF and returned as an application/pdf resource of up to 10 MiB. With format "mhtml" the page is saved with the images, styles and frames it loaded as one file a browser opens offline, returned as a multipart/related resource of up to 10 MiB. Also returns the final URL, and with `actions` the values of their executeJavascript steps.
    #[tool]
    async fn screenshot(
        &self,
        Parameters(params): Parameters<ScreenshotParams>,
    ) -> Result<CallToolResult, String> {
        validate_url(&params.url).await?;
        let capture = capture(&params)?;
        self.take_screenshot(
            &params.url,
            params.wait_for.as_deref(),
            capture,
            params.actions.as_deref(),
        )
        .await
    }

    /// Discover URLs from a website's sitemaps (robots.txt + sitemap.xml), adding the links a short crawl of the site finds when the sitemaps list fewer than 200 URLs, and with `source` "sitemap,cc" or "cc" from the public Common Crawl index too, which also finds pages no sitemap lists.
    #[tool]
    async fn map(&self, Parameters(params): Parameters<MapParams>) -> Result<String, String> {
        validate_url(&params.url).await?;
        if params
            .query
            .as_ref()
            .is_some_and(|q| q.chars().count() > MAX_CRAWL_QUERY_CHARS)
        {
            return Err(format!(
                "query cannot exceed {MAX_CRAWL_QUERY_CHARS} characters"
            ));
        }
        if params.limit == Some(0) {
            return Err("limit must be at least 1".into());
        }
        let mut opts = webclaw_fetch::MapOptions::default();
        opts.crawl_budget = MAP_CRAWL_BUDGET;
        opts.max_urls = params.limit;
        opts.query = params.query.clone();
        opts.include_patterns = params.include_paths.clone().unwrap_or_default();
        opts.exclude_patterns = params.exclude_paths.clone().unwrap_or_default();
        if let Some(list) = &params.source {
            opts.set_sources(list)?;
        }
        let index_client;
        let client = if opts.common_crawl {
            index_client = webclaw_fetch::FetchClient::new(webclaw_fetch::FetchConfig {
                total_timeout: Some(INDEX_BUDGET),
                ..self.fetch_config.clone()
            })
            .map_err(|e| format!("Failed to build client: {e}"))?;
            &index_client
        } else {
            self.fetch_client.as_ref()
        };
        let site = webclaw_fetch::map_site(client, &params.url, &opts)
            .await
            .map_err(|e| e.to_string())?;
        let note = match site.index_error {
            Some(e) if site.entries.is_empty() => {
                return Err(format!("The Common Crawl lookup stopped early: {e}"));
            }
            Some(e) => format!(
                "The Common Crawl lookup stopped early ({e}); listing the URLs found until then.\n\n"
            ),
            None => String::new(),
        };

        let urls: Vec<&str> = site.entries.iter().map(|e| e.url.as_str()).collect();
        Ok(format!(
            "{note}Discovered {} URLs:\n\n{}",
            urls.len(),
            urls.join("\n")
        ))
    }

    /// Extract content from multiple URLs concurrently.
    #[tool]
    async fn batch(&self, Parameters(params): Parameters<BatchParams>) -> Result<String, String> {
        if params.urls.is_empty() {
            return Err("urls must not be empty".into());
        }
        if params.urls.len() > 100 {
            return Err("batch is limited to 100 URLs per request".into());
        }
        let format = params.format.as_deref().unwrap_or("markdown");
        let cite_links = citations(params.citations, format, false, "batch")?;
        let concurrency = params.concurrency.unwrap_or(5).clamp(1, 20);
        let url_refs: Vec<&str> = params.urls.iter().map(String::as_str).collect();

        let mut results = self
            .fetch_client
            .fetch_and_extract_batch(&url_refs, concurrency)
            .await;
        if cite_links {
            results = tokio::task::spawn_blocking(move || {
                let mut last = 0;
                for r in &mut results {
                    if let Ok(extraction) = r.result.as_mut() {
                        let (markdown, high) = webclaw_core::to_citations_after(
                            &extraction.content.markdown,
                            Some(&r.url),
                            last,
                        );
                        extraction.content.markdown = markdown;
                        last = high;
                    }
                }
                results
            })
            .await
            .map_err(|e| e.to_string())?;
        }

        let mut output = format!("Extracted {} URLs:\n\n", results.len());

        for r in &results {
            output.push_str(&format!("--- {} ---\n", r.url));
            match &r.result {
                Ok(extraction) => {
                    let content = match format {
                        "llm" => webclaw_core::to_llm_text(extraction, Some(&r.url)),
                        "text" => extraction.content.plain_text.clone(),
                        _ => extraction.content.markdown.clone(),
                    };
                    output.push_str(&content);
                }
                Err(e) => {
                    output.push_str(&format!("Error: {e}"));
                }
            }
            output.push_str("\n\n");
        }

        Ok(output)
    }

    /// Extract structured data from a web page using an LLM. Provide either a JSON schema or a natural language prompt.
    /// Falls back to the webclaw cloud API when no local LLM is available or bot protection is detected.
    #[tool]
    async fn extract(
        &self,
        Parameters(params): Parameters<ExtractParams>,
    ) -> Result<String, String> {
        validate_url(&params.url).await?;

        if params.schema.is_none() && params.prompt.is_none() {
            return Err("Either 'schema' or 'prompt' is required for extraction.".into());
        }

        // No local LLM — fall back to cloud API directly
        if self.llm_chain.is_none() {
            let cloud = self.cloud.as_ref().ok_or(
                "No LLM providers available. Set OPENAI_API_KEY, ANTHROPIC_API_KEY, or WEBCLAW_API_KEY for cloud fallback.",
            )?;
            let mut body = json!({"url": params.url});
            if let Some(ref schema) = params.schema {
                body["schema"] = json!(schema);
            }
            if let Some(ref prompt) = params.prompt {
                body["prompt"] = json!(prompt);
            }
            let resp = cloud.post("extract", body).await?;
            return Ok(serde_json::to_string_pretty(&resp).unwrap_or_default());
        }

        let chain = self.llm_chain.as_deref().unwrap();

        let llm_content = match self.smart_fetch_llm(&params.url).await? {
            SmartFetchResult::Local(extraction) | SmartFetchResult::Unrendered(extraction) => {
                webclaw_core::to_llm_text(&extraction, Some(&params.url))
            }
            SmartFetchResult::Cloud(resp) => resp
                .get("llm")
                .or_else(|| resp.get("markdown"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        };

        let data = if let Some(ref schema) = params.schema {
            webclaw_llm::extract::extract_json(&llm_content, schema, chain, None)
                .await
                .map_err(|e| format!("LLM extraction failed: {e}"))?
        } else {
            let prompt = params.prompt.as_deref().unwrap();
            webclaw_llm::extract::extract_with_prompt(&llm_content, prompt, chain, None)
                .await
                .map_err(|e| format!("LLM extraction failed: {e}"))?
        };

        Ok(serde_json::to_string_pretty(&data).unwrap_or_default())
    }

    /// Summarize the content of a web page using an LLM.
    /// Falls back to the webclaw cloud API when no local LLM is available or bot protection is detected.
    #[tool]
    async fn summarize(
        &self,
        Parameters(params): Parameters<SummarizeParams>,
    ) -> Result<String, String> {
        validate_url(&params.url).await?;

        // No local LLM — fall back to cloud API directly
        if self.llm_chain.is_none() {
            let cloud = self.cloud.as_ref().ok_or(
                "No LLM providers available. Set OPENAI_API_KEY, ANTHROPIC_API_KEY, or WEBCLAW_API_KEY for cloud fallback.",
            )?;
            let mut body = json!({"url": params.url});
            if let Some(sentences) = params.max_sentences {
                body["max_sentences"] = json!(sentences);
            }
            let resp = cloud.post("summarize", body).await?;
            let summary = resp.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            if summary.is_empty() {
                return Ok(serde_json::to_string_pretty(&resp).unwrap_or_default());
            }
            return Ok(summary.to_string());
        }

        let chain = self.llm_chain.as_deref().unwrap();

        let llm_content = match self.smart_fetch_llm(&params.url).await? {
            SmartFetchResult::Local(extraction) | SmartFetchResult::Unrendered(extraction) => {
                webclaw_core::to_llm_text(&extraction, Some(&params.url))
            }
            SmartFetchResult::Cloud(resp) => format!(
                "Source URL: {}\n\n{}",
                params.url,
                resp.get("llm")
                    .or_else(|| resp.get("markdown"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            ),
        };

        webclaw_llm::summarize::summarize(&llm_content, params.max_sentences, chain, None)
            .await
            .map_err(|e| format!("Summarization failed: {e}"))
    }

    /// Compare the current content of a URL against a previous extraction snapshot, showing what changed.
    /// Automatically falls back to the webclaw cloud API when bot protection is detected.
    #[tool]
    async fn diff(&self, Parameters(params): Parameters<DiffParams>) -> Result<String, String> {
        validate_url(&params.url).await?;
        let previous: webclaw_core::ExtractionResult =
            serde_json::from_str(&params.previous_snapshot)
                .map_err(|e| format!("Failed to parse previous_snapshot JSON: {e}"))?;

        let result = cloud::smart_fetch(
            &self.fetch_client,
            self.cloud.as_ref(),
            &params.url,
            &[],
            &[],
            false,
            &["markdown"],
        )
        .await?;

        match result {
            SmartFetchResult::Local(current) | SmartFetchResult::Unrendered(current) => {
                let content_diff = webclaw_core::diff::diff(&previous, &current);
                Ok(serde_json::to_string_pretty(&content_diff).unwrap_or_default())
            }
            SmartFetchResult::Cloud(resp) => {
                // Extract markdown from the cloud response and build a minimal
                // ExtractionResult so we can compute the diff locally.
                let markdown = resp.get("markdown").and_then(|v| v.as_str()).unwrap_or("");

                if markdown.is_empty() {
                    return Err(
                        "Cloud API fallback returned no markdown content; cannot compute diff."
                            .into(),
                    );
                }

                let current = webclaw_core::ExtractionResult {
                    content: webclaw_core::Content {
                        markdown: markdown.to_string(),
                        plain_text: markdown.to_string(),
                        links: Vec::new(),
                        images: Vec::new(),
                        code_blocks: Vec::new(),
                        raw_html: None,
                    },
                    metadata: webclaw_core::Metadata {
                        title: None,
                        description: None,
                        author: None,
                        published_date: None,
                        language: None,
                        url: Some(params.url.clone()),
                        site_name: None,
                        image: None,
                        favicon: None,
                        word_count: markdown.split_whitespace().count(),
                    },
                    domain_data: None,
                    structured_data: Vec::new(),
                };

                let content_diff = webclaw_core::diff::diff(&previous, &current);
                Ok(serde_json::to_string_pretty(&content_diff).unwrap_or_default())
            }
        }
    }

    /// Extract brand identity (colors, fonts, logo, favicon) from a website's HTML and CSS.
    /// Automatically falls back to the webclaw cloud API when bot protection is detected.
    #[tool]
    async fn brand(&self, Parameters(params): Parameters<BrandParams>) -> Result<String, String> {
        validate_url(&params.url).await?;
        let fetch_result =
            tokio::time::timeout(LOCAL_FETCH_TIMEOUT, self.fetch_client.fetch(&params.url))
                .await
                .map_err(|_| format!("Fetch timed out after 30s for {}", params.url))?
                .map_err(|e| format!("Fetch failed: {e}"))?;

        // Check for bot protection before extracting brand
        if cloud::is_bot_protected(&fetch_result.html, &fetch_result.headers) {
            if let Some(ref c) = self.cloud {
                let resp = c
                    .post("brand", serde_json::json!({"url": params.url}))
                    .await?;
                return Ok(serde_json::to_string_pretty(&resp).unwrap_or_default());
            } else {
                return Err(format!(
                    "Bot protection detected on {}. Set WEBCLAW_API_KEY for automatic cloud bypass. \
                     Get a key at https://webclaw.io",
                    params.url
                ));
            }
        }

        let identity =
            webclaw_core::brand::extract_brand(&fetch_result.html, Some(&fetch_result.url));

        Ok(serde_json::to_string_pretty(&identity).unwrap_or_default())
    }

    /// Start a deep research investigation on a topic or question (the local twin of the hosted webclaw_research). Requires WEBCLAW_API_KEY.
    /// Returns `{job_id, status: "running"}` at once; call research_status with that job_id every 10-20 seconds until the status is completed or failed, which can take several minutes.
    /// A query researched before returns the saved result straight away without spending credits.
    #[tool]
    async fn research(
        &self,
        Parameters(params): Parameters<ResearchParams>,
    ) -> Result<String, String> {
        let cloud = self
            .cloud
            .as_ref()
            .ok_or("Research requires WEBCLAW_API_KEY. Get a key at https://webclaw.io")?;

        if let Some(cached) = load_cached_research(&research_dir(), &slugify(&params.query)) {
            info!(query = %params.query, "returning cached research");
            return Ok(cached);
        }

        let mut body = json!({ "query": params.query });
        if let Some(deep) = params.deep {
            body["deep"] = json!(deep);
        }
        if let Some(ref topic) = params.topic {
            body["topic"] = json!(topic);
        }

        let start_resp = cloud.post("research", body).await?;
        let job_id = start_resp
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or("Research API did not return a job ID")?;
        info!(job_id = %job_id, "research job started");
        Ok(serde_json::to_string_pretty(&json!({
            "job_id": job_id,
            "status": "running",
            "next": "call research_status with this job_id until status is completed or failed",
        }))
        .unwrap_or_default())
    }

    /// Check a research job started by research (the local twin of the hosted webclaw_research_status). Requires WEBCLAW_API_KEY.
    /// While the job runs it returns `{job_id, status}`; poll again in 10-20 seconds.
    /// Once completed it saves the full report to ~/.webclaw/research/ and returns the file paths, key findings and sources.
    #[tool]
    async fn research_status(
        &self,
        Parameters(params): Parameters<ResearchStatusParams>,
    ) -> Result<String, String> {
        let cloud = self
            .cloud
            .as_ref()
            .ok_or("Research requires WEBCLAW_API_KEY. Get a key at https://webclaw.io")?;
        let job_id = &params.job_id;
        if job_id.is_empty()
            || !job_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!("invalid research job id: {job_id}"));
        }
        let status_resp = cloud.get(&format!("research/{job_id}")).await?;
        research_reply(&research_dir(), job_id, &status_resp)
    }

    /// Show the webclaw cloud account behind WEBCLAW_API_KEY: plan, credits used, limit and remaining this billing period, bonus and purchased credits, research runs used and allowed, and the period dates. Calls that run locally spend no credits; scrape says when a call went through the cloud API.
    #[tool]
    async fn usage(&self, Parameters(_params): Parameters<UsageParams>) -> Result<String, String> {
        let cloud = self
            .cloud
            .as_ref()
            .ok_or("usage reads the webclaw cloud account, which needs WEBCLAW_API_KEY. Get a key at https://webclaw.io")?;
        let resp = cloud.get("usage").await?;
        Ok(serde_json::to_string_pretty(&resp).unwrap_or_default())
    }

    /// Search the web for a query and return structured results.
    ///
    /// Resolves the backend in priority order:
    /// 1. `SERPER_API_KEY` set → local Serper.dev search with the user's
    ///    own key (no hosted API needed). Supports `country`, `lang`, and
    ///    `scrape` (fetch + extract each result page).
    /// 2. else `WEBCLAW_API_KEY` set → the hosted webclaw search API.
    /// 3. else → an error explaining both options.
    #[tool]
    async fn search(&self, Parameters(params): Parameters<SearchParams>) -> Result<String, String> {
        // Local path: user's own Serper key. Preferred when present so the
        // tool works without the hosted API and without spending credits.
        if let Ok(serper_key) = std::env::var("SERPER_API_KEY")
            && !serper_key.trim().is_empty()
        {
            let opts = webclaw_fetch::SearchOptions {
                num_results: params.num_results.unwrap_or(5) as usize,
                country: params.country.clone(),
                lang: params.lang.clone(),
                scrape: params.scrape.unwrap_or(false),
            };
            let results = webclaw_fetch::search(
                self.fetch_client.as_ref(),
                &serper_key,
                &params.query,
                &opts,
            )
            .await
            .map_err(|e| format!("search error: {e}"))?;

            let mut output = format!("Found {} results:\n\n", results.len());
            for r in &results {
                output.push_str(&format!("{}. {}\n   {}\n", r.position, r.title, r.link));
                if !r.snippet.is_empty() {
                    output.push_str(&format!("   {}\n", r.snippet));
                }
                if let Some(ref content) = r.content {
                    output.push_str(&format!("\n{content}\n"));
                }
                output.push('\n');
            }
            return Ok(output);
        }

        // Hosted path: the webclaw cloud API.
        let cloud = self.cloud.as_ref().ok_or(
            "Search requires a search backend: set SERPER_API_KEY for local search \
             (get one free at serper.dev), or WEBCLAW_API_KEY for the hosted API.",
        )?;

        let mut body = json!({ "query": params.query });
        if let Some(num) = params.num_results {
            body["num_results"] = json!(num);
        }

        let resp = cloud.post("search", body).await?;

        // Format results for readability
        if let Some(results) = resp.get("results").and_then(|v| v.as_array()) {
            let mut output = format!("Found {} results:\n\n", results.len());
            for (i, result) in results.iter().enumerate() {
                let title = result.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let url = result.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let snippet = result
                    .get("snippet")
                    .or_else(|| result.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                output.push_str(&format!(
                    "{}. {}\n   {}\n   {}\n\n",
                    i + 1,
                    title,
                    url,
                    snippet
                ));
            }
            Ok(output)
        } else {
            // Fallback: return raw JSON if unexpected shape
            Ok(serde_json::to_string_pretty(&resp).unwrap_or_default())
        }
    }

    /// List every vertical extractor the server knows about. Returns a
    /// JSON array of `{name, label, description, url_patterns}` entries.
    /// Call this to discover what verticals are available before using
    /// `vertical_scrape`.
    #[tool]
    async fn list_extractors(
        &self,
        Parameters(_params): Parameters<ListExtractorsParams>,
    ) -> Result<String, String> {
        let catalog = webclaw_fetch::extractors::list();
        serde_json::to_string_pretty(&catalog)
            .map_err(|e| format!("failed to serialise extractor catalog: {e}"))
    }

    /// Run a vertical extractor by name and return typed JSON specific
    /// to the target site (title, price, rating, author, etc.), not
    /// generic markdown. Use `list_extractors` to discover available
    /// names. Example names: `reddit`, `github_repo`, `trustpilot_reviews`,
    /// `youtube_video`, `shopify_product`, `pypi`, `npm`, `arxiv`.
    ///
    /// Antibot-gated verticals (amazon_product, ebay_listing,
    /// etsy_listing, trustpilot_reviews) will automatically escalate to
    /// the webclaw cloud API when local fetch hits bot protection,
    /// provided `WEBCLAW_API_KEY` is set.
    #[tool]
    async fn vertical_scrape(
        &self,
        Parameters(params): Parameters<VerticalParams>,
    ) -> Result<String, String> {
        validate_url(&params.url).await?;
        // Use the cached Firefox client, not the default Chrome one.
        // Reddit's `.json` endpoint rejects the wreq-Chrome TLS
        // fingerprint with a 403 even from residential IPs (they
        // ship a fingerprint blocklist that includes common
        // browser-emulation libraries). The wreq-Firefox fingerprint
        // still passes, and Firefox is equally fine for every other
        // vertical in the catalog, so it's a strictly-safer default
        // for `vertical_scrape` than the generic `scrape` tool's
        // Chrome default. Matches the CLI `webclaw vertical`
        // subcommand which already uses Firefox.
        let client = self.firefox_or_build()?;
        let data =
            webclaw_fetch::extractors::dispatch_by_name(client.as_ref(), &params.name, &params.url)
                .await
                .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&data)
            .map_err(|e| format!("failed to serialise extractor output: {e}"))
    }
}

async fn scraped(
    result: SmartFetchResult,
    url: &str,
    query: Option<&str>,
    format: &str,
    sizes: Option<(usize, usize)>,
    cite_links: bool,
) -> Result<String, String> {
    match result {
        SmartFetchResult::Local(mut extraction) | SmartFetchResult::Unrendered(mut extraction) => {
            if let Some(query) = query {
                webclaw_core::focus_extraction(&mut extraction, query);
            }
            if cite_links {
                extraction = cited(extraction).await?;
            }
            if let Some((size, overlap)) = sizes {
                let (url, markdown) = (url.to_string(), extraction.content.markdown);
                return tokio::task::spawn_blocking(move || {
                    chunks_json(&[(&url, &markdown)], size, overlap)
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            Ok(format_page(*extraction, format, url))
        }
        SmartFetchResult::Cloud(mut resp) => {
            if let Some(query) = query {
                webclaw_fetch::cloud::focus_cloud_response(&mut resp, query);
            }
            if cite_links {
                let url = url.to_string();
                resp = tokio::task::spawn_blocking(move || {
                    webclaw_fetch::cloud::cite_cloud_response(&mut resp, Some(&url));
                    resp
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            if let Some((size, overlap)) = sizes {
                let markdown = resp
                    .get("markdown")
                    .or_else(|| resp.get("content")?.get("markdown"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let url = url.to_string();
                return tokio::task::spawn_blocking(move || {
                    chunks_json(&[(&url, &markdown)], size, overlap)
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            let content = resp
                .get(fetched_key(format))
                .or_else(|| resp.get("markdown"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if content.is_empty() {
                return Ok(serde_json::to_string_pretty(&resp).unwrap_or_default());
            }
            Ok(match js_results(&resp) {
                Some(results) => format!("{content}\n\njs_results:\n```json\n{results}\n```"),
                None => content.to_string(),
            })
        }
    }
}

pub(crate) fn js_results(resp: &serde_json::Value) -> Option<String> {
    resp.get("js_results")
        .and_then(|v| v.as_array())
        .filter(|r| !r.is_empty())
        .map(|r| serde_json::to_string_pretty(r).unwrap_or_default())
}

fn chunk_sizes(
    chunk: Option<usize>,
    overlap: Option<usize>,
) -> Result<Option<(usize, usize)>, String> {
    match (chunk, overlap) {
        (None, Some(_)) => Err("chunk_overlap works with chunk".into()),
        (Some(0), _) => Err("chunk must be at least 1 token".into()),
        (size, overlap) => Ok(size.map(|s| (s, overlap.unwrap_or(0)))),
    }
}

fn page_chunks(pages: &[(&str, &str)], size: usize, overlap: usize) -> Vec<webclaw_core::Chunk> {
    pages
        .iter()
        .flat_map(|(url, markdown)| {
            webclaw_core::chunk(markdown, size, overlap)
                .into_iter()
                .map(|mut c| {
                    c.url = Some(url.to_string());
                    c
                })
        })
        .collect()
}

fn chunks_json(pages: &[(&str, &str)], size: usize, overlap: usize) -> Result<String, String> {
    serde_json::to_string_pretty(&page_chunks(pages, size, overlap)).map_err(|e| e.to_string())
}

fn crawl_chunks_json(
    result: &webclaw_fetch::CrawlResult,
    size: usize,
    overlap: usize,
) -> Result<String, String> {
    let pages: Vec<(&str, &str)> = result
        .pages
        .iter()
        .filter_map(|p| {
            Some((
                p.url.as_str(),
                p.extraction.as_ref()?.content.markdown.as_str(),
            ))
        })
        .collect();
    let failed: Vec<serde_json::Value> = result
        .pages
        .iter()
        .filter_map(|p| Some(json!({ "url": p.url, "error": p.error.as_ref()? })))
        .collect();
    serde_json::to_string_pretty(&json!({
        "total": result.total,
        "ok": result.ok,
        "errors": result.errors,
        "skipped_by_robots": result.skipped_by_robots,
        "failed": failed,
        "chunks": page_chunks(&pages, size, overlap),
    }))
    .map_err(|e| e.to_string())
}

#[tool_handler]
impl ServerHandler for WebclawMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("webclaw-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(String::from(
                "Webclaw MCP server -- web content extraction for AI agents. \
                 Tools: scrape, select, screenshot, crawl, map, batch, extract, summarize, diff, brand, \
                 research, research_status, search, list_extractors, vertical_scrape, usage.",
            ))
    }
}

// ---------------------------------------------------------------------------
// Research file helpers
// ---------------------------------------------------------------------------

fn research_dir() -> std::path::PathBuf {
    let dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".webclaw")
        .join("research");
    std::fs::create_dir_all(&dir).ok();
    dir
}

fn slugify(query: &str) -> String {
    let s: String = query
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    // char-safe truncation: byte slicing panics if char 60 lands
    // mid-codepoint (multibyte queries, e.g. CJK / accented input).
    s.chars().take(60).collect()
}

fn research_reply(
    dir: &std::path::Path,
    job_id: &str,
    status_resp: &serde_json::Value,
) -> Result<String, String> {
    let status = status_resp
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    match status {
        "completed" => {
            let query = status_resp.get("query").and_then(|v| v.as_str());
            let slug = query.map_or_else(|| job_id.to_string(), slugify);
            let (report_path, json_path) = save_research(dir, &slug, status_resp);
            let mut response = json!({
                "status": "completed",
                "job_id": job_id,
                "query": query,
                "report_file": report_path,
                "json_file": json_path,
                "sources_count": status_resp.get("sources_count").and_then(|v| v.as_i64()).unwrap_or(0),
                "findings_count": status_resp.get("findings_count").and_then(|v| v.as_i64()).unwrap_or(0),
            });
            if let Some(findings) = status_resp.get("findings") {
                response["findings"] = findings.clone();
            }
            if let Some(sources) = status_resp.get("sources") {
                response["sources"] = sources.clone();
            }
            Ok(serde_json::to_string_pretty(&response).unwrap_or_default())
        }
        "failed" => {
            let error = status_resp
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            Err(format!("Research job failed: {error}"))
        }
        _ => Ok(serde_json::to_string_pretty(&json!({
            "job_id": job_id,
            "status": status,
            "next": "still running: call research_status again in 10-20 seconds",
        }))
        .unwrap_or_default()),
    }
}

/// Check for a cached research result. Returns the compact response if found.
fn load_cached_research(dir: &std::path::Path, slug: &str) -> Option<String> {
    let json_path = dir.join(format!("{slug}.json"));
    let report_path = dir.join(format!("{slug}.md"));

    if !json_path.exists() || !report_path.exists() {
        return None;
    }

    let json_str = std::fs::read_to_string(&json_path).ok()?;
    let data: serde_json::Value = serde_json::from_str(&json_str).ok()?;

    // Build compact response from cache
    let mut response = json!({
        "status": "completed",
        "cached": true,
        "query": data.get("query").cloned().unwrap_or(json!("")),
        "report_file": report_path.to_string_lossy(),
        "json_file": json_path.to_string_lossy(),
        "sources_count": data.get("sources_count").cloned().unwrap_or(json!(0)),
        "findings_count": data.get("findings_count").cloned().unwrap_or(json!(0)),
    });

    if let Some(findings) = data.get("findings") {
        response["findings"] = findings.clone();
    }
    if let Some(sources) = data.get("sources") {
        response["sources"] = sources.clone();
    }

    Some(serde_json::to_string_pretty(&response).unwrap_or_default())
}

/// Save research result to disk. Returns (report_path, json_path) as strings.
fn save_research(dir: &std::path::Path, slug: &str, data: &serde_json::Value) -> (String, String) {
    let json_path = dir.join(format!("{slug}.json"));
    let report_path = dir.join(format!("{slug}.md"));

    // Save full JSON
    if let Ok(json_str) = serde_json::to_string_pretty(data) {
        std::fs::write(&json_path, json_str).ok();
    }

    // Save report as markdown
    if let Some(report) = data.get("report").and_then(|v| v.as_str()) {
        std::fs::write(&report_path, report).ok();
    }

    (
        report_path.to_string_lossy().to_string(),
        json_path.to_string_lossy().to_string(),
    )
}

fn check_select(params: &SelectParams) -> Result<Option<webclaw_core::TextMatch>, String> {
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

fn pick(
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

#[cfg(test)]
mod tests {
    use super::{check_select, citations, slugify};
    use serde_json::json;

    #[cfg(feature = "browser")]
    #[test]
    fn javascript_in_a_persistent_profile_needs_the_operator_opt_in() {
        let js = [json!({"type": "executeJavascript", "code": "document.cookie"})];
        let click = [json!({"type": "click", "selector": "a"})];
        assert!(super::parse_actions(Some(&js), true, false).is_err());
        assert!(super::parse_actions(Some(&js), true, true).is_ok());
        assert!(super::parse_actions(Some(&js), false, false).is_ok());
        assert!(super::parse_actions(Some(&click), true, false).is_ok());
    }

    #[test]
    fn only_a_build_without_a_browser_flags_an_unrendered_page() {
        use webclaw_fetch::cloud::SmartFetchResult;
        let page = || {
            Box::new(
                webclaw_core::extract("<html><body><h1>Quotes</h1></body></html>", None).unwrap(),
            )
        };
        assert_eq!(
            super::unrendered_notice(&SmartFetchResult::Local(page())),
            None
        );
        let notice = super::unrendered_notice(&SmartFetchResult::Unrendered(page()));
        if cfg!(feature = "browser") {
            assert_eq!(notice, None);
        } else {
            let notice = notice.unwrap();
            assert!(
                !notice.contains('\n')
                    && notice.contains("JavaScript")
                    && notice.contains("WEBCLAW_API_KEY")
                    && notice.contains("--features browser"),
                "{notice}"
            );
        }
    }

    #[cfg(not(feature = "browser"))]
    const PAGE: &str = "http://93.184.215.14/js/";

    #[cfg(not(feature = "browser"))]
    fn mcp(cloud: Option<webclaw_fetch::cloud::CloudClient>) -> super::WebclawMcp {
        let config = webclaw_fetch::FetchConfig::default();
        super::WebclawMcp {
            tool_router: super::WebclawMcp::tool_router(),
            fetch_client: std::sync::Arc::new(
                webclaw_fetch::FetchClient::new(config.clone()).unwrap(),
            ),
            fetch_config: config,
            firefox_client: Default::default(),
            llm_chain: None,
            cloud,
        }
    }

    #[cfg(not(feature = "browser"))]
    async fn hosted_stub(
        reply: serde_json::Value,
    ) -> (
        webclaw_fetch::cloud::CloudClient,
        tokio::task::JoinHandle<(String, serde_json::Value)>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let served = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            let (head, body) = loop {
                let n = socket.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break (head.to_string(), body.to_string());
                    }
                }
            };
            let reply = reply.to_string();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            (
                head.lines().next().unwrap().to_string(),
                serde_json::from_str(&body).unwrap_or_default(),
            )
        });
        (
            webclaw_fetch::cloud::CloudClient::with_key_and_base("test-key", base),
            served,
        )
    }

    #[cfg(not(feature = "browser"))]
    #[test]
    fn vertical_scrape_client_carries_the_cloud_client() {
        let cloud =
            webclaw_fetch::cloud::CloudClient::with_key_and_base("k", "http://127.0.0.1:9/v1");
        assert!(
            mcp(Some(cloud))
                .firefox_or_build()
                .unwrap()
                .cloud()
                .is_some()
        );
        assert!(mcp(None).firefox_or_build().unwrap().cloud().is_none());
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn research_returns_the_job_id_without_waiting() {
        use rmcp::handler::server::wrapper::Parameters;
        let (cloud, served) = hosted_stub(json!({"id": "job-1", "status": "running"})).await;
        let out = mcp(Some(cloud))
            .research(Parameters(
                serde_json::from_value(json!({"query": "uncached research start probe 5c1e"}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        let (request_line, body) = served.await.unwrap();
        assert_eq!(request_line, "POST /v1/research HTTP/1.1");
        assert_eq!(body["query"], "uncached research start probe 5c1e");
        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["job_id"], "job-1");
        assert_eq!(out["status"], "running");
    }

    #[test]
    fn research_reply_saves_a_completed_job_and_passes_through_a_running_one() {
        let dir = std::env::temp_dir().join(format!("webclaw-research-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let running = super::research_reply(&dir, "job-1", &json!({"status": "running"})).unwrap();
        assert!(running.contains("\"running\""));
        let done = super::research_reply(
            &dir,
            "job-1",
            &json!({"status": "completed", "query": "Rust MCP", "report": "# Report", "findings_count": 2}),
        )
        .unwrap();
        let done: serde_json::Value = serde_json::from_str(&done).unwrap();
        assert_eq!(done["findings_count"], 2);
        assert_eq!(
            std::fs::read_to_string(dir.join("rust-mcp.md")).unwrap(),
            "# Report"
        );
        assert!(super::research_reply(&dir, "job-1", &json!({"status": "failed"})).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn render_always_goes_to_the_hosted_api_without_a_browser() {
        use rmcp::handler::server::wrapper::Parameters;
        let (cloud, served) = hosted_stub(json!({
            "url": PAGE,
            "markdown": "# Quotes\n\nA rendered quote.",
            "js_results": [10],
        }))
        .await;
        let out = mcp(Some(cloud))
            .scrape(Parameters(
                serde_json::from_value(json!({
                    "url": PAGE,
                    "render": "always",
                    "actions": [{"type": "executeJavascript", "code": "10"}],
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let (request_line, body) = served.await.unwrap();
        assert_eq!(request_line, "POST /v1/scrape HTTP/1.1");
        assert_eq!(body["url"], PAGE);
        assert_eq!(
            body["actions"],
            json!([{"type": "executeJavascript", "code": "10"}])
        );
        let out = serde_json::to_value(&out).unwrap();
        assert_eq!(out["content"].as_array().unwrap().len(), 2, "{out}");
        let text = out["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("A rendered quote.") && text.contains("js_results"),
            "{text}"
        );
        assert_eq!(out["content"][1]["text"], super::CLOUD_NOTICE);
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn usage_returns_the_cloud_balance_and_needs_a_key() {
        use rmcp::handler::server::wrapper::Parameters;
        let (cloud, served) =
            hosted_stub(json!({"credits_used": 12, "credits_remaining": 488})).await;
        let out = mcp(Some(cloud))
            .usage(Parameters(super::UsageParams {}))
            .await
            .unwrap();
        let (request_line, _) = served.await.unwrap();
        assert_eq!(request_line, "GET /v1/usage HTTP/1.1");
        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["credits_remaining"], 488);
        let err = mcp(None)
            .usage(Parameters(super::UsageParams {}))
            .await
            .unwrap_err();
        assert!(err.contains("WEBCLAW_API_KEY"), "{err}");
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn crawl_and_map_pass_path_patterns_to_the_url_filter() {
        use rmcp::handler::server::wrapper::Parameters;
        let long = format!("/{}", "a".repeat(2000));
        for key in ["include_paths", "exclude_paths"] {
            let params = json!({"url": PAGE, key: [long]});
            let crawl = mcp(None)
                .crawl(Parameters(serde_json::from_value(params.clone()).unwrap()))
                .await
                .unwrap_err();
            assert!(crawl.contains("glob pattern exceeds"), "{key}: {crawl}");
            let map = mcp(None)
                .map(Parameters(serde_json::from_value(params).unwrap()))
                .await
                .unwrap_err();
            assert!(
                map.contains("invalid include or exclude path pattern"),
                "{key}: {map}"
            );
        }
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn screenshots_go_to_the_hosted_api_without_a_browser() {
        use rmcp::handler::server::wrapper::Parameters;
        let (cloud, served) = hosted_stub(json!({
            "url": PAGE,
            "markdown": "# Quotes",
            "screenshot": "data:image/png;base64,iVBORw0KGgo=",
        }))
        .await;
        let out = mcp(Some(cloud))
            .screenshot(Parameters(
                serde_json::from_value(json!({"url": PAGE, "full_page": true})).unwrap(),
            ))
            .await
            .unwrap();
        let (_, body) = served.await.unwrap();
        assert_eq!(body["screenshot"], true);
        assert_eq!(
            body["actions"],
            json!([{"type": "screenshot", "fullPage": true}])
        );
        let out = serde_json::to_value(&out).unwrap();
        assert_eq!(out["content"][0]["mimeType"], "image/png");
        let jpeg =
            || Parameters(serde_json::from_value(json!({"url": PAGE, "format": "jpeg"})).unwrap());
        assert_eq!(
            mcp(None).screenshot(jpeg()).await.unwrap_err(),
            crate::hosted::NO_BROWSER
        );
        let keyed =
            webclaw_fetch::cloud::CloudClient::with_key_and_base("k", "http://127.0.0.1:9/v1");
        assert_eq!(
            mcp(Some(keyed)).screenshot(jpeg()).await.unwrap_err(),
            crate::hosted::PNG_ONLY
        );
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn a_failed_hosted_step_fails_the_call_with_its_number() {
        use rmcp::handler::server::wrapper::Parameters;
        let performed = json!([
            {"action": "waitForSelector", "success": true},
            {"action": "click", "success": false, "error": "no element matches #more"},
        ]);
        let (cloud, _served) = hosted_stub(json!({
            "url": PAGE,
            "markdown": "# Quotes",
            "actions_performed": performed,
        }))
        .await;
        let err = mcp(Some(cloud))
            .scrape(Parameters(
                serde_json::from_value(json!({
                    "url": PAGE,
                    "wait_for": ".quote",
                    "actions": [{"type": "click", "selector": "#more"}],
                }))
                .unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(
            err.contains("step 1") && err.contains("no element matches #more"),
            "{err}"
        );
        let (cloud, _served) = hosted_stub(json!({
            "url": PAGE,
            "screenshot": "data:image/png;base64,iVBORw0KGgo=",
            "actions_performed": [{"action": "click", "success": false, "error": "gone"}],
        }))
        .await;
        let err = mcp(Some(cloud))
            .screenshot(Parameters(
                serde_json::from_value(json!({
                    "url": PAGE,
                    "actions": [{"type": "click", "selector": "#more"}],
                }))
                .unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(err.contains("step 1") && err.contains("gone"), "{err}");
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn hosted_chunks_ask_for_the_markdown_they_are_cut_from() {
        use rmcp::handler::server::wrapper::Parameters;
        let (cloud, served) = hosted_stub(json!({
            "url": PAGE,
            "markdown": "# Quotes\n\nA rendered quote.",
        }))
        .await;
        let out = mcp(Some(cloud))
            .scrape(Parameters(
                serde_json::from_value(json!({
                    "url": PAGE,
                    "render": "always",
                    "format": "llm",
                    "chunk": 100,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let (_, body) = served.await.unwrap();
        assert_eq!(body["formats"], json!(["markdown"]));
        let out = serde_json::to_value(&out).unwrap();
        let text = out["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("A rendered quote."), "{text}");
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn raw_html_refuses_chunk_and_citations_which_work_on_markdown() {
        use rmcp::handler::server::wrapper::Parameters;
        for extra in [json!({"chunk": 100}), json!({"citations": true})] {
            let mut args = json!({"url": PAGE, "format": "raw_html"});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let err = mcp(None)
                .scrape(Parameters(serde_json::from_value(args).unwrap()))
                .await
                .unwrap_err();
            assert!(
                err.contains("raw_html") || err.contains("citations"),
                "{err}"
            );
        }
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn raw_html_asks_the_hosted_api_for_the_page_html_and_returns_it() {
        use rmcp::handler::server::wrapper::Parameters;
        let html = "<html><head><meta property=\"product:price:amount\" content=\"19.90\"></head><body><h1>Lamp</h1></body></html>";
        let (cloud, served) = hosted_stub(json!({
            "url": PAGE,
            "markdown": "# Lamp",
            "rawHtml": html,
        }))
        .await;
        let out = mcp(Some(cloud))
            .scrape(Parameters(
                serde_json::from_value(json!({
                    "url": PAGE,
                    "render": "always",
                    "format": "raw_html",
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let (_, body) = served.await.unwrap();
        assert_eq!(body["formats"], json!(["rawHtml"]));
        let out = serde_json::to_value(&out).unwrap();
        assert_eq!(out["content"][0]["text"], html);
    }

    #[test]
    fn the_raw_html_format_returns_the_page_html() {
        let mut page =
            webclaw_core::extract("<html><body><h1>Lamp</h1></body></html>", None).unwrap();
        page.content.raw_html = Some("<html><body><h1>Lamp</h1></body></html>".into());
        assert_eq!(
            super::format_page(page, "raw_html", "https://example.com/"),
            "<html><body><h1>Lamp</h1></body></html>"
        );
    }

    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn rendering_without_a_key_or_a_browser_says_how_to_get_it() {
        use rmcp::handler::server::wrapper::Parameters;
        let err = mcp(None)
            .scrape(Parameters(
                serde_json::from_value(json!({"url": PAGE, "render": "always"})).unwrap(),
            ))
            .await
            .unwrap_err();
        assert_eq!(err, crate::hosted::NO_BROWSER);
    }

    #[test]
    fn citation_refusals_name_the_formats_each_tool_takes() {
        let batch = citations(Some(true), "text", false, "batch").unwrap_err();
        assert!(
            batch.contains("markdown format") && !batch.contains("json"),
            "{batch}"
        );
        assert!(citations(Some(true), "raw_html", false, "scrape").is_err());
        let scrape = citations(Some(true), "llm", false, "scrape").unwrap_err();
        assert!(scrape.contains("markdown or json format"), "{scrape}");
        assert_eq!(citations(None, "text", true, "crawl"), Ok(false));
    }

    #[test]
    fn pdf_options_go_with_the_pdf_format_only() {
        use super::Capture;
        let capture = |params: serde_json::Value| {
            let mut params = params;
            params["url"] = "https://example.com".into();
            super::capture(&serde_json::from_value(params).unwrap())
        };
        assert_eq!(
            capture(
                serde_json::json!({"format": "pdf", "paper": "a4", "print_background": "true"})
            ),
            Ok(Capture::Pdf {
                a4: true,
                print_background: true
            })
        );
        assert_eq!(
            capture(serde_json::json!({"format": "mhtml"})),
            Ok(Capture::Mhtml)
        );
        assert_eq!(
            capture(serde_json::json!({"format": "jpeg", "full_page": true})),
            Ok(Capture::Image {
                full_page: true,
                jpeg: true
            })
        );
        for refused in [
            serde_json::json!({"format": "pdf", "full_page": true}),
            serde_json::json!({"format": "pdf", "paper": "a3"}),
            serde_json::json!({"paper": "a4"}),
            serde_json::json!({"format": "png", "print_background": true}),
            serde_json::json!({"format": "gif"}),
            serde_json::json!({"format": "mhtml", "full_page": true}),
            serde_json::json!({"format": "mhtml", "paper": "a4"}),
            serde_json::json!({"format": "mhtml", "print_background": true}),
        ] {
            assert!(capture(refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn chunk_overlap_needs_chunk_and_chunk_needs_a_size() {
        assert!(super::chunk_sizes(None, Some(10)).is_err());
        assert!(super::chunk_sizes(Some(0), None).is_err());
        assert_eq!(super::chunk_sizes(None, None), Ok(None));
        assert_eq!(super::chunk_sizes(Some(64), None), Ok(Some((64, 0))));
    }

    #[test]
    fn crawl_chunks_keep_the_counts_and_the_failed_pages() {
        let page = |url: &str, html: Option<&str>| webclaw_fetch::PageResult {
            url: url.into(),
            depth: 0,
            extraction: html.map(|h| webclaw_core::extract(h, Some(url)).unwrap()),
            error: html.is_none().then(|| "HTTP 500".to_string()),
            elapsed: std::time::Duration::ZERO,
            relevance: None,
        };
        let result = webclaw_fetch::CrawlResult {
            pages: vec![
                page(
                    "https://a.test/",
                    Some(
                        "<html><body><article><h1>A</h1><p>First page text that is long enough to keep.</p></article></body></html>",
                    ),
                ),
                page("https://a.test/broken", None),
            ],
            total: 2,
            ok: 1,
            errors: 1,
            skipped_by_robots: 0,
            elapsed_secs: 0.5,
            visited: Default::default(),
            remaining_frontier: Vec::new(),
        };
        let out: serde_json::Value =
            serde_json::from_str(&super::crawl_chunks_json(&result, 100, 0).unwrap()).unwrap();
        assert_eq!(
            (
                out["total"].as_u64(),
                out["ok"].as_u64(),
                out["errors"].as_u64()
            ),
            (Some(2), Some(1), Some(1))
        );
        assert_eq!(out["failed"][0]["url"], "https://a.test/broken");
        assert_eq!(out["failed"][0]["error"], "HTTP 500");
        assert_eq!(out["chunks"][0]["url"], "https://a.test/");
    }

    #[test]
    fn chunks_json_tags_every_chunk_with_its_page() {
        let out = super::chunks_json(
            &[
                ("https://a.test/", "# A\n\nOne."),
                ("https://b.test/", "# B\n\nTwo."),
            ],
            100,
            0,
        )
        .unwrap();
        let chunks: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(chunks[0]["url"], "https://a.test/");
        assert_eq!(chunks[1]["url"], "https://b.test/");
        assert_eq!(chunks[1]["index"], 0);
        assert_eq!(chunks[1]["heading_path"][0], "B");
    }

    #[test]
    fn an_unknown_block_type_is_refused_with_or_without_a_browser() {
        let mut config = webclaw_fetch::FetchConfig::default();
        assert!(super::apply_render(&mut config, None, None, Some("bogus"), None).is_err());
        assert!(super::apply_render(&mut config, None, None, Some("images,fonts"), None).is_ok());
    }

    #[test]
    fn every_browser_name_picks_its_profile() {
        use webclaw_fetch::BrowserProfile;
        for (name, expected) in [
            (None, BrowserProfile::Chrome),
            (Some("chrome"), BrowserProfile::Chrome),
            (Some("chrome-macos"), BrowserProfile::ChromeMacos),
            (Some("firefox"), BrowserProfile::Firefox),
            (Some("safari"), BrowserProfile::Safari),
            (Some("safari-ios"), BrowserProfile::SafariIos),
            (Some("edge"), BrowserProfile::Edge),
            (Some("random"), BrowserProfile::Random),
        ] {
            let picked = super::parse_browser(name).unwrap();
            assert_eq!(format!("{picked:?}"), format!("{expected:?}"), "{name:?}");
        }
        let err = super::parse_browser(Some("opera")).unwrap_err();
        assert!(err.contains("opera") && err.contains("safari-ios"), "{err}");
    }

    #[test]
    fn tool_catalog_excludes_lead_and_preserves_the_supported_tools() {
        let mut names: Vec<_> = super::WebclawMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "batch",
                "brand",
                "crawl",
                "diff",
                "extract",
                "list_extractors",
                "map",
                "research",
                "research_status",
                "scrape",
                "screenshot",
                "search",
                "select",
                "summarize",
                "usage",
                "vertical_scrape",
            ]
        );
    }

    #[test]
    fn every_tool_requires_only_its_non_optional_fields() {
        let mut required: Vec<(String, Vec<String>)> = super::WebclawMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| {
                let fields = tool
                    .input_schema
                    .get("required")
                    .and_then(|r| r.as_array())
                    .map(|r| r.iter().map(|f| f.as_str().unwrap().to_string()).collect())
                    .unwrap_or_default();
                (tool.name.into_owned(), fields)
            })
            .collect();
        required.sort();
        let expected: Vec<(String, Vec<String>)> = [
            ("batch", &["urls"][..]),
            ("brand", &["url"]),
            ("crawl", &["url"]),
            ("diff", &["url", "previous_snapshot"]),
            ("extract", &["url"]),
            ("list_extractors", &[]),
            ("map", &["url"]),
            ("research", &["query"]),
            ("research_status", &["job_id"]),
            ("scrape", &["url"]),
            ("screenshot", &["url"]),
            ("search", &["query"]),
            ("select", &["url"]),
            ("summarize", &["url"]),
            ("usage", &[]),
            ("vertical_scrape", &["name", "url"]),
        ]
        .iter()
        .map(|(name, fields)| {
            (
                name.to_string(),
                fields.iter().map(|f| f.to_string()).collect(),
            )
        })
        .collect();
        assert_eq!(required, expected);
    }

    #[test]
    fn slugify_multibyte_query_does_not_panic() {
        // Byte-slicing s[..60] would panic mid-codepoint on multibyte
        // alphanumerics; char-safe truncation must not.
        let q = "日本語のクエリ".repeat(20); // long, 3-byte chars
        let s = slugify(&q);
        assert!(
            s.chars().count() <= 60,
            "slug too long: {}",
            s.chars().count()
        );
    }

    #[test]
    fn slugify_ascii_unchanged_under_limit() {
        assert_eq!(slugify("Hello World Query"), "hello-world-query");
    }

    #[test]
    fn slugify_caps_long_ascii_at_60_chars() {
        let s = slugify(&"word ".repeat(40));
        assert!(s.len() <= 60);
    }

    #[test]
    fn select_options_are_checked_before_anything_runs() {
        let check = |args: serde_json::Value| {
            check_select(&serde_json::from_value(args).unwrap()).map(|text| text.is_some())
        };
        let url = "https://example.com/";
        let err =
            check(serde_json::json!({"url": url, "selector": "a", "regex": "("})).unwrap_err();
        assert!(err.contains("exactly one"), "{err}");
        assert!(check(serde_json::json!({"url": url, "regex": "x", "exact": true})).is_err());
        assert!(check(serde_json::json!({"url": url, "selector": "a", "exact": true})).is_err());
        assert!(
            check(serde_json::json!({"url": url, "selector": "a", "case_sensitive": true}))
                .is_err()
        );
        assert!(check(serde_json::json!({"url": url, "text": "a", "fields": {"x": "b"}})).is_err());
        assert_eq!(
            check(serde_json::json!({"url": url, "text": "a", "exact": true})),
            Ok(true)
        );
        assert_eq!(
            check(serde_json::json!({"url": url, "selector": "a", "similar": true})),
            Ok(false)
        );
        assert_eq!(
            check(serde_json::json!({"url": url, "tables": true})),
            Ok(false)
        );
        assert_eq!(
            check(serde_json::json!({"url": url, "selector": "a", "tables": false})),
            Ok(false)
        );
        for (extra, word) in [
            (serde_json::json!({"selector": "a"}), "exactly one"),
            (serde_json::json!({"xpath": "//a"}), "exactly one"),
            (serde_json::json!({"text": "a"}), "exactly one"),
            (serde_json::json!({"regex": "a"}), "exactly one"),
            (serde_json::json!({"similar": true}), "similar"),
            (serde_json::json!({"fields": {"x": "b"}}), "fields"),
            (serde_json::json!({"exact": true}), "exact"),
            (
                serde_json::json!({"case_sensitive": true}),
                "case_sensitive",
            ),
        ] {
            let mut args = serde_json::json!({"url": url, "tables": true});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let err = check(args).unwrap_err();
            assert!(err.contains(word), "{extra} -> {err}");
        }
    }
}

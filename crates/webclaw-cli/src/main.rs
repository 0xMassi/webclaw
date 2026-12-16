//! CLI entry point -- wires webclaw-core, webclaw-fetch, and webclaw-llm into a single command.
//! Submodules own argument parsing (`args`), formatting (`output`), WARC/cache I/O (`warc_io`),
//! watch/webhooks (`watch`), LLM commands (`llm_cmd`), and benchmarking (`bench`).
mod args;
mod bench;
mod llm_cmd;
mod output;
mod warc_io;
mod watch;

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;
use tracing_subscriber::EnvFilter;
#[cfg(test)]
use webclaw_core::Metadata;
use webclaw_core::{ExtractionOptions, ExtractionResult, extract_with_options};
use webclaw_fetch::{
    CrawlConfig, Crawler, FetchClient, FetchConfig, FetchResult, PageResult, PageSink,
};

use args::*;
use llm_cmd::*;
use output::*;
use warc_io::*;
use watch::*;

fn init_logging(verbose: bool) {
    // html5ever / markup5ever / selectors emit WARN on common real-world HTML
    // quirks. They are rarely actionable for CLI users, so keep them quiet by
    // default while still allowing WEBCLAW_LOG to override the filter.
    let default = "warn,html5ever=error,markup5ever=error,selectors=error";
    let filter = if verbose {
        EnvFilter::new("webclaw=debug,html5ever=error,markup5ever=error,selectors=error")
    } else {
        EnvFilter::try_from_env("WEBCLAW_LOG").unwrap_or_else(|_| EnvFilter::new(default))
    };

    // Logs go to stderr, never stdout: stdout carries the actual result
    // (markdown / JSON / URL list). A stray WARN on stdout corrupts
    // machine-readable output — e.g. `--map --format json` piped to a parser.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

/// Build FetchConfig from CLI flags.
///
/// `--proxy` sets a single static proxy (no rotation).
/// `--proxy-file` loads a pool of proxies and rotates per-request.
/// `--proxy` takes priority: if both are set, only the single proxy is used.
pub(crate) fn build_fetch_config(cli: &Cli) -> FetchConfig {
    let (proxy, proxy_pool) = if cli.proxy.is_some() {
        (cli.proxy.clone(), Vec::new())
    } else if let Some(ref path) = cli.proxy_file {
        match webclaw_fetch::parse_proxy_file(path) {
            Ok(pool) => (None, pool),
            Err(e) => {
                eprintln!("warning: {e}");
                (None, Vec::new())
            }
        }
    } else {
        (None, Vec::new())
    };

    let mut headers = std::collections::HashMap::from([(
        "Accept-Language".to_string(),
        "en-US,en;q=0.9".to_string(),
    )]);

    for h in &cli.headers {
        if let Some((key, val)) = h.split_once(':') {
            headers.insert(key.trim().to_string(), val.trim().to_string());
        }
    }

    if let Some(ref cookie) = cli.cookie {
        headers.insert("Cookie".to_string(), cookie.clone());
    }

    if let Some(ref path) = cli.cookie_file {
        match parse_cookie_file(path) {
            Ok(cookie_str) => {
                if let Some(existing) = headers.get("Cookie") {
                    headers.insert("Cookie".to_string(), format!("{existing}; {cookie_str}"));
                } else {
                    headers.insert("Cookie".to_string(), cookie_str);
                }
            }
            Err(e) => {
                eprintln!("error: failed to parse cookie file: {e}");
                exit(1);
            }
        }
    }

    #[allow(unused_mut)]
    let mut config = FetchConfig {
        browser: cli.browser.clone().into(),
        proxy,
        proxy_pool,
        timeout: std::time::Duration::from_secs(cli.timeout),
        pdf_mode: cli.pdf_mode.clone().into(),
        headers,
        cache: cli.cache.then(cache_dir),
        archive: cli.warc.as_deref().map(warc_archive),
        ..Default::default()
    };
    #[cfg(feature = "browser")]
    if cli.render != RenderMode::Never {
        config.render = Some(webclaw_fetch::render::RenderConfig {
            pool: render_pool(cli, &config),
            always: cli.render == RenderMode::Always,
            wait_for: cli.wait_for.clone(),
            block: cli.block.unwrap_or_default(),
            solve: cli.solve,
        });
    }
    config
}

#[cfg(feature = "browser")]
fn render_pool(cli: &Cli, config: &FetchConfig) -> Arc<webclaw_fetch::render::RenderPool> {
    use webclaw_fetch::render::RenderPool;
    static PROFILE_POOL: std::sync::OnceLock<Arc<RenderPool>> = std::sync::OnceLock::new();
    let build = || {
        let pool = RenderPool::new(
            browser_source(cli, config),
            std::time::Duration::from_secs(cli.timeout),
        );
        if let Some(cookie) = config.headers.get("Cookie") {
            for (url, _) in collect_urls(cli).unwrap_or_default() {
                pool.save_cookies(&url, cookie);
            }
        }
        Arc::new(pool)
    };
    match cli.browser_profile {
        Some(_) => PROFILE_POOL.get_or_init(build).clone(),
        None => build(),
    }
}

#[cfg(feature = "browser")]
fn browser_source(cli: &Cli, config: &FetchConfig) -> webclaw_fetch::render::BrowserSource {
    use webclaw_fetch::render::BrowserSource;
    match &cli.cdp_url {
        Some(endpoint) => BrowserSource::Connect(endpoint.clone()),
        None => BrowserSource::launch_for(config).with_profile(cli.browser_profile.clone()),
    }
}
pub(crate) async fn close_browser(config: &FetchConfig) {
    #[cfg(feature = "browser")]
    if let Some(render) = &config.render {
        render.pool.close().await;
    }
    let _ = config;
}
pub(crate) fn build_extraction_options(cli: &Cli) -> ExtractionOptions {
    ExtractionOptions {
        include_selectors: cli
            .include
            .as_deref()
            .map(|s| s.split(',').map(|s| s.trim().to_string()).collect())
            .unwrap_or_default(),
        exclude_selectors: cli
            .exclude
            .as_deref()
            .map(|s| s.split(',').map(|s| s.trim().to_string()).collect())
            .unwrap_or_default(),
        only_main_content: cli.only_main_content,
        include_raw_html: cli.raw_html || matches!(cli.format, OutputFormat::Html),
        cancel: None,
    }
}

/// Normalize a URL: prepend `https://` if no scheme is present.
fn normalize_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    }
}

/// M14: detect URLs that look truncated by the shell (e.g. an unquoted URL
/// that the shell split on `&` or `?`). Returns `true` when:
///   - the URL ends with `&` (a trailing param separator suggests the next
///     param was lopped off), OR
///   - the URL contains `?` but no `=` after it (a query with bare keys is
///     rare; usually a real query has at least one `=`).
///
/// Informational only — caller decides whether to warn / abort. This is a
/// heuristic; legitimate URLs with bare-key queries will trigger a false
/// positive (suppressible via `--url-encoded`).
fn looks_truncated(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.ends_with('&') {
        return true;
    }
    if let Some((_before, after_q)) = trimmed.split_once('?') {
        // Trim a trailing fragment so `?#section` etc. doesn't mask the check.
        let query_part = after_q.split('#').next().unwrap_or(after_q);
        if !query_part.contains('=') {
            return true;
        }
    }
    false
}
/// Collect all URLs from positional args + --urls-file, normalizing bare domains.
///
/// Returns `(url, optional_custom_filename)` pairs. Custom filenames come from
/// CSV-style lines in `--urls-file`: `url,filename`. Plain lines (no comma) get
/// `None` so the caller auto-generates the filename from the URL.
fn collect_urls(cli: &Cli) -> Result<Vec<(String, Option<String>)>, String> {
    let mut entries: Vec<(String, Option<String>)> =
        cli.urls.iter().map(|u| (normalize_url(u), None)).collect();

    if let Some(ref path) = cli.urls_file {
        let content =
            std::fs::read_to_string(path).map_err(|e| format!("failed to read {path}: {e}"))?;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((url_part, name_part)) = trimmed.split_once(',') {
                let name = name_part.trim();
                let custom = if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                };
                entries.push((normalize_url(url_part.trim()), custom));
            } else {
                entries.push((normalize_url(trimmed), None));
            }
        }
    }

    Ok(entries)
}

/// When `--urls-file` supplies exactly one URL and no positional URL was given,
/// treat it like a single positional URL so a one-line file behaves identically
/// to `webclaw <url>` (stdout, `--output-dir`, cloud fallback, `--raw-html`,
/// `--diff`, LLM paths). Without this the lone file URL gives `entries.len() == 1`,
/// which the batch gates skip, and the single path then finds an empty `cli.urls`
/// and errors "no input provided". See issue #86.
fn backfill_single_file_url(urls: &mut Vec<String>, entries: &[(String, Option<String>)]) {
    if urls.is_empty() && entries.len() == 1 {
        urls.push(entries[0].0.clone());
    }
}

/// Result that can be either a local extraction or a cloud API JSON response.
pub(crate) enum FetchOutput {
    Local(Box<ExtractionResult>, Vec<serde_json::Value>),
    Cloud(serde_json::Value),
}

impl FetchOutput {
    /// Get the local ExtractionResult, or try to parse it from the cloud response.
    fn into_extraction(self) -> Result<ExtractionResult, String> {
        match self {
            FetchOutput::Local(r, js_results) => {
                print_script_results(&js_results);
                Ok(*r)
            }
            FetchOutput::Cloud(resp) => {
                // Cloud response has an "extraction" field with the full ExtractionResult
                resp.get("extraction")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .or_else(|| serde_json::from_value(resp.clone()).ok())
                    .ok_or_else(|| "could not parse extraction from cloud response".to_string())
            }
        }
    }
}

/// Operations that consume ExtractionResult need the complete cloud JSON payload.
fn cloud_scrape_format(cli: &Cli) -> &'static str {
    if cli.diff_with.is_some() || has_llm_flags(cli) {
        return "json";
    }
    match cli.format {
        OutputFormat::Markdown => "markdown",
        OutputFormat::Json | OutputFormat::Jsonl => "json",
        OutputFormat::Text => "text",
        OutputFormat::Llm => "llm",
        OutputFormat::Html => "rawHtml",
    }
}
#[cfg(feature = "browser")]
fn page_actions(cli: &Cli) -> Result<Vec<webclaw_fetch::render::Action>, String> {
    let mut actions = Vec::new();
    if let Some(times) = cli.scroll {
        actions.push(webclaw_fetch::render::Action::Scroll {
            direction: webclaw_fetch::render::Direction::Down,
            amount: None,
            selector: None,
            repeat: Some(times),
        });
    }
    if let Some(json) = &cli.actions {
        let json = match json.strip_prefix('@') {
            Some(path) => {
                std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?
            }
            None => json.clone(),
        };
        actions.extend(webclaw_fetch::render::parse_actions(&json)?);
    }
    Ok(actions)
}

fn one_url_error(cli: &Cli) -> String {
    let error = "--actions and --scroll take one URL";
    match cli.urls.iter().find(|u| u.parse::<u32>().is_ok()) {
        Some(count) if cli.scroll.is_some() => {
            format!("{error}; for a scroll count write --scroll={count}")
        }
        _ => error.to_string(),
    }
}

fn print_script_results(results: &[serde_json::Value]) {
    for (i, value) in results.iter().enumerate() {
        eprintln!("js_results[{i}]: {value}");
    }
}

#[cfg(feature = "browser")]
async fn render_page(
    cli: &Cli,
    config: &FetchConfig,
    url: &str,
) -> Result<(FetchResult, Vec<serde_json::Value>), String> {
    let actions = page_actions(cli)?;
    let render = config.render.as_ref().ok_or("rendering is off")?;
    let headers: Vec<(String, String)> = config.headers.clone().into_iter().collect();
    let (page, js_results) = render
        .pool
        .render_actions(
            url,
            None,
            render.wait_for.as_deref(),
            &headers,
            render.block,
            render.solve,
            &actions,
        )
        .await
        .map_err(|e| format!("render error: {e}"))?;
    Ok((page, js_results))
}

#[cfg(not(feature = "browser"))]
async fn render_page(
    _cli: &Cli,
    _config: &FetchConfig,
    _url: &str,
) -> Result<(FetchResult, Vec<serde_json::Value>), String> {
    Err("this webclaw build has no browser support; build it with `--features browser`".into())
}

#[cfg(feature = "browser")]
async fn run_screenshot(cli: &Cli, url: &str, path: &Path) -> Result<(), String> {
    let actions = page_actions(cli)?;
    let config = build_fetch_config(cli);
    let render = config
        .render
        .as_ref()
        .ok_or("--screenshot needs the browser, so it cannot run with --render never")?;
    let jpeg = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
    let headers: Vec<(String, String)> = config.headers.clone().into_iter().collect();
    let shot = render
        .pool
        .screenshot_actions(
            url,
            render.wait_for.as_deref(),
            &headers,
            webclaw_fetch::render::ScreenshotOptions {
                full_page: cli.full_page,
                jpeg,
            },
            &actions,
        )
        .await;
    close_browser(&config).await;
    let (shot, js_results) = shot.map_err(|e| format!("screenshot error: {e}"))?;
    print_script_results(&js_results);
    webclaw_fetch::FetchError::check_status(shot.status).map_err(|e| e.to_string())?;
    std::fs::write(path, &shot.image)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    eprintln!(
        "saved {} ({} bytes) of {}",
        path.display(),
        shot.image.len(),
        shot.url
    );
    Ok(())
}

#[cfg(feature = "browser")]
async fn run_capture(cli: &Cli, url: &str, pattern: &str) -> Result<(), String> {
    let actions = page_actions(cli)?;
    let capture = webclaw_fetch::render::NetworkCapture::new(
        Some(pattern),
        cli.capture_types.as_deref(),
        cli.capture_credentials,
    )?;
    let config = build_fetch_config(cli);
    let render = config
        .render
        .as_ref()
        .ok_or("--capture-network needs the browser, so it cannot run with --render never")?;
    let headers: Vec<(String, String)> = config.headers.clone().into_iter().collect();
    let captured = webclaw_fetch::with_progress(
        url,
        render.pool.capture(
            url,
            render.wait_for.as_deref(),
            &headers,
            render.block,
            render.solve,
            &actions,
            &capture,
        ),
    )
    .await;
    close_browser(&config).await;
    let webclaw_fetch::render::Captured {
        page,
        js_results,
        network,
    } = captured.map_err(|e| format!("render error: {e}"))?;
    print_script_results(&js_results);
    webclaw_fetch::FetchError::check_status(page.status).map_err(|e| e.to_string())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&network).map_err(|e| e.to_string())?
    );
    eprintln!("captured {} responses of {}", network.len(), page.url);
    Ok(())
}

#[cfg(not(feature = "browser"))]
async fn run_capture(_cli: &Cli, _url: &str, _pattern: &str) -> Result<(), String> {
    Err("this webclaw build has no browser support; build it with `--features browser`".into())
}

#[cfg(not(feature = "browser"))]
async fn run_screenshot(_cli: &Cli, _url: &str, _path: &Path) -> Result<(), String> {
    Err("this webclaw build has no browser support; build it with `--features browser`".into())
}

#[cfg(feature = "browser")]
async fn run_save(cli: &Cli, url: &str, path: &Path, pdf: bool) -> Result<(), String> {
    use webclaw_fetch::render::{Paper, PdfOptions};
    let (flag, kind) = if pdf {
        ("--save-pdf", "PDF")
    } else {
        ("--save-mhtml", "MHTML")
    };
    let actions = page_actions(cli)?;
    let config = build_fetch_config(cli);
    let render = config.render.as_ref().ok_or(format!(
        "{flag} needs the browser, so it cannot run with --render never"
    ))?;
    let headers: Vec<(String, String)> = config.headers.clone().into_iter().collect();
    let to_stdout = path == Path::new("-");
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let mut out: Box<dyn std::io::Write + Send> = if to_stdout {
        Box::new(std::io::stdout())
    } else {
        Box::new(
            std::fs::File::create(&part)
                .map_err(|e| format!("cannot write {}: {e}", part.display()))?,
        )
    };
    let wait_for = render.wait_for.as_deref();
    let printed = if pdf {
        let mut options = PdfOptions::default();
        options.paper = match cli.paper {
            PaperArg::Letter => Paper::Letter,
            PaperArg::A4 => Paper::A4,
        };
        options.landscape = cli.landscape;
        options.print_background = cli.print_background;
        options.scale = cli.scale;
        render
            .pool
            .pdf_actions(url, wait_for, &headers, options, &actions, &mut out)
            .await
            .map(|(p, js)| ((p.bytes, p.status, p.url), js))
    } else {
        render
            .pool
            .mhtml_actions(url, wait_for, &headers, &actions, &mut out)
            .await
            .map(|(m, js)| ((m.bytes, m.status, m.url), js))
    };
    close_browser(&config).await;
    let printed = printed
        .map_err(|e| match e.to_string() {
            e if e.contains("the render timeout covers") => {
                format!("{kind} error: {e}; raise it with --timeout")
            }
            e => format!("{kind} error: {e}"),
        })
        .and_then(|(printed, js_results)| {
            print_script_results(&js_results);
            webclaw_fetch::FetchError::check_status(printed.1)
                .map(|()| printed)
                .map_err(|e| e.to_string())
        });
    let flushed = out.flush();
    drop(out);
    let printed = printed
        .and_then(|printed| {
            flushed
                .map(|()| printed)
                .map_err(|e| format!("cannot write {}: {e}", part.display()))
        })
        .and_then(|printed| {
            if !to_stdout {
                std::fs::rename(&part, path)
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            }
            Ok(printed)
        });
    let printed = match printed {
        Ok(printed) => printed,
        Err(e) => {
            if !to_stdout {
                let _ = std::fs::remove_file(&part);
            }
            return Err(e);
        }
    };
    let target = if to_stdout {
        "stdout".to_string()
    } else {
        path.display().to_string()
    };
    eprintln!("saved {target} ({} bytes) of {}", printed.0, printed.2);
    Ok(())
}

#[cfg(not(feature = "browser"))]
async fn run_save(_cli: &Cli, _url: &str, _path: &Path, _pdf: bool) -> Result<(), String> {
    Err("this webclaw build has no browser support; build it with `--features browser`".into())
}

pub(crate) async fn fetch_and_extract(cli: &Cli) -> Result<FetchOutput, String> {
    if cli.stdin {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed to read stdin: {e}"))?;
        let options = build_extraction_options(cli);
        return extract_with_options(&buf, None, &options)
            .map(|r| FetchOutput::Local(Box::new(r), Vec::new()))
            .map_err(|e| format!("extraction error: {e}"));
    }

    if let Some(ref path) = cli.file {
        let html =
            std::fs::read_to_string(path).map_err(|e| format!("failed to read {path}: {e}"))?;
        let options = build_extraction_options(cli);
        return extract_with_options(&html, None, &options)
            .map(|r| FetchOutput::Local(Box::new(r), Vec::new()))
            .map_err(|e| format!("extraction error: {e}"));
    }

    let raw_url = cli
        .urls
        .first()
        .ok_or("no input provided -- pass a URL, --file, or --stdin")?;
    if !cli.url_encoded && looks_truncated(raw_url) {
        eprintln!(
            "# webclaw: warning: URL looks truncated (ends with '&' or '?'); did the shell split it? Quote the URL or use --url-encoded."
        );
    }
    let url = normalize_url(raw_url);
    let url = url.as_str();

    let cloud_client = webclaw_fetch::cloud::CloudClient::new(cli.api_key.as_deref());

    if cli.cloud {
        let c =
            cloud_client.ok_or("--cloud requires WEBCLAW_API_KEY (set via env or --api-key)")?;
        let options = build_extraction_options(cli);
        let format_str = cloud_scrape_format(cli);
        let resp = c
            .scrape(
                url,
                &[format_str],
                &options.include_selectors,
                &options.exclude_selectors,
                options.only_main_content,
            )
            .await?;
        return Ok(FetchOutput::Cloud(resp));
    }

    let config = build_fetch_config(cli);
    let client = FetchClient::new(config.clone()).map_err(|e| format!("client error: {e}"))?;
    let options = build_extraction_options(cli);
    let mut js_results = Vec::new();
    let extracted = if cli.render == RenderMode::Always {
        let rendered = webclaw_fetch::with_progress(url, render_page(cli, &config, url)).await;
        close_browser(&config).await;
        let (page, values) = rendered?;
        js_results = values;
        client.extract(&page, &options)
    } else {
        let fetched = webclaw_fetch::with_progress(url, client.fetch_smart(url))
            .await
            .map_err(|e| format!("fetch error: {e}"))?;
        let (_, extracted) =
            webclaw_fetch::with_progress(url, client.extract_page(fetched, &options)).await;
        close_browser(&config).await;
        extracted
    };
    let result = match extracted {
        Ok(result) => result,
        Err(
            error @ (webclaw_fetch::FetchError::Content(_)
            | webclaw_fetch::FetchError::UpstreamStatus(_)),
        ) => {
            if let Some(ref c) = cloud_client {
                let format = cloud_scrape_format(cli);
                let response = c
                    .scrape(
                        url,
                        &[format],
                        &options.include_selectors,
                        &options.exclude_selectors,
                        options.only_main_content,
                    )
                    .await?;
                return Ok(FetchOutput::Cloud(response));
            }
            return Err(error.to_string());
        }
        Err(error) => return Err(format!("fetch error: {error}")),
    };

    let reason = detect_empty(&result);
    if !matches!(reason, EmptyReason::None) {
        if let Some(ref c) = cloud_client {
            eprintln!("\x1b[36minfo:\x1b[0m falling back to cloud API...");
            let format_str = cloud_scrape_format(cli);
            match c
                .scrape(
                    url,
                    &[format_str],
                    &options.include_selectors,
                    &options.exclude_selectors,
                    options.only_main_content,
                )
                .await
            {
                Ok(resp) => return Ok(FetchOutput::Cloud(resp)),
                Err(e) => {
                    eprintln!("\x1b[33mwarning:\x1b[0m cloud fallback failed: {e}");
                }
            }
        }
        warn_empty(url, &reason);
    }

    Ok(FetchOutput::Local(Box::new(result), js_results))
}

/// Fetch raw HTML from a URL (no extraction). Used for --raw-html and brand extraction.
async fn fetch_html(cli: &Cli) -> Result<FetchResult, String> {
    if cli.stdin {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed to read stdin: {e}"))?;
        return Ok(FetchResult {
            document_bytes: None,
            html: buf,
            url: String::new(),
            status: 200,
            headers: Default::default(),
            elapsed: Default::default(),
        });
    }

    if let Some(ref path) = cli.file {
        let html =
            std::fs::read_to_string(path).map_err(|e| format!("failed to read {path}: {e}"))?;
        return Ok(FetchResult {
            document_bytes: None,
            html,
            url: String::new(),
            status: 200,
            headers: Default::default(),
            elapsed: Default::default(),
        });
    }

    let raw_url = cli
        .urls
        .first()
        .ok_or("no input provided -- pass a URL, --file, or --stdin")?;
    let url = normalize_url(raw_url);

    let client =
        FetchClient::new(build_fetch_config(cli)).map_err(|e| format!("client error: {e}"))?;
    client
        .fetch(&url)
        .await
        .map_err(|e| format!("fetch error: {e}"))
}

async fn fetch_page(cli: &Cli) -> Result<FetchResult, String> {
    let page = if cli.stdin || cli.file.is_some() {
        fetch_html(cli).await?
    } else {
        let url = normalize_url(
            cli.urls
                .first()
                .ok_or("no input provided -- pass a URL, --file, or --stdin")?,
        );
        let config = build_fetch_config(cli);
        let client = FetchClient::new(config.clone()).map_err(|e| format!("client error: {e}"))?;
        let page = if cli.render == RenderMode::Always {
            render_page(cli, &config, &url)
                .await
                .map(|(page, js_results)| {
                    print_script_results(&js_results);
                    page
                })
        } else {
            match client.fetch_smart(&url).await {
                Ok(fetched) => Ok(client
                    .extract_page(fetched, &build_extraction_options(cli))
                    .await
                    .0),
                Err(e) => Err(format!("fetch error: {e}")),
            }
        };
        close_browser(&config).await;
        page?
    };
    webclaw_fetch::FetchError::check_status(page.status).map_err(|e| e.to_string())?;
    Ok(page)
}

async fn run_tables(cli: &Cli) -> Result<(), String> {
    let page = fetch_page(cli).await?;
    let json = serde_json::to_string_pretty(&webclaw_core::tables(&page.html));
    println!("{}", json.map_err(|e| e.to_string())?);
    Ok(())
}

async fn run_select(cli: &Cli) -> Result<(), String> {
    let text = match (&cli.find_text, &cli.find_regex) {
        (Some(text), _) => Some(webclaw_core::TextMatch::text(
            text,
            cli.exact,
            cli.case_sensitive,
        )),
        (None, Some(regex)) => Some(webclaw_core::TextMatch::regex(regex, cli.case_sensitive)),
        (None, None) => None,
    }
    .transpose()
    .map_err(|e| e.to_string())?;
    if text.is_some() && !cli.similar && !cli.fields.is_empty() {
        return Err("--field works with --select, --xpath or --similar".into());
    }
    let fields = cli
        .fields
        .iter()
        .map(|field| {
            field
                .split_once('=')
                .map(|(name, css)| (name.trim().to_string(), css.trim().to_string()))
                .ok_or_else(|| format!("--field needs NAME=SELECTOR, got `{field}`"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let page = fetch_page(cli).await?;
    let url = (!page.url.is_empty()).then_some(page.url.as_str());
    let html = page.html.as_str();
    let json = match (&cli.select, &cli.xpath, &text) {
        _ if cli.similar => {
            let example = match (&cli.select, &cli.xpath, &text) {
                (Some(css), _, _) => webclaw_core::FindExample::Css(css),
                (_, Some(xpath), _) => webclaw_core::FindExample::XPath(xpath),
                (_, _, Some(text)) => webclaw_core::FindExample::Text(text),
                _ => return Err("--similar needs an example".into()),
            };
            let similar = webclaw_core::find_similar(html, example)
                .map_err(|e| e.to_string())?
                .ok_or("nothing on the page matches the example")?;
            if fields.is_empty() {
                serde_json::to_string_pretty(&similar)
            } else {
                let records =
                    webclaw_core::select_records(html, url, &similar.selector, &fields)
                        .map_err(|e| format!("with --similar, --field takes CSS selectors: {e}"))?;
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
            &webclaw_core::select_records(html, url, css, &fields).map_err(|e| e.to_string())?,
        ),
        (_, Some(xpath), _) if fields.is_empty() => serde_json::to_string_pretty(
            &webclaw_core::select_xpath(html, url, xpath).map_err(|e| e.to_string())?,
        ),
        (_, Some(xpath), _) => serde_json::to_string_pretty(
            &webclaw_core::select_xpath_records(html, url, xpath, &fields)
                .map_err(|e| e.to_string())?,
        ),
        (None, None, None) => return Err("nothing to pick".into()),
    };
    println!("{}", json.map_err(|e| e.to_string())?);
    Ok(())
}
async fn run_crawl(cli: &Cli) -> Result<(), String> {
    let url = cli
        .urls
        .first()
        .ok_or("--crawl requires a URL argument")
        .map(|u| normalize_url(u))?;
    let url = url.as_str();

    if cli.file.is_some() || cli.stdin {
        return Err("--crawl cannot be used with --file or --stdin".into());
    }

    let include_patterns = path_globs(cli.include_paths.as_deref());
    let exclude_patterns = path_globs(cli.exclude_paths.as_deref());

    let (progress_tx, mut progress_rx) = tokio::sync::broadcast::channel::<PageResult>(4096);
    let stream_jsonl = (matches!(cli.format, OutputFormat::Jsonl)
        || (cli.chunk.is_some() && !matches!(cli.format, OutputFormat::Json)))
        && cli.output_dir.is_none();
    let chunk_cli = chunk_sizes(cli);
    let streamed_urls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let keep_urls = cli.webhook.is_some();
    let citations = cli.citations;
    let on_page = stream_jsonl.then(|| {
        let streamed_urls = Arc::clone(&streamed_urls);
        PageSink(Arc::new(move |page: &PageResult| {
            match (chunk_cli, &page.extraction) {
                (Some(sizes), Some(extraction)) => print_chunks(
                    &chunk_page(&extraction.content.markdown, Some(&page.url), sizes),
                    &OutputFormat::Jsonl,
                ),
                (Some(_), None) => {}
                (None, Some(_)) if citations => {
                    let mut page = page.clone();
                    cite_pages(page.extraction.iter_mut(), false);
                    println!(
                        "{}",
                        serde_json::to_string(&page).expect("serialization failed")
                    );
                }
                (None, _) => println!(
                    "{}",
                    serde_json::to_string(page).expect("serialization failed")
                ),
            }
            report_page_problems(page);
            if keep_urls {
                streamed_urls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(page.url.clone());
            }
        }))
    });

    let cancel_flag = Arc::new(AtomicBool::new(false));

    let state_path = cli.crawl_state.clone();
    if state_path.is_some() {
        let flag = Arc::clone(&cancel_flag);
        tokio::spawn(async move {
            tokio::signal::ctrl_c().await.ok();
            flag.store(true, Ordering::Relaxed);
            eprintln!("\nCtrl+C received, saving crawl state...");
        });
    }

    let fetch = build_fetch_config(cli);
    let config = CrawlConfig {
        fetch: fetch.clone(),
        max_depth: cli.depth,
        max_pages: (cli.max_pages > 0).then_some(cli.max_pages),
        stream_only: stream_jsonl,
        concurrency: cli.concurrency,
        delay: std::time::Duration::from_millis(cli.delay),
        path_prefix: cli.path_prefix.clone(),
        use_sitemap: cli.sitemap,
        include_patterns,
        exclude_patterns,
        progress_tx: Some(progress_tx),
        cancel_flag: Some(Arc::clone(&cancel_flag)),
        allow_subdomains: false,
        allow_external_links: false,
        respect_robots: !cli.ignore_robots,
        checkpoint: state_path.clone(),
        on_page,
        query: cli.query.clone(),
        stop_when_answered: cli.stop_when_answered,
    };

    let resume_state = state_path
        .as_ref()
        .and_then(|p| Crawler::load_state(p))
        .inspect(|s| {
            eprintln!(
                "Resuming crawl: {} pages already visited, {} URLs in frontier",
                s.visited.len(),
                s.frontier.len(),
            );
        });

    let max_pages = (cli.max_pages > 0).then_some(cli.max_pages);
    let completed_offset = resume_state.as_ref().map_or(0, |s| s.completed_pages);

    let progress_handle = tokio::spawn(async move {
        let mut count = completed_offset;
        loop {
            match progress_rx.recv().await {
                Ok(page) => {
                    count += 1;
                    eprintln!("{}", format_progress(&page, count, max_pages));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    eprintln!("warning: output fell behind the crawl, {n} pages were not printed");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let crawler = Crawler::new(url, config).map_err(|e| format!("crawler error: {e}"))?;
    let mut result = crawler.crawl(url, resume_state).await;
    if cli.query.is_some() {
        result.pages.sort_by(|a, b| {
            b.relevance
                .unwrap_or(0.0)
                .total_cmp(&a.relevance.unwrap_or(0.0))
        });
    }
    if cli.citations {
        cite_pages(
            result
                .pages
                .iter_mut()
                .filter_map(|p| p.extraction.as_mut()),
            printed_together(cli),
        );
    }

    drop(crawler);
    close_browser(&fetch).await;
    let _ = progress_handle.await;

    let was_cancelled = cancel_flag.load(Ordering::Relaxed);
    if was_cancelled {
        if let Some(ref path) = state_path {
            eprintln!(
                "Crawl state saved to {} ({} pages completed). Resume with --crawl-state {}",
                path.display(),
                completed_offset + result.total,
                path.display(),
            );
        }
    } else if let Some(ref path) = state_path
        && path.exists()
    {
        let _ = std::fs::remove_file(path);
    }

    result.pages.iter().for_each(report_page_problems);

    if let Some(ref dir) = cli.output_dir {
        let mut saved = 0usize;
        for page in &result.pages {
            if let Some(ref extraction) = page.extraction {
                let filename = url_to_filename(&page.url, &cli.format);
                let content = format_output(extraction, &cli.format, cli.metadata);
                write_to_file(dir, &filename, &content)?;
                saved += 1;
            }
        }
        eprintln!("Saved {saved} files to {}", dir.display());
    } else if let Some(sizes) = chunk_sizes(cli) {
        if !stream_jsonl {
            let chunks: Vec<_> = result
                .pages
                .iter()
                .filter_map(|p| {
                    Some(chunk_page(
                        &p.extraction.as_ref()?.content.markdown,
                        Some(&p.url),
                        sizes,
                    ))
                })
                .flatten()
                .collect();
            print_chunks(&chunks, &cli.format);
        }
    } else {
        print_crawl_output(&result, &cli.format, cli.metadata);
    }

    eprintln!(
        "Crawled {} pages ({} ok, {} errors) in {:.1}s",
        result.total, result.ok, result.errors, result.elapsed_secs,
    );
    if result.skipped_by_robots > 0 {
        eprintln!(
            "Skipped {} URLs disallowed by robots.txt (--ignore-robots to crawl them)",
            result.skipped_by_robots
        );
    }

    if let Some(ref webhook_url) = cli.webhook {
        let streamed = streamed_urls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let urls: Vec<&str> = if stream_jsonl {
            streamed.iter().map(String::as_str).collect()
        } else {
            result.pages.iter().map(|p| p.url.as_str()).collect()
        };
        let handle = fire_webhook(
            webhook_url,
            &serde_json::json!({
                "event": "crawl_complete",
                "total": result.total,
                "ok": result.ok,
                "errors": result.errors,
                "skipped_by_robots": result.skipped_by_robots,
                "elapsed_secs": result.elapsed_secs,
                "urls": urls,
            }),
        );
        let _ = handle.await;
    }

    if result.errors > 0 {
        Err(format!(
            "{} of {} pages failed",
            result.errors, result.total
        ))
    } else {
        Ok(())
    }
}

/// Web search via Serper.dev with the caller's own API key.
///
/// The Serper key is resolved by the caller (flag or `SERPER_API_KEY`
/// env, via clap's `env`) and passed in already-unwrapped. When `scrape`
/// is set, each result page is fetched + extracted through a FetchClient
/// (which carries the browser TLS profile) and its markdown is included.
#[allow(clippy::too_many_arguments)]
async fn run_search(
    serper_key: &str,
    query: &str,
    num: usize,
    country: Option<&str>,
    lang: Option<&str>,
    scrape: bool,
    format: &OutputFormat,
) -> Result<(), String> {
    // Default fetch config is enough: search localization is handled by
    // Serper's gl/hl, and the result-page scrape just needs a standard
    // browser profile. Attach cloud fallback when WEBCLAW_API_KEY is set
    // so scraped pages behind bot protection can still escalate.
    let mut client = webclaw_fetch::FetchClient::new(webclaw_fetch::FetchConfig::default())
        .map_err(|e| format!("client error: {e}"))?;
    if let Some(cloud) = webclaw_fetch::cloud::CloudClient::from_env() {
        client = client.with_cloud(cloud);
    }

    let opts = webclaw_fetch::SearchOptions {
        num_results: num,
        country: country.map(str::to_string),
        lang: lang.map(str::to_string),
        scrape,
    };

    let results = webclaw_fetch::search(&client, serper_key, query, &opts)
        .await
        .map_err(|e| format!("search error: {e}"))?;

    if matches!(format, OutputFormat::Json) {
        let json = serde_json::json!({ "query": query, "results": results });
        match serde_json::to_string_pretty(&json) {
            Ok(s) => println!("{s}"),
            Err(e) => return Err(format!("JSON encode failed: {e}")),
        }
        return Ok(());
    }

    if results.is_empty() {
        eprintln!("no results for \"{query}\"");
        return Ok(());
    }

    for r in &results {
        println!("{}. {}", r.position, r.title);
        println!("   {}", r.link);
        if !r.snippet.is_empty() {
            println!("   {}", r.snippet);
        }
        if let Some(ref content) = r.content {
            println!();
            println!("{content}");
        }
        println!();
    }

    Ok(())
}

async fn run_map(cli: &Cli) -> Result<(), String> {
    let url = cli
        .urls
        .first()
        .ok_or("--map requires a URL argument")
        .map(|u| normalize_url(u))?;
    let url = url.as_str();

    let mut opts = webclaw_fetch::MapOptions::default();
    opts.crawl_fallback = !cli.no_map_crawl;
    opts.max_urls = cli.map_limit;
    opts.html_only = !cli.map_all_captures;
    opts.path_prefix = cli.path_prefix.clone();
    opts.include_patterns = path_globs(cli.include_paths.as_deref());
    opts.exclude_patterns = path_globs(cli.exclude_paths.as_deref());
    opts.query = cli.query.clone();
    if let Some(pages) = cli.map_pages {
        opts.max_crawl_pages = pages;
    }
    if let Some(list) = &cli.map_source {
        opts.set_sources(list)?;
    }

    let mut config = build_fetch_config(cli);
    if opts.common_crawl {
        config.total_timeout = Some(std::time::Duration::from_secs(
            cli.timeout.saturating_mul(2),
        ));
    }
    let client = FetchClient::new(config).map_err(|e| format!("client error: {e}"))?;

    let site = webclaw_fetch::map_site(&client, url, &opts)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(e) = &site.index_error {
        let why = format!(
            "the Common Crawl lookup stopped early ({e}); the index is often busy, try again later"
        );
        if site.entries.is_empty() {
            return Err(why);
        }
        eprintln!("warning: {why}; listing the URLs found until then");
    }
    let entries = site.entries;

    if entries.is_empty() {
        eprintln!("no URLs found for {url}");
    } else {
        eprintln!("discovered {} URLs", entries.len());
    }

    print_map_output(&entries, &cli.format);
    Ok(())
}

async fn run_batch(cli: &Cli, entries: &[(String, Option<String>)]) -> Result<(), String> {
    let config = build_fetch_config(cli);
    let client =
        Arc::new(FetchClient::new(config.clone()).map_err(|e| format!("client error: {e}"))?);

    let urls: Vec<&str> = entries.iter().map(|(u, _)| u.as_str()).collect();
    let options = build_extraction_options(cli);
    let mut results = client
        .fetch_and_extract_batch_with_options(&urls, cli.concurrency, &options)
        .await;
    if cli.citations {
        cite_pages(
            results.iter_mut().filter_map(|r| r.result.as_mut().ok()),
            printed_together(cli),
        );
    }
    close_browser(&config).await;

    let ok = results.iter().filter(|r| r.result.is_ok()).count();
    let errors = results.len() - ok;

    for r in &results {
        if let Err(ref e) = r.result {
            eprintln!("error: {} -- {}", r.url, e);
        } else if let Ok(ref extraction) = r.result {
            let reason = detect_empty(extraction);
            if !matches!(reason, EmptyReason::None) {
                warn_empty(&r.url, &reason);
            }
        }
    }

    let custom_names: std::collections::HashMap<&str, &str> = entries
        .iter()
        .filter_map(|(url, name)| name.as_deref().map(|n| (url.as_str(), n)))
        .collect();

    if let Some(ref dir) = cli.output_dir {
        let mut saved = 0usize;
        for r in &results {
            if let Ok(ref extraction) = r.result {
                let filename = custom_names
                    .get(r.url.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| url_to_filename(&r.url, &cli.format));
                let content = format_output(extraction, &cli.format, cli.metadata);
                write_to_file(dir, &filename, &content)?;
                saved += 1;
            }
        }
        eprintln!("Saved {saved} files to {}", dir.display());
    } else if let Some(sizes) = chunk_sizes(cli) {
        let chunks: Vec<_> = results
            .iter()
            .filter_map(|r| {
                Some(chunk_page(
                    &r.result.as_ref().ok()?.content.markdown,
                    Some(&r.url),
                    sizes,
                ))
            })
            .flatten()
            .collect();
        print_chunks(&chunks, &cli.format);
    } else {
        print_batch_output(&results, &cli.format, cli.metadata);
    }

    eprintln!(
        "Fetched {} URLs ({} ok, {} errors)",
        results.len(),
        ok,
        errors
    );

    if let Some(ref webhook_url) = cli.webhook {
        let urls: Vec<&str> = results.iter().map(|r| r.url.as_str()).collect();
        let handle = fire_webhook(
            webhook_url,
            &serde_json::json!({
                "event": "batch_complete",
                "total": results.len(),
                "ok": ok,
                "errors": errors,
                "urls": urls,
            }),
        );
        let _ = handle.await;
    }

    if errors > 0 {
        Err(format!("{errors} of {} URLs failed", results.len()))
    } else {
        Ok(())
    }
}
async fn run_diff(cli: &Cli, snapshot_path: &str) -> Result<(), String> {
    // Load previous snapshot
    let snapshot_json = std::fs::read_to_string(snapshot_path)
        .map_err(|e| format!("failed to read snapshot {snapshot_path}: {e}"))?;
    let old: ExtractionResult = serde_json::from_str(&snapshot_json)
        .map_err(|e| format!("failed to parse snapshot JSON: {e}"))?;

    // Extract current version (handles PDF detection for URLs)
    let new_result = fetch_and_extract(cli).await?.into_extraction()?;

    let diff = webclaw_core::diff::diff(&old, &new_result);
    print_diff_output(&diff, &cli.format);

    Ok(())
}

async fn run_brand(cli: &Cli) -> Result<(), String> {
    let result = fetch_html(cli).await?;
    let mut css_config = build_fetch_config(cli);
    css_config.timeout = std::time::Duration::from_secs(5);
    css_config.follow_redirects = false;
    let enriched = match FetchClient::new(css_config) {
        Ok(client) => {
            webclaw_fetch::enrich_html_with_stylesheets(&client, &result.html, &result.url).await
        }
        Err(_) => result.html.clone(),
    };
    let brand = webclaw_core::brand::extract_brand(
        &enriched,
        Some(result.url.as_str()).filter(|s| !s.is_empty()),
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&brand).expect("serialization failed")
    );
    Ok(())
}
pub(crate) fn exit(code: i32) -> ! {
    #[cfg(feature = "browser")]
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| runtime.block_on(webclaw_fetch::render::close_profiles()));
    }
    process::exit(code)
}

#[tokio::main]
async fn main() {
    run().await;
    #[cfg(feature = "browser")]
    webclaw_fetch::render::close_profiles().await;
}

fn load_env_file() {
    let explicit = std::env::var_os("WEBCLAW_ENV_FILE").map(PathBuf::from);
    let Some(path) = explicit.clone().or_else(|| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|home| PathBuf::from(home).join(".webclaw").join(".env"))
    }) else {
        return;
    };
    match dotenvy::from_path(&path) {
        Err(e) if explicit.is_some() || !e.not_found() => {
            eprintln!("warning: could not load {}: {e}", path.display());
        }
        _ => {}
    }
}

async fn run() {
    load_env_file();

    let mut cli = Cli::parse();
    init_logging(cli.verbose);
    if let Err(e) = check_warc(&cli) {
        eprintln!("error: {e}");
        exit(1);
    }

    if cli.browser_profile.is_some() && (!BROWSER_BUILD || cli.render == RenderMode::Never) {
        eprintln!(
            "error: --browser-profile needs the browser: a build with the `browser` feature, and --render auto or always"
        );
        exit(1);
    }
    #[cfg(all(unix, feature = "browser"))]
    tokio::spawn(async {
        if webclaw_fetch::render::wait_for_terminate_and_close_profiles().await {
            std::process::exit(143);
        }
    });
    #[cfg(feature = "browser")]
    if cli.browser_profile.is_some()
        && let Some(render) = build_fetch_config(&cli).render
        && let Err(e) = render.pool.open().await
    {
        eprintln!("error: {e}");
        exit(1);
    }
    if cli.solve && (!BROWSER_BUILD || cli.render == RenderMode::Never) {
        eprintln!(
            "error: --solve needs the browser: a build with `--features browser`, and no --render never"
        );
        exit(1);
    }

    if let Some(ref cmd) = cli.command {
        match cmd {
            Commands::Bench { url, json, facts } => {
                let args = bench::BenchArgs {
                    url: url.clone(),
                    json: *json,
                    facts: facts.clone(),
                };
                if let Err(e) = bench::run(&args).await {
                    eprintln!("error: {e}");
                    exit(1);
                }
                return;
            }
            Commands::Extractors { json } => {
                let entries = webclaw_fetch::extractors::list();
                if *json {
                    match serde_json::to_string_pretty(&entries) {
                        Ok(s) => println!("{s}"),
                        Err(e) => {
                            eprintln!("error: failed to serialise catalog: {e}");
                            exit(1);
                        }
                    }
                } else {
                    println!("{} vertical extractors available:\n", entries.len());
                    let name_w = entries.iter().map(|e| e.name.len()).max().unwrap_or(0);
                    let label_w = entries.iter().map(|e| e.label.len()).max().unwrap_or(0);
                    for e in &entries {
                        let pattern_sample = e.url_patterns.first().copied().unwrap_or("");
                        println!(
                            "  {:<nw$}  {:<lw$}  {}",
                            e.name,
                            e.label,
                            pattern_sample,
                            nw = name_w,
                            lw = label_w,
                        );
                    }
                    println!("\nRun one: webclaw vertical <name> <url>");
                }
                return;
            }
            Commands::Vertical { name, url, raw } => {
                let fetch_cfg = webclaw_fetch::FetchConfig {
                    browser: webclaw_fetch::BrowserProfile::Firefox,
                    ..webclaw_fetch::FetchConfig::default()
                };
                let mut client = match webclaw_fetch::FetchClient::new(fetch_cfg) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("error: failed to build fetch client: {e}");
                        exit(1);
                    }
                };
                if let Some(cloud) = webclaw_fetch::cloud::CloudClient::from_env() {
                    client = client.with_cloud(cloud);
                }
                match webclaw_fetch::extractors::dispatch_by_name(&client, name, url).await {
                    Ok(data) => {
                        let rendered = if *raw {
                            serde_json::to_string(&data)
                        } else {
                            serde_json::to_string_pretty(&data)
                        };
                        match rendered {
                            Ok(s) => println!("{s}"),
                            Err(e) => {
                                eprintln!("error: JSON encode failed: {e}");
                                exit(1);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("error: {e}");
                        exit(1);
                    }
                }
                return;
            }
            Commands::Search {
                query,
                serper_key,
                num,
                country,
                lang,
                scrape,
                format,
            } => {
                let key = match serper_key {
                    Some(k) if !k.trim().is_empty() => k.clone(),
                    _ => {
                        eprintln!(
                            "error: search requires a Serper.dev API key: pass --serper-key or set SERPER_API_KEY (get one free at serper.dev)"
                        );
                        exit(1);
                    }
                };
                if let Err(e) = run_search(
                    &key,
                    query,
                    *num,
                    country.as_deref(),
                    lang.as_deref(),
                    *scrape,
                    format,
                )
                .await
                {
                    eprintln!("error: {e}");
                    exit(1);
                }
                return;
            }
        }
    }

    if cli.map {
        if let Err(e) = run_map(&cli).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    let entries = match collect_urls(&cli) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("error: {e}");
            exit(1);
        }
    };
    backfill_single_file_url(&mut cli.urls, &entries);
    if let Err(e) = check_markdown_flags(&cli) {
        eprintln!("error: {e}");
        exit(1);
    }

    if cli.actions.is_some() || cli.scroll.is_some() {
        if entries.len() != 1 {
            eprintln!("error: {}", one_url_error(&cli));
            exit(1);
        }
        if cli.render == RenderMode::Never {
            eprintln!(
                "error: --actions and --scroll run in the browser, so they cannot run with --render never"
            );
            exit(1);
        }
        cli.render = RenderMode::Always;
    }

    if let Some(ref path) = cli.screenshot {
        let shot = match (entries.len(), cli.urls.first()) {
            (1, Some(url)) => run_screenshot(&cli, &normalize_url(url), path).await,
            _ => Err("--screenshot takes one URL".to_string()),
        };
        if let Err(e) = shot {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if let Some(ref pattern) = cli.capture_network {
        let captured = match (entries.len(), cli.urls.first()) {
            (1, Some(url)) => run_capture(&cli, &normalize_url(url), pattern).await,
            _ => Err(
                "--capture-network takes one URL; give a pattern as --capture-network=PATTERN"
                    .to_string(),
            ),
        };
        if let Err(e) = captured {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    let save = (cli.save_pdf.as_ref().map(|path| (path, true)))
        .or(cli.save_mhtml.as_ref().map(|path| (path, false)));
    if let Some((path, pdf)) = save {
        let printed = match (entries.len(), cli.urls.first()) {
            (1, Some(url)) => run_save(&cli, &normalize_url(url), path, pdf).await,
            _ if pdf => Err("--save-pdf takes one URL".to_string()),
            _ => Err("--save-mhtml takes one URL".to_string()),
        };
        if let Err(e) = printed {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if cli.tables {
        let found = if entries.len() > 1 {
            Err("--tables takes one URL".to_string())
        } else {
            run_tables(&cli).await
        };
        if let Err(e) = found {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if cli.select.is_some()
        || cli.xpath.is_some()
        || cli.find_text.is_some()
        || cli.find_regex.is_some()
    {
        let selected = if entries.len() > 1 {
            Err("--select, --xpath, --find-text and --find-regex take one URL".to_string())
        } else {
            run_select(&cli).await
        };
        if let Err(e) = selected {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if cli.crawl {
        if let Err(e) = run_crawl(&cli).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if cli.watch {
        let watch_urls: Vec<String> = entries.iter().map(|(url, _)| url.clone()).collect();
        if let Err(e) = run_watch(&cli, &watch_urls).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if let Some(ref snapshot_path) = cli.diff_with {
        if let Err(e) = run_diff(&cli, snapshot_path).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if cli.brand {
        if let Err(e) = run_brand(&cli).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if let Some(ref query) = cli.research {
        let Some(cloud) = webclaw_fetch::cloud::CloudClient::new(cli.api_key.as_deref()) else {
            eprintln!("error: --research requires WEBCLAW_API_KEY (set via env or --api-key)");
            exit(1);
        };
        if let Err(e) = run_research(&cloud, query, cli.deep).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if has_llm_flags(&cli) {
        if entries.len() > 1 {
            if let Err(e) = run_batch_llm(&cli, &entries).await {
                eprintln!("error: {e}");
                exit(1);
            }
        } else if let Err(e) = run_llm(&cli).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if cli.query.is_some() && entries.len() > 1 {
        eprintln!("error: --query works on one page at a time");
        exit(1);
    }

    if entries.len() > 1 {
        if let Err(e) = run_batch(&cli, &entries).await {
            eprintln!("error: {e}");
            exit(1);
        }
        return;
    }

    if cli.raw_html && cli.include.is_none() && cli.exclude.is_none() {
        let page = if cli.actions.is_some() || cli.scroll.is_some() {
            fetch_page(&cli).await
        } else {
            fetch_html(&cli).await
        };
        match page {
            Ok(r) => {
                println!("{}", r.html);
                if let Err(e) = webclaw_fetch::FetchError::check_status(r.status) {
                    eprintln!("error: {e}");
                    exit(1);
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                exit(1);
            }
        }
        return;
    }

    match fetch_and_extract(&cli).await {
        Ok(FetchOutput::Local(mut result, js_results)) => {
            if let Some(ref query) = cli.query {
                webclaw_core::focus_extraction(&mut result, query);
            }
            if cli.citations {
                cite_pages([&mut *result], false);
            }
            if let Some(ref dir) = cli.output_dir {
                let url = cli
                    .urls
                    .first()
                    .map(|u| normalize_url(u))
                    .unwrap_or_default();
                let custom_name = entries.first().and_then(|(_, name)| name.clone());
                let filename = custom_name.unwrap_or_else(|| url_to_filename(&url, &cli.format));
                let content = format_output(&result, &cli.format, cli.metadata);
                if let Err(e) = write_to_file(dir, &filename, &content) {
                    eprintln!("error: {e}");
                    exit(1);
                }
            } else if let Some(sizes) = chunk_sizes(&cli) {
                let chunks = chunk_page(
                    &result.content.markdown,
                    result.metadata.url.as_deref(),
                    sizes,
                );
                print_chunks(&chunks, &cli.format);
            } else if !js_results.is_empty()
                && matches!(cli.format, OutputFormat::Json | OutputFormat::Jsonl)
            {
                println!(
                    "{}",
                    with_js_results(
                        &result,
                        &js_results,
                        matches!(cli.format, OutputFormat::Json)
                    )
                );
            } else {
                print_output(&result, &cli.format, cli.metadata);
            }
            if !matches!(cli.format, OutputFormat::Json | OutputFormat::Jsonl)
                || cli.output_dir.is_some()
                || chunk_sizes(&cli).is_some()
            {
                print_script_results(&js_results);
            }
        }
        Ok(FetchOutput::Cloud(mut resp)) => {
            if let Some(ref query) = cli.query {
                webclaw_fetch::cloud::focus_cloud_response(&mut resp, query);
            }
            if cli.citations {
                let url = cli.urls.first().map(|u| normalize_url(u));
                webclaw_fetch::cloud::cite_cloud_response(&mut resp, url.as_deref());
            }
            if let Some(sizes) = chunk_sizes(&cli) {
                let url = cli.urls.first().map(|u| normalize_url(u));
                let chunks = chunk_page(
                    cloud_text(&resp, "markdown", "markdown").unwrap_or_default(),
                    url.as_deref(),
                    sizes,
                );
                print_chunks(&chunks, &cli.format);
            } else {
                print_cloud_output(&resp, &cli.format);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use webclaw_core::Content;

    #[tokio::test]
    async fn research_goes_to_the_configured_cloud_base() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = if request.starts_with("POST /v1/research ") {
                    r#"{"id":"job-1"}"#
                } else if request.starts_with("GET /v1/research/job-1 ") {
                    r#"{"status":"failed","error":"answered by the configured base"}"#
                } else {
                    r#"{"status":"failed","error":"unexpected request"}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let cloud = webclaw_fetch::cloud::CloudClient::with_key_and_base("staging-key", base);

        let result = run_research(&cloud, "rust", false).await;

        assert_eq!(
            result,
            Err("Research failed: answered by the configured base".to_string())
        );
    }

    #[test]
    fn a_map_limit_of_zero_is_refused() {
        assert!(
            Cli::try_parse_from(["webclaw", "--map", "--map-limit", "0", "https://a.com"]).is_err()
        );
        let cli =
            Cli::try_parse_from(["webclaw", "--map", "--map-limit", "1", "https://a.com"]).unwrap();
        assert_eq!(cli.map_limit, Some(1));
    }

    #[test]
    fn scroll_takes_its_count_only_after_an_equals_sign() {
        let cli = Cli::try_parse_from(["webclaw", "--scroll", "https://example.com"]).unwrap();
        assert_eq!(cli.scroll, Some(20));
        assert_eq!(cli.urls, vec!["https://example.com".to_string()]);
        let cli = Cli::try_parse_from(["webclaw", "--scroll=5", "https://example.com"]).unwrap();
        assert_eq!(cli.scroll, Some(5));
    }

    #[test]
    fn json_output_carries_js_results_and_raw_html_takes_actions() {
        let result = empty_result(Some("t"), Some("https://example.com/"), "body");
        let json: serde_json::Value = serde_json::from_str(&with_js_results(
            &result,
            &[serde_json::json!(3), serde_json::json!({"a": 1})],
            true,
        ))
        .unwrap();
        assert_eq!(json["js_results"], serde_json::json!([3, {"a": 1}]));
        assert_eq!(json["content"]["markdown"], "body");
        assert!(
            Cli::try_parse_from([
                "webclaw",
                "https://example.com",
                "--actions",
                "[]",
                "--raw-html"
            ])
            .is_ok()
        );
    }

    #[test]
    fn a_scroll_count_after_a_space_gets_a_hint() {
        let cli = Cli::try_parse_from(["webclaw", "--scroll", "3", "https://example.com"]).unwrap();
        assert_eq!(
            one_url_error(&cli),
            "--actions and --scroll take one URL; for a scroll count write --scroll=3"
        );
        let cli =
            Cli::try_parse_from(["webclaw", "--scroll", "https://a.com", "https://b.com"]).unwrap();
        assert_eq!(one_url_error(&cli), "--actions and --scroll take one URL");
    }

    #[test]
    fn one_picker_at_a_time_and_tables_take_no_pick_options() {
        let parse = |extra: &[&str]| {
            let mut args = vec!["webclaw", "https://example.com"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        assert!(parse(&["--tables"]).is_ok());
        assert!(parse(&["--find-text", "a", "--exact", "--similar"]).is_ok());
        assert!(parse(&["--select", "a", "--similar", "--field", "x=b"]).is_ok());
        for extra in [
            &["--tables", "--select", "a"][..],
            &["--tables", "--xpath", "//a"],
            &["--tables", "--find-text", "a"],
            &["--tables", "--find-regex", "a"],
            &["--tables", "--similar"],
            &["--tables", "--field", "x=b"],
            &["--tables", "--exact"],
            &["--tables", "--case-sensitive"],
            &["--select", "a", "--find-text", "b"],
        ] {
            assert!(parse(extra).is_err(), "{extra:?}");
        }
    }

    #[test]
    fn chunk_flags_parse_and_refuse_modes_they_cannot_join() {
        let cli = Cli::try_parse_from([
            "webclaw",
            "https://example.com",
            "--chunk",
            "256",
            "--chunk-overlap",
            "32",
        ])
        .unwrap();
        assert_eq!(chunk_sizes(&cli), Some((256, 32)));
        for args in [
            vec!["webclaw", "https://example.com", "--chunk", "0"],
            vec!["webclaw", "https://example.com", "--chunk-overlap", "8"],
            vec![
                "webclaw",
                "https://example.com",
                "--chunk",
                "64",
                "--select",
                "a",
            ],
            vec![
                "webclaw",
                "https://example.com",
                "--chunk",
                "64",
                "--raw-html",
            ],
            vec![
                "webclaw",
                "https://example.com",
                "--chunk",
                "64",
                "--find-text",
                "a",
            ],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[cfg(feature = "browser")]
    #[tokio::test]
    async fn a_failed_save_pdf_leaves_an_existing_file_alone() {
        let dir = std::env::temp_dir().join(format!("webclaw-save-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("page.pdf");
        std::fs::write(&path, "earlier PDF").unwrap();
        let cli = Cli::try_parse_from([
            "webclaw",
            "https://example.com",
            "--cdp-url",
            "ws://127.0.0.1:9/no-browser",
            "--save-pdf",
            path.to_str().unwrap(),
        ])
        .unwrap();
        let saved = run_save(&cli, "https://example.com/", &path, true).await;
        let kept = std::fs::read_to_string(&path).unwrap();
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(saved.is_err());
        assert_eq!(kept, "earlier PDF");
        assert_eq!(leftovers, 1);
    }

    #[test]
    fn a_new_run_appends_to_an_existing_warc_with_its_own_warcinfo() {
        let dir = std::env::temp_dir().join(format!("webclaw-warc-append-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("site.warc");
        drop(open_warc(&path).unwrap());
        let earlier = std::fs::read(&path).unwrap();
        drop(open_warc(&path).unwrap());
        let file = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(file.starts_with(&earlier));
        let text = String::from_utf8_lossy(&file);
        assert_eq!(text.matches("WARC-Type: warcinfo").count(), 2);
    }

    #[test]
    fn a_warc_cut_inside_a_record_is_refused_and_left_alone() {
        let dir = std::env::temp_dir().join(format!("webclaw-warc-cut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["site.warc", "site.warc.gz"] {
            let path = dir.join(name);
            drop(open_warc(&path).unwrap());
            let whole = std::fs::read(&path).unwrap();
            std::fs::write(&path, &whole[..whole.len() - 5]).unwrap();
            let refused = open_warc(&path).err().map(|e| e.to_string());
            assert!(
                refused.as_deref().is_some_and(|e| e.contains("new file")),
                "{name}: {refused:?}"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                whole[..whole.len() - 5],
                "{name}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn warc_refuses_what_never_goes_over_http() {
        let check = |args: &[&str]| check_warc(&Cli::try_parse_from(args).unwrap());
        assert!(check(&["webclaw", "https://example.com", "--warc", "a.warc"]).is_ok());
        assert!(
            check(&[
                "webclaw",
                "https://example.com",
                "--warc",
                "a.warc",
                "--render",
                "always"
            ])
            .is_err()
        );
        assert!(check(&["webclaw", "--warc", "a.warc", "extractors"]).is_err());
        assert!(check(&["webclaw", "https://example.com", "--warc", "-"]).is_err());
        assert!(
            check(&[
                "webclaw",
                "--warc",
                "a.warc",
                "vertical",
                "github_repo",
                "https://github.com/a/b"
            ])
            .is_err()
        );
    }

    #[test]
    fn warc_goes_with_fetches_and_crawls_but_not_with_other_sources() {
        let parse = |extra: &[&str]| {
            let mut args = vec!["webclaw", "https://example.com", "--warc", "a.warc.gz"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        for fine in [
            &[][..],
            &["--crawl", "--depth", "2"],
            &["-f", "json"],
            &["--raw-html"],
        ] {
            assert!(parse(fine).is_ok(), "{fine:?}");
        }
        for refused in [
            &["--cache"][..],
            &["--cloud"],
            &["--stdin"],
            &["--file", "page.html"],
            &["--screenshot", "a.png"],
            &["--save-pdf", "a.pdf"],
            &["--save-mhtml", "a.mhtml"],
            &["--capture-network"],
            &["--full-page"],
            &["--paper", "a4"],
            &["--landscape"],
            &["--print-background"],
            &["--scale", "0.5"],
            &["--capture-types", "xhr"],
            &["--capture-credentials"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
        for refused in [
            &["--full-page"][..],
            &["--capture-types", "xhr"],
            &["--capture-credentials"],
        ] {
            let mut args = vec!["webclaw", "https://example.com", "--save-mhtml", "a.mhtml"];
            args.extend_from_slice(refused);
            assert!(Cli::try_parse_from(args).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn pdf_flags_need_save_pdf_and_refuse_other_outputs() {
        let parse = |extra: &[&str]| {
            let mut args = vec!["webclaw", "https://example.com"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        let cli = parse(&[
            "--save-pdf",
            "page.pdf",
            "--paper",
            "a4",
            "--landscape",
            "--print-background",
            "--scale",
            "0.8",
            "--wait-for",
            "main",
        ])
        .unwrap();
        assert!(matches!(cli.paper, PaperArg::A4));
        assert_eq!(cli.scale, 0.8);
        for extra in [
            &["--landscape"][..],
            &["--paper", "a4"],
            &["--print-background"],
            &["--scale", "2"],
            &["--save-pdf", "a.pdf", "--paper", "a3"],
            &["--save-pdf", "a.pdf", "--scale", "3"],
            &["--save-pdf", "a.pdf", "--scale", "0"],
            &["--save-pdf", "a.pdf", "--screenshot", "a.png"],
            &["--save-pdf", "a.pdf", "--select", "a"],
            &["--save-pdf", "a.pdf", "--crawl"],
            &["--save-pdf", "a.pdf", "--chunk", "64"],
            &["--save-pdf", "a.pdf", "--block", "images"],
        ] {
            assert!(parse(extra).is_err(), "{extra:?}");
        }
        assert!(parse(&["--screenshot", "a.png"]).is_ok());
        assert!(parse(&["--save-mhtml", "a.mhtml", "--wait-for", "main", "--scroll"]).is_ok());
        for extra in [
            &["--save-mhtml", "a.mhtml", "--save-pdf", "a.pdf"][..],
            &["--save-mhtml", "a.mhtml", "--screenshot", "a.png"],
            &["--save-mhtml", "a.mhtml", "--print-background"],
            &["--save-mhtml", "a.mhtml", "--crawl"],
            &["--save-mhtml", "a.mhtml", "--block", "images"],
            &["--save-mhtml", "a.mhtml", "--solve"],
            &["--save-mhtml", "a.mhtml", "--chunk", "64"],
            &["--save-mhtml", "a.mhtml", "--capture-network"],
            &["--save-mhtml", "a.mhtml", "--warc", "a.warc"],
        ] {
            assert!(parse(extra).is_err(), "{extra:?}");
        }
        for output in ["--screenshot", "--save-pdf", "--save-mhtml"] {
            for other in [
                &["-f", "json"][..],
                &["--summarize"],
                &["--cloud"],
                &["--output-dir", "out"],
                &["--diff-with", "old.json"],
                &["--brand"],
                &["--raw-html"],
                &["--pdf-mode", "fast"],
                &["--metadata"],
                &["--query", "price"],
                &["--extract-prompt", "title"],
                &["--include", "main"],
                &["--exclude", "nav"],
                &["--only-main-content"],
                &["--stdin"],
                &["--file", "page.html"],
            ] {
                let mut extra = vec![output, "a.out"];
                extra.extend_from_slice(other);
                assert!(parse(&extra).is_err(), "{extra:?}");
            }
        }
    }

    #[test]
    fn cloud_format_preserves_extraction_for_diff_and_llm_modes() {
        for args in [
            vec![
                "webclaw",
                "https://example.com",
                "--diff-with",
                "before.json",
            ],
            vec!["webclaw", "https://example.com", "--summarize", "2"],
            vec!["webclaw", "https://example.com", "--extract-json", "{}"],
            vec![
                "webclaw",
                "https://example.com",
                "--extract-prompt",
                "Title",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(cloud_scrape_format(&cli), "json");
        }
        let cli =
            Cli::try_parse_from(["webclaw", "https://example.com", "--format", "text"]).unwrap();
        assert_eq!(cloud_scrape_format(&cli), "text");
    }

    // issue #86: a single URL sourced only from --urls-file must be promoted to
    // a positional URL so it takes the single-scrape path (batch gates need >1).
    #[test]
    fn cloud_renderer_uses_requested_top_level_formats() {
        let response = serde_json::json!({"markdown": "**Markdown**", "text": "Plain text", "llm": "LLM text", "rawHtml": "<p>HTML</p>", "content": {"plain_text": "Old text"}});
        assert_eq!(
            cloud_text(&response, "text", "plain_text"),
            Some("Plain text")
        );
        assert_eq!(cloud_text(&response, "llm", "llm_text"), Some("LLM text"));
        assert_eq!(
            cloud_text(&response, "rawHtml", "raw_html"),
            Some("<p>HTML</p>")
        );
        let legacy = serde_json::json!({"content": {"plain_text": "Old text"}});
        assert_eq!(cloud_text(&legacy, "text", "plain_text"), Some("Old text"));
    }

    #[test]
    fn single_file_url_backfilled_into_positional() {
        let mut urls: Vec<String> = Vec::new();
        let entries = vec![("https://example.com".to_string(), None)];
        backfill_single_file_url(&mut urls, &entries);
        assert_eq!(urls, vec!["https://example.com".to_string()]);
    }

    #[test]
    fn positional_urls_left_untouched() {
        let mut urls = vec!["https://a.com".to_string()];
        let entries = vec![("https://a.com".to_string(), None)];
        backfill_single_file_url(&mut urls, &entries);
        assert_eq!(urls, vec!["https://a.com".to_string()]);
    }

    #[test]
    fn multiple_file_urls_not_backfilled() {
        // 2+ URLs already route to run_batch, so cli.urls stays empty here.
        let mut urls: Vec<String> = Vec::new();
        let entries = vec![
            ("https://a.com".to_string(), None),
            ("https://b.com".to_string(), None),
        ];
        backfill_single_file_url(&mut urls, &entries);
        assert!(urls.is_empty());
    }

    #[test]
    fn citations_refuse_modes_that_print_no_page_markdown() {
        for mode in [
            &["--select", "a"][..],
            &["--capture-network", ""],
            &["--xpath", "//a"],
            &["--find-text", "x"],
            &["--tables"],
            &["--map"],
            &["--brand"],
            &["--diff-with", "old.json"],
            &["--watch"],
            &["--summarize"],
            &["--extract-prompt", "x"],
            &["--chunk", "100"],
            &["--raw-html"],
        ] {
            let args = ["webclaw", "https://example.com", "--citations"]
                .into_iter()
                .chain(mode.iter().copied());
            assert!(Cli::try_parse_from(args).is_err(), "{mode:?}");
        }
        assert!(
            Cli::try_parse_from([
                "webclaw",
                "https://example.com",
                "--citations",
                "--metadata"
            ])
            .is_ok()
        );
    }

    #[test]
    fn citations_continue_across_pages_printed_together() {
        let pages = || {
            vec![
                empty_result(None, None, "[a](https://a.com)"),
                empty_result(None, None, "[b](https://b.com)"),
            ]
        };
        let mut together = pages();
        cite_pages(together.iter_mut(), true);
        assert!(together[1].content.markdown.starts_with("b[^2]"));
        let mut apart = pages();
        cite_pages(apart.iter_mut(), false);
        assert!(apart[1].content.markdown.starts_with("b[^1]"));
    }

    fn empty_result(title: Option<&str>, url: Option<&str>, markdown: &str) -> ExtractionResult {
        ExtractionResult {
            metadata: Metadata {
                title: title.map(str::to_string),
                description: None,
                author: None,
                published_date: None,
                language: None,
                url: url.map(str::to_string),
                site_name: None,
                image: None,
                favicon: None,
                word_count: markdown.split_whitespace().count(),
            },
            content: Content {
                markdown: markdown.to_string(),
                plain_text: markdown.to_string(),
                links: vec![],
                images: vec![],
                code_blocks: vec![],
                raw_html: None,
            },
            domain_data: None,
            structured_data: vec![],
        }
    }

    #[test]
    fn detect_empty_identifies_consent_redirect_url() {
        let result = empty_result(
            Some("Yahoo"),
            Some("https://guce.advertising.com/collectIdentifiers?sessionId=abc"),
            "Continue",
        );
        assert_eq!(detect_empty(&result), EmptyReason::ConsentWall);
    }

    #[test]
    fn detect_empty_identifies_short_consent_title() {
        let result = empty_result(
            Some("Before you continue"),
            Some("https://www.google.com/"),
            "Review privacy options",
        );
        assert_eq!(detect_empty(&result), EmptyReason::ConsentWall);
    }

    #[test]
    fn detect_empty_does_not_flag_real_content_with_consent_words() {
        let result = empty_result(
            Some("Cookie consent patterns explained"),
            Some("https://example.com/blog"),
            "This article explains cookie consent patterns for product teams with enough real body text to be useful. It covers consent banners, privacy controls, analytics configuration, regional requirements, product tradeoffs, implementation details, testing flows, debugging notes, accessibility needs, and operational lessons from real teams shipping public websites across multiple markets. It also explains measurement, rollout planning, copy review, support workflows, design constraints, release notes, and how to keep privacy choices understandable for users.",
        );
        assert_eq!(detect_empty(&result), EmptyReason::None);
    }

    #[test]
    fn url_to_filename_root() {
        assert_eq!(
            url_to_filename("https://example.com/", &OutputFormat::Markdown),
            "example_com/index.md"
        );
        assert_eq!(
            url_to_filename("https://example.com", &OutputFormat::Markdown),
            "example_com/index.md"
        );
    }

    #[test]
    fn url_to_filename_path() {
        assert_eq!(
            url_to_filename("https://example.com/docs/api", &OutputFormat::Markdown),
            "docs/api.md"
        );
    }

    #[test]
    fn url_to_filename_trailing_slash() {
        assert_eq!(
            url_to_filename("https://example.com/docs/api/", &OutputFormat::Markdown),
            "docs/api.md"
        );
    }

    #[test]
    fn url_to_filename_nested_path() {
        assert_eq!(
            url_to_filename("https://example.com/blog/my-post", &OutputFormat::Markdown),
            "blog/my-post.md"
        );
    }

    #[test]
    fn url_to_filename_query_params() {
        assert_eq!(
            url_to_filename("https://example.com/p?id=123", &OutputFormat::Markdown),
            "p_id_123.md"
        );
    }

    #[test]
    fn url_to_filename_json_format() {
        assert_eq!(
            url_to_filename("https://example.com/docs/api", &OutputFormat::Json),
            "docs/api.json"
        );
    }

    #[test]
    fn url_to_filename_text_format() {
        assert_eq!(
            url_to_filename("https://example.com/docs/api", &OutputFormat::Text),
            "docs/api.txt"
        );
    }

    #[test]
    fn url_to_filename_llm_format() {
        assert_eq!(
            url_to_filename("https://example.com/docs/api", &OutputFormat::Llm),
            "docs/api.md"
        );
    }

    #[test]
    fn url_to_filename_html_format() {
        assert_eq!(
            url_to_filename("https://example.com/docs/api", &OutputFormat::Html),
            "docs/api.html"
        );
    }

    #[test]
    fn url_to_filename_special_chars() {
        // Spaces and special chars get replaced with underscores
        assert_eq!(
            url_to_filename(
                "https://example.com/path%20with%20spaces",
                &OutputFormat::Markdown
            ),
            "path_20with_20spaces.md"
        );
    }

    #[test]
    fn write_to_file_creates_dirs() {
        let dir = std::env::temp_dir().join("webclaw_test_output_dir");
        let _ = std::fs::remove_dir_all(&dir);
        write_to_file(&dir, "nested/deep/file.md", "hello").unwrap();
        let content = std::fs::read_to_string(dir.join("nested/deep/file.md")).unwrap();
        assert_eq!(content, "hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn url_to_filename_strips_traversal_segments() {
        // `..` / `.` / empty path segments must not survive into the path.
        let out = url_to_filename(
            "https://example.com/../../etc/passwd",
            &OutputFormat::Markdown,
        );
        assert!(!out.contains(".."), "traversal leaked: {out}");
        assert_eq!(out, "etc/passwd.md");
        let out2 = url_to_filename("https://example.com/a/./b//c", &OutputFormat::Json);
        assert_eq!(out2, "a/b/c.json");
    }

    #[test]
    fn safe_relative_filename_rejects_escapes() {
        assert!(safe_relative_filename("../escape.md").is_err());
        assert!(safe_relative_filename("a/../../b.md").is_err());
        assert!(safe_relative_filename("/etc/passwd").is_err());
        assert!(safe_relative_filename("").is_err());
        // Normal nested relative names stay allowed.
        assert!(safe_relative_filename("nested/deep/file.md").is_ok());
        assert!(safe_relative_filename("./ok.md").is_ok());
    }

    #[test]
    fn write_to_file_refuses_traversal_filename() {
        let dir = std::env::temp_dir().join("webclaw_test_traversal_dir");
        let _ = std::fs::remove_dir_all(&dir);
        // CSV-supplied `url,filename` traversal attempt.
        let err = write_to_file(&dir, "../../tmp/webclaw_pwned.md", "x").unwrap_err();
        assert!(err.contains("refusing"), "unexpected error: {err}");
        assert!(
            !std::path::Path::new("/tmp/webclaw_pwned.md").exists(),
            "traversal write escaped the output dir"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // M14: URL truncation heuristic tests.
    #[test]
    fn looks_truncated_fires_on_trailing_ampersand() {
        // The most common shell-split shape: `?a=1&` lost the `b=2`.
        assert!(looks_truncated("https://example.com/?a=1&"));
        assert!(looks_truncated("https://example.com/path?key=val&"));
    }

    #[test]
    fn looks_truncated_fires_on_query_with_no_equals() {
        // `?foo` with no `=` is a strong signal the shell ate the `=value`.
        assert!(looks_truncated("https://example.com/?foo"));
        // Bare `?` (empty query) also looks like the shell ate the whole pair.
        assert!(looks_truncated("https://example.com/?"));
        // Same with a fragment after — strip fragment before checking.
        assert!(looks_truncated("https://example.com/?foo#section"));
    }

    #[test]
    fn looks_truncated_silent_on_clean_url() {
        // Normal URLs (no query, or query with at least one `=`) are clean.
        assert!(!looks_truncated("https://example.com/"));
        assert!(!looks_truncated("https://example.com/path/to/page"));
        assert!(!looks_truncated("https://example.com/?a=1"));
        assert!(!looks_truncated("https://example.com/?a=1&b=2"));
        assert!(!looks_truncated(
            "https://example.com/?a=1&b=2&c=hello%20world"
        ));
        // Hash anchors without a query are clean.
        assert!(!looks_truncated("https://example.com/page#section"));
    }

    #[test]
    fn looks_truncated_silent_with_url_encoded_assertion_modeled_via_skip() {
        // The --url-encoded flag suppresses the warning at the call site
        // (main.rs gates the eprintln! behind `if !cli.url_encoded`).
        // This test models the gate logic directly: when --url-encoded is set,
        // the warning branch is never entered, even on a truncated-looking URL.
        let url = "https://example.com/?a=1&";
        let url_encoded_flag = true;
        let should_warn = !url_encoded_flag && looks_truncated(url);
        assert!(
            !should_warn,
            "--url-encoded must suppress the warning even on URL ending with &"
        );

        // Sanity: same URL without --url-encoded does warn.
        let url_encoded_flag = false;
        let should_warn = !url_encoded_flag && looks_truncated(url);
        assert!(
            should_warn,
            "without --url-encoded, the warning should fire on URL ending with &"
        );
    }

    #[test]
    fn research_slug_truncation_is_char_safe() {
        // Multibyte query: byte-slicing at 50 would panic mid-codepoint.
        let query = "日本語".repeat(40); // 120 chars, 3 bytes each
        let slug: String = query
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
        let slug: String = slug.chars().take(50).collect();
        assert!(slug.chars().count() <= 50);
        // Round-trips through formatting without panicking.
        let _ = format!("research-{slug}.json");
    }

    #[test]
    fn a_capture_pattern_needs_an_equals_sign() {
        let cli =
            Cli::try_parse_from(["webclaw", "--capture-network", "https://example.com"]).unwrap();
        assert_eq!(cli.capture_network.as_deref(), Some(""));
        assert_eq!(cli.urls, ["https://example.com"]);
        let cli =
            Cli::try_parse_from(["webclaw", "--capture-network=/api/", "https://example.com"])
                .unwrap();
        assert_eq!(cli.capture_network.as_deref(), Some("/api/"));
    }

    #[test]
    fn a_capture_refuses_page_options_it_would_ignore() {
        let parse = |extra: &[&str]| {
            let mut args = vec!["webclaw", "https://example.com", "--capture-network"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        assert!(parse(&[]).is_ok());
        for extra in [
            &["-f", "markdown"][..],
            &["--query", "price"],
            &["--chunk", "200"],
            &["--include", "main"],
            &["--exclude", "nav"],
            &["--only-main-content"],
            &["--metadata"],
        ] {
            assert!(parse(extra).is_err(), "{extra:?} was accepted");
        }
    }
}

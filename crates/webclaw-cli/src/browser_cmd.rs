//! Browser-backed CLI subcommands: `--render`, `--screenshot`, `--capture-network`,
//! `--save-pdf`, `--save-mhtml`, page actions, and browser pool lifecycle.

use std::path::Path;
#[cfg(feature = "browser")]
use std::path::PathBuf;
#[cfg(feature = "browser")]
use std::sync::Arc;

use webclaw_fetch::{FetchConfig, FetchResult};

use crate::args::Cli;
#[cfg(feature = "browser")]
use crate::args::PaperArg;
#[cfg(feature = "browser")]
use crate::{build_fetch_config, collect_urls};

#[cfg(not(feature = "browser"))]
const NO_BROWSER_ERR: &str =
    "this webclaw build has no browser support; build it with `--features browser`";

#[cfg(feature = "browser")]
pub(crate) fn render_pool(
    cli: &Cli,
    config: &FetchConfig,
) -> Arc<webclaw_fetch::render::RenderPool> {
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

#[cfg(feature = "browser")]
pub(crate) fn page_actions(cli: &Cli) -> Result<Vec<webclaw_fetch::render::Action>, String> {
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

pub(crate) fn one_url_error(cli: &Cli) -> String {
    let error = "--actions and --scroll take one URL";
    match cli.urls.iter().find(|u| u.parse::<u32>().is_ok()) {
        Some(count) if cli.scroll.is_some() => {
            format!("{error}; for a scroll count write --scroll={count}")
        }
        _ => error.to_string(),
    }
}

pub(crate) fn print_script_results(results: &[serde_json::Value]) {
    for (i, value) in results.iter().enumerate() {
        eprintln!("js_results[{i}]: {value}");
    }
}

#[cfg(feature = "browser")]
pub(crate) async fn render_page(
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
pub(crate) async fn render_page(
    _cli: &Cli,
    _config: &FetchConfig,
    _url: &str,
) -> Result<(FetchResult, Vec<serde_json::Value>), String> {
    Err(NO_BROWSER_ERR.into())
}

#[cfg(feature = "browser")]
pub(crate) async fn run_screenshot(cli: &Cli, url: &str, path: &Path) -> Result<(), String> {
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

#[cfg(not(feature = "browser"))]
pub(crate) async fn run_screenshot(_cli: &Cli, _url: &str, _path: &Path) -> Result<(), String> {
    Err(NO_BROWSER_ERR.into())
}

#[cfg(feature = "browser")]
pub(crate) async fn run_capture(cli: &Cli, url: &str, pattern: &str) -> Result<(), String> {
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
pub(crate) async fn run_capture(_cli: &Cli, _url: &str, _pattern: &str) -> Result<(), String> {
    Err(NO_BROWSER_ERR.into())
}

#[cfg(feature = "browser")]
pub(crate) async fn run_save(cli: &Cli, url: &str, path: &Path, pdf: bool) -> Result<(), String> {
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
pub(crate) async fn run_save(
    _cli: &Cli,
    _url: &str,
    _path: &Path,
    _pdf: bool,
) -> Result<(), String> {
    Err(NO_BROWSER_ERR.into())
}

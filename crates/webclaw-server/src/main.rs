//! webclaw-server — minimal REST API for self-hosting webclaw extraction.
//!
//! This is the OSS reference server. It is intentionally small:
//! single binary, stateless, no database, no job queue. It wraps the
//! same extraction crates the CLI and MCP server use, exposed over
//! HTTP with JSON shapes that mirror the hosted API at
//! api.webclaw.io where the underlying capability exists in OSS.
//!
//! Hosted-only features (anti-bot bypass, JS rendering, async crawl
//! jobs, multi-tenant auth, billing) are *not* implemented here and
//! never will be — they're closed-source. See the docs for the full
//! "what self-hosting gives you vs. what the cloud gives you" matrix.

mod auth;
mod error;
mod routes;
mod state;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    extract::{Request, State},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::info;
use tracing_subscriber::{EnvFilter, fmt};

use crate::error::ApiError;
use crate::state::AppState;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Parser, Debug)]
#[command(
    name = "webclaw-server",
    version,
    about = "Minimal self-hosted REST API for webclaw extraction.",
    long_about = "Stateless single-binary REST API. Wraps the OSS extraction \
                  crates over HTTP. For the full hosted platform (anti-bot, \
                  JS render, async jobs, multi-tenant), use api.webclaw.io."
)]
struct Args {
    /// Port to listen on. Env: WEBCLAW_PORT.
    #[arg(short, long, env = "WEBCLAW_PORT", default_value_t = 3000)]
    port: u16,

    /// Host to bind to. Env: WEBCLAW_HOST.
    /// Default `127.0.0.1` keeps the server local-only; set to
    /// `0.0.0.0` to expose on all interfaces (only do this with
    /// `--api-key` set or behind a reverse proxy that adds auth).
    #[arg(long, env = "WEBCLAW_HOST", default_value = "127.0.0.1")]
    host: IpAddr,

    /// Optional bearer token. Env: WEBCLAW_API_KEY. When set, every
    /// `/v1/*` request must present `Authorization: Bearer <key>`.
    /// When unset, the server runs in open mode (no auth) — only
    /// safe on a local-bound interface or behind another auth layer.
    #[arg(long, env = "WEBCLAW_API_KEY", hide_env_values = true)]
    api_key: Option<String>,

    /// Most `/v1/*` requests handled at once; the rest wait their turn.
    /// Env: WEBCLAW_MAX_CONCURRENCY.
    #[arg(long, env = "WEBCLAW_MAX_CONCURRENCY", default_value_t = 20)]
    max_concurrency: usize,

    /// Tracing filter. Env: RUST_LOG.
    #[arg(long, env = "RUST_LOG", default_value = "info,webclaw_server=info")]
    log: String,

    /// Allow in-process QuickJS evaluation of inline `<script>` tags.
    /// Env: WEBCLAW_ALLOW_INLINE_JS. Off by default.
    #[arg(long, env = "WEBCLAW_ALLOW_INLINE_JS", default_value_t = false)]
    allow_inline_js: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    fmt()
        .with_env_filter(EnvFilter::try_new(&args.log).unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        .compact()
        .init();

    if let Some(reason) = refuse_to_start(
        args.host,
        args.api_key.as_deref(),
        std::env::var_os("WEBCLAW_ALLOW_OPEN_PUBLIC").is_some(),
    ) {
        anyhow::bail!(reason);
    }

    configure_inline_js(args.allow_inline_js)?;

    let state = AppState::new(args.api_key.clone())?;

    let v1 = Router::new()
        .route("/scrape", post(routes::scrape::scrape))
        .route(
            "/scrape/{vertical}",
            post(routes::structured::scrape_vertical),
        )
        .route("/crawl", post(routes::crawl::crawl))
        .route("/map", post(routes::map::map))
        .route("/search", post(routes::search::search))
        .route("/batch", post(routes::batch::batch))
        .route("/extract", post(routes::extract::extract))
        .route("/extractors", get(routes::structured::list_extractors))
        .route("/summarize", post(routes::summarize::summarize_route))
        .route("/diff", post(routes::diff::diff_route))
        .route("/brand", post(routes::brand::brand))
        .layer(from_fn_with_state(
            Arc::new(tokio::sync::Semaphore::new(args.max_concurrency.max(1))),
            limit_work,
        ))
        .layer(from_fn_with_state(state.clone(), auth::require_bearer));
    let open_mode = args.api_key.is_none();
    let v1 = if open_mode {
        v1.layer(from_fn_with_state(
            args.host.to_canonical().is_loopback(),
            auth::require_local_origin,
        ))
    } else {
        v1
    };
    let allowed_origins = if open_mode {
        AllowOrigin::predicate(|origin, _| origin.to_str().is_ok_and(auth::is_loopback_origin))
    } else {
        AllowOrigin::any()
    };

    let app = Router::new()
        .route("/health", get(routes::health::health))
        .nest("/v1", v1)
        .layer(
            CorsLayer::new()
                .allow_origin(allowed_origins)
                .allow_methods(Any)
                .allow_headers(Any)
                .max_age(Duration::from_secs(3600)),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let addr = SocketAddr::from((args.host, args.port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let auth_status = if args.api_key.is_some() {
        "bearer auth required"
    } else {
        "open mode (no auth)"
    };
    info!(%addr, mode = auth_status, "webclaw-server listening");

    axum::serve(listener, app).await?;
    Ok(())
}

fn configure_inline_js(allow: bool) -> anyhow::Result<()> {
    webclaw_core::set_inline_js_enabled(allow);
    if allow && !webclaw_core::inline_js_enabled() {
        anyhow::bail!(
            "WEBCLAW_ALLOW_INLINE_JS is enabled, but webclaw-server was built without the quickjs feature"
        );
    }
    Ok(())
}

async fn limit_work(
    State(permits): State<Arc<tokio::sync::Semaphore>>,
    req: Request,
    next: Next,
) -> Response {
    let work = async {
        let _permit = permits.acquire().await;
        next.run(req).await
    };
    match tokio::time::timeout(REQUEST_TIMEOUT, work).await {
        Ok(response) => response,
        Err(_) => ApiError::Timeout.into_response(),
    }
}

fn refuse_to_start(host: IpAddr, api_key: Option<&str>, allow_open: bool) -> Option<String> {
    match api_key {
        Some(key) if key.trim().is_empty() => {
            Some("WEBCLAW_API_KEY is set but empty; set a real key or unset it".to_string())
        }
        None if !host.to_canonical().is_loopback() && !allow_open => Some(format!(
            "refusing to bind {host} without WEBCLAW_API_KEY; set WEBCLAW_API_KEY or WEBCLAW_ALLOW_OPEN_PUBLIC=1 to override"
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_mode_only_on_loopback_unless_overridden() {
        let lan: IpAddr = "192.168.1.10".parse().unwrap();
        let any: IpAddr = "0.0.0.0".parse().unwrap();
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(refuse_to_start(lan, None, false).is_some());
        assert!(refuse_to_start(any, None, false).is_some());
        assert!(refuse_to_start("::".parse().unwrap(), None, false).is_some());
        assert!(refuse_to_start(local, None, false).is_none());
        assert!(refuse_to_start("::1".parse().unwrap(), None, false).is_none());
        assert!(refuse_to_start(lan, None, true).is_none());
        assert!(refuse_to_start(lan, Some("k"), false).is_none());
    }

    #[test]
    fn empty_api_key_is_refused() {
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(refuse_to_start(local, Some(""), false).is_some());
        assert!(refuse_to_start(local, Some("  "), true).is_some());
    }

    #[test]
    fn inline_js_server_default_and_opt_in() {
        let default_args = Args::parse_from(["webclaw-server"]);
        assert!(!default_args.allow_inline_js);
        configure_inline_js(default_args.allow_inline_js).unwrap();
        assert!(!webclaw_core::inline_js_enabled());

        let opt_in_args = Args::parse_from(["webclaw-server", "--allow-inline-js"]);
        assert!(opt_in_args.allow_inline_js);
        let result = configure_inline_js(opt_in_args.allow_inline_js);
        #[cfg(feature = "quickjs")]
        {
            assert!(result.is_ok());
            assert!(webclaw_core::inline_js_enabled());
        }
        #[cfg(not(feature = "quickjs"))]
        {
            assert!(result.is_err());
            assert!(!webclaw_core::inline_js_enabled());
        }
        webclaw_core::set_inline_js_enabled(false);
    }
}

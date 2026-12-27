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
#![cfg_attr(
    not(test),
    deny(clippy::panic, clippy::unwrap_used, clippy::expect_used)
)]
//! never will be — they're closed-source. See the docs for the full
//! "what self-hosting gives you vs. what the cloud gives you" matrix.

mod auth;
mod error;
mod llm;
mod routes;
mod state;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    body::{Body, HttpBody},
    extract::{Request, State},
    http::{HeaderName, HeaderValue, header},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use futures_util::StreamExt;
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
    webclaw_fetch::raise_open_file_limit();
    let args = Args::parse();

    fmt()
        .with_env_filter(EnvFilter::try_new(&args.log).unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        .compact()
        .init();

    if let Some(reason) = refuse_to_start(
        args.host,
        args.api_key.as_deref(),
        open_public_allowed(std::env::var("WEBCLAW_ALLOW_OPEN_PUBLIC").ok().as_deref()),
    ) {
        anyhow::bail!(reason);
    }

    configure_inline_js(args.allow_inline_js)?;

    let state = AppState::new(args.api_key.clone())?;

    let v1 = Router::new()
        .route("/scrape", post(routes::scrape::scrape))
        .route("/crawl", post(routes::crawl::crawl))
        .route("/map", post(routes::map::map))
        .route("/search", post(routes::search::search))
        .route(
            "/batch",
            post(routes::batch::batch).layer(from_fn(deprecated_scrape_alias)),
        )
        .route(
            "/extract",
            post(routes::extract::extract).layer(from_fn(deprecated_scrape_alias)),
        )
        .route(
            "/summarize",
            post(routes::summarize::summarize_route).layer(from_fn(deprecated_scrape_alias)),
        )
        .route(
            "/diff",
            post(routes::diff::diff_route).layer(from_fn(deprecated_scrape_alias)),
        )
        .route(
            "/brand",
            post(routes::brand::brand).layer(from_fn(deprecated_scrape_alias)),
        )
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

/// RFC 8594 soft-deprecation headers for legacy endpoints superseded by `POST /v1/scrape`.
async fn deprecated_scrape_alias(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("deprecation"),
        HeaderValue::from_static("true"),
    );
    headers.insert(
        header::LINK,
        HeaderValue::from_static("</v1/scrape>; rel=\"successor-version\""),
    );
    response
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
    limit_work_until(permits, req, next, REQUEST_TIMEOUT).await
}

async fn limit_work_until(
    permits: Arc<tokio::sync::Semaphore>,
    req: Request,
    next: Next,
    timeout: Duration,
) -> Response {
    let deadline = tokio::time::Instant::now() + timeout;
    let work = async {
        let permit = permits.acquire_owned().await.ok();
        (permit, next.run(req).await)
    };
    let Ok((permit, response)) = tokio::time::timeout_at(deadline, work).await else {
        return ApiError::Timeout.into_response();
    };
    let (parts, body) = response.into_parts();
    if body.size_hint().exact().is_some() {
        return Response::from_parts(parts, body);
    }
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finished_by_task = Arc::clone(&finished);
    tokio::spawn(async move {
        let _permit = permit;
        let mut stream = body.into_data_stream();
        let expired = tokio::time::sleep_until(deadline);
        tokio::pin!(expired);
        loop {
            let chunk = tokio::select! {
                chunk = stream.next() => chunk,
                _ = tx.closed() => None,
                _ = &mut expired => None,
            };
            let Some(chunk) = chunk else {
                finished_by_task.store(!expired.is_elapsed(), std::sync::atomic::Ordering::Release);
                break;
            };
            tokio::select! {
                sent = tx.send(chunk) => if sent.is_err() { break },
                _ = &mut expired => break,
            }
        }
    });
    let guarded = futures_util::stream::unfold(Some(rx), move |rx| {
        let finished = Arc::clone(&finished);
        async move {
            let mut rx = rx?;
            match rx.recv().await {
                Some(chunk) => Some((chunk, Some(rx))),
                None if finished.load(std::sync::atomic::Ordering::Acquire) => None,
                None => Some((
                    Err(axum::Error::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "request deadline exceeded",
                    ))),
                    None,
                )),
            }
        }
    });
    Response::from_parts(parts, Body::from_stream(guarded))
}

fn open_public_allowed(value: Option<&str>) -> bool {
    value == Some("1")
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

    fn limited_app(permits: usize, timeout: Duration) -> Router {
        let endless = || async {
            Body::from_stream(futures_util::stream::pending::<
                Result<axum::body::Bytes, std::convert::Infallible>,
            >())
        };
        let permits = Arc::new(tokio::sync::Semaphore::new(permits));
        Router::new()
            .route("/stream", get(endless))
            .route(
                "/flood",
                get(|| async {
                    Body::from_stream(futures_util::stream::repeat_with(|| {
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![
                            b'x';
                            65536
                        ]))
                    }))
                }),
            )
            .route("/plain", get(|| async { "ok" }))
            .route(
                "/partial",
                get(|| async {
                    let first = futures_util::stream::once(async {
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                            b"{\"url\":\"a\"}\n",
                        ))
                    });
                    Body::from_stream(first.chain(futures_util::stream::pending()))
                }),
            )
            .route(
                "/complete",
                get(|| async {
                    Body::from_stream(futures_util::stream::once(async {
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(b"done\n"))
                    }))
                }),
            )
            .layer(from_fn_with_state(
                (permits, timeout),
                |State((permits, timeout)): State<(Arc<tokio::sync::Semaphore>, Duration)>,
                 req: Request,
                 next: Next| limit_work_until(permits, req, next, timeout),
            ))
    }

    async fn serve(app: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    async fn open(addr: SocketAddr, path: &str) -> (tokio::net::TcpStream, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
        conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            conn.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        (conn, String::from_utf8(head).unwrap())
    }

    #[tokio::test]
    async fn streamed_body_holds_its_permit_until_dropped() {
        let addr = serve(limited_app(1, Duration::from_secs(300))).await;
        let (first, head) = open(addr, "/stream").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let blocked = tokio::time::timeout(Duration::from_millis(300), open(addr, "/plain")).await;
        assert!(
            blocked.is_err(),
            "second request ran while a stream held the only permit"
        );
        drop(first);
        let (_, head) = tokio::time::timeout(Duration::from_secs(5), open(addr, "/plain"))
            .await
            .expect("permit released when the stream was dropped");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    }

    async fn read_to_close(conn: &mut tokio::net::TcpStream) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let mut all = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut all))
            .await
            .expect("connection closed")
            .ok();
        all
    }

    #[tokio::test]
    async fn timed_out_stream_is_cut_off_not_completed() {
        let addr = serve(limited_app(1, Duration::from_millis(300))).await;
        let (mut conn, _) = open(addr, "/partial").await;
        let body = read_to_close(&mut conn).await;
        assert!(String::from_utf8_lossy(&body).contains("{\"url\":\"a\"}"));
        assert!(
            !body.ends_with(b"0\r\n\r\n"),
            "a timed-out stream must not end with the final chunk"
        );
        let (_, head) = tokio::time::timeout(Duration::from_secs(5), open(addr, "/plain"))
            .await
            .expect("permit released at the deadline");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    }

    #[tokio::test]
    async fn finished_stream_still_ends_cleanly() {
        use tokio::io::AsyncReadExt;
        let addr = serve(limited_app(1, Duration::from_secs(300))).await;
        let (mut conn, _) = open(addr, "/complete").await;
        let mut tail = Vec::new();
        let mut buf = [0u8; 64];
        tokio::time::timeout(Duration::from_secs(5), async {
            while !tail.ends_with(b"0\r\n\r\n") {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0, "connection closed before the final chunk");
                tail.extend_from_slice(&buf[..n]);
            }
        })
        .await
        .expect("finished stream ends with the final chunk");
    }

    #[tokio::test]
    async fn client_that_stops_reading_loses_its_permit_at_the_deadline() {
        let addr = serve(limited_app(1, Duration::from_secs(2))).await;
        let (stalled, head) = open(addr, "/flood").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let (_, head) = tokio::time::timeout(Duration::from_secs(8), open(addr, "/plain"))
            .await
            .expect("permit released at the deadline although the client never read");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        drop(stalled);
    }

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
    fn open_public_override_needs_the_value_1() {
        assert!(open_public_allowed(Some("1")));
        for value in [None, Some(""), Some("0"), Some("false"), Some("no")] {
            assert!(!open_public_allowed(value), "{value:?}");
        }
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

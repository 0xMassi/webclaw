//! Builds the LLM provider chain for one request.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tracing::{info, warn};
use webclaw_llm::providers::ollama::OllamaProvider;
use webclaw_llm::{LlmProvider, ProviderChain};

const STALL: Duration = Duration::from_secs(1);
const RECHECK_PAUSE: Duration = Duration::from_secs(1);

static OLLAMA_STALLED: AtomicBool = AtomicBool::new(false);

pub(crate) async fn provider_chain() -> ProviderChain {
    let others = ProviderChain::cloud_default().await;
    if others.is_empty() {
        return ProviderChain::default().await;
    }
    if OLLAMA_STALLED.load(Ordering::Relaxed) {
        return others;
    }
    let started = Instant::now();
    let chain = ProviderChain::default().await;
    let stalled = chain.len() == others.len() && started.elapsed() >= STALL;
    if stalled && !OLLAMA_STALLED.swap(true, Ordering::Relaxed) {
        warn!("Ollama does not answer; using the other LLM providers until it does");
        tokio::spawn(async {
            let ollama = OllamaProvider::new(None, None);
            while !ollama.is_available().await {
                tokio::time::sleep(RECHECK_PAUSE).await;
            }
            OLLAMA_STALLED.store(false, Ordering::Relaxed);
            info!("Ollama answers again");
        });
    }
    chain
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;
    use tokio::sync::Semaphore;

    use super::*;
    use crate::routes::summarize::summarize_content;

    const REQUESTS: usize = 4;

    #[tokio::test]
    #[ignore = "run by a_stalled_ollama_is_waited_for_once with its own environment"]
    async fn summaries_with_a_stalled_ollama() {
        for _ in 0..REQUESTS {
            let summary = summarize_content("Some page text.", None, None).await;
            assert_eq!(summary.unwrap(), "other");
        }
        while summarize_content("Some page text.", None, None)
            .await
            .unwrap()
            != "ollama"
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_stalled_ollama_is_waited_for_once() {
        let probes = Arc::new(AtomicUsize::new(0));
        let probes_at_last_request = Arc::new(AtomicUsize::new(0));
        let answering = Arc::new(Semaphore::new(0));
        let tags = {
            let (probes, answering) = (probes.clone(), answering.clone());
            get(async move || {
                if probes.fetch_add(1, Ordering::SeqCst) == 0 {
                    tokio::time::sleep(STALL).await;
                    return StatusCode::INTERNAL_SERVER_ERROR;
                }
                let _answering = answering.acquire().await;
                StatusCode::OK
            })
        };
        let completions = {
            let (at_last, served) = (probes_at_last_request.clone(), AtomicUsize::new(0));
            let served = Arc::new(served);
            post(async move || {
                if served.fetch_add(1, Ordering::SeqCst) + 1 == REQUESTS {
                    at_last.store(probes.load(Ordering::SeqCst), Ordering::SeqCst);
                    answering.add_permits(1);
                }
                Json(json!({"choices": [{"message": {"content": "other"}}]}))
            })
        };
        let app = Router::new()
            .route("/api/tags", tags)
            .route(
                "/api/chat",
                post(async || Json(json!({"message": {"content": "ollama"}}))),
            )
            .route("/v1/chat/completions", completions);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let run = tokio::task::spawn_blocking(move || {
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "summaries_with_a_stalled_ollama"])
                .env("OLLAMA_HOST", &base)
                .env("OPENAI_API_KEY", "fake")
                .env("OPENAI_BASE_URL", format!("{base}/v1"))
                .env("NO_PROXY", "127.0.0.1")
                .env_remove("GEMINI_API_KEY")
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("ATLASCLOUD_API_KEY")
                .env_remove("ORCAROUTER_API_KEY")
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        let output = String::from_utf8_lossy(&run.stdout);
        assert!(
            run.status.success() && output.contains("1 passed"),
            "{output}"
        );
        let probes = probes_at_last_request.load(Ordering::SeqCst);
        assert!(
            probes <= 2,
            "{REQUESTS} requests may cost one failed probe and one recheck, not {probes}"
        );
    }
}

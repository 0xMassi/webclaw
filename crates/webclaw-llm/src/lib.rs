//! webclaw-llm: LLM integration with local-first hybrid architecture.
//!
//! Provider chain tries Ollama (local) first, falls back to OpenAI, then Gemini, then Anthropic.
//! Provides schema-based extraction, prompt extraction, and summarization
//! on top of webclaw-core's content pipeline.
#![cfg_attr(
    not(test),
    deny(clippy::exit, clippy::panic, clippy::unwrap_used, clippy::expect_used)
)]

pub mod chain;
pub mod clean;
pub mod error;
pub mod extract;
pub mod provider;
pub mod providers;
pub mod summarize;
#[cfg(test)]
pub(crate) mod testing;

pub use chain::ProviderChain;
pub use clean::strip_thinking_tags;
pub use error::LlmError;
pub use provider::{CompletionRequest, LlmProvider, Message};

const MAX_CONTENT_CHARS: usize = 400_000;

pub(crate) fn clip_content(content: &str) -> String {
    match content.char_indices().nth(MAX_CONTENT_CHARS) {
        Some((end, _)) => content[..end].to_string(),
        None => content.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn content_sent_to_the_provider_is_clipped_on_a_char_boundary() {
        let long = "é".repeat(super::MAX_CONTENT_CHARS + 10);
        assert_eq!(
            super::clip_content(&long).chars().count(),
            super::MAX_CONTENT_CHARS
        );
        assert_eq!(super::clip_content("short"), "short");
    }
}

/// Anthropic provider — Claude models via api.anthropic.com.
/// Anthropic's API differs from OpenAI: system message is a top-level param,
/// not part of the messages array.
use async_trait::async_trait;
use serde_json::json;

use crate::clean::strip_thinking_tags;
use crate::error::LlmError;
use crate::provider::{CompletionRequest, LlmProvider};

use super::{load_api_key, shared_http_client};

const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub struct AnthropicProvider {
    client: reqwest::Client,
    key: String,
    base_url: String,
    default_model: String,
}

impl AnthropicProvider {
    /// Returns `None` if no API key is available (param or env).
    pub fn new(key_override: Option<String>, model: Option<String>) -> Option<Self> {
        Self::with_base_url(key_override, None, model)
    }

    /// Returns `None` if no API key is available (param or env).
    pub fn with_base_url(
        key_override: Option<String>,
        base_url: Option<String>,
        model: Option<String>,
    ) -> Option<Self> {
        let key = load_api_key(key_override, "ANTHROPIC_API_KEY")?;

        Some(Self {
            client: shared_http_client(),
            key,
            base_url: base_url
                .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok())
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE_URL.into())
                .trim_end_matches('/')
                .to_string(),
            default_model: model
                .or_else(|| std::env::var("ANTHROPIC_MODEL").ok())
                .unwrap_or_else(|| "claude-sonnet-4-6".into()),
        })
    }

    pub fn default_model(&self) -> &str {
        &self.default_model
    }

    fn messages_url(&self) -> String {
        if self.base_url.ends_with("/messages") {
            self.base_url.clone()
        } else {
            format!("{}/messages", self.base_url)
        }
    }

    fn request_body(&self, request: &CompletionRequest, model: &str) -> serde_json::Value {
        let system_content: Option<&str> = request
            .messages
            .iter()
            .find(|m| m.role == "system")
            .map(|m| m.content.as_str());

        let messages: Vec<serde_json::Value> = request
            .messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| json!({ "role": m.role, "content": m.content }))
            .collect();

        let mut body = json!({
            "model": model,
            "messages": messages,
            "max_tokens": request.max_tokens.unwrap_or(4096),
        });

        if let Some(system) = system_content {
            body["system"] = json!(system);
        }
        if let Some(temp) = request.temperature {
            body["temperature"] = json!(temp);
        }

        body
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn complete(&self, request: &CompletionRequest) -> Result<String, LlmError> {
        let model = if request.model.is_empty() {
            &self.default_model
        } else {
            &request.model
        };

        let body = self.request_body(request, model);

        let resp = self
            .client
            .post(self.messages_url())
            .header("x-api-key", &self.key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let safe_text = super::error_snippet(resp).await;
            return Err(LlmError::ProviderError(format!(
                "anthropic returned {status}: {safe_text}"
            )));
        }

        let json = super::response_json_capped(resp).await?;
        let raw = response_text(&json)
            .ok_or_else(|| LlmError::InvalidJson("no text block in anthropic response".into()))?;

        Ok(strip_thinking_tags(raw))
    }

    async fn is_available(&self) -> bool {
        !self.key.is_empty()
    }

    fn name(&self) -> &str {
        "anthropic"
    }
}

fn response_text(json: &serde_json::Value) -> Option<&str> {
    json["content"]
        .as_array()?
        .iter()
        .find(|block| block["type"] == "text")?["text"]
        .as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_text_skips_leading_thinking_block() {
        let json = json!({"content": [
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "text", "text": "answer"}
        ]});
        assert_eq!(response_text(&json), Some("answer"));
    }

    #[test]
    fn response_text_is_none_without_a_text_block() {
        let json = json!({"content": [{"type": "thinking", "thinking": ""}]});
        assert_eq!(response_text(&json), None);
    }

    #[test]
    fn empty_key_returns_none() {
        assert!(AnthropicProvider::new(Some(String::new()), None).is_none());
    }

    #[test]
    fn explicit_key_constructs() {
        let provider =
            AnthropicProvider::new(Some("sk-ant-test".into()), None).expect("should construct");
        assert_eq!(provider.name(), "anthropic");
        assert_eq!(provider.default_model, "claude-sonnet-4-6");
        assert_eq!(provider.key, "sk-ant-test");
        assert_eq!(provider.base_url, "https://api.anthropic.com/v1");
        assert_eq!(
            provider.messages_url(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn custom_model() {
        let provider =
            AnthropicProvider::new(Some("sk-ant-test".into()), Some("claude-3-haiku".into()))
                .unwrap();
        assert_eq!(provider.default_model, "claude-3-haiku");
    }

    #[test]
    fn default_model_accessor() {
        let provider = AnthropicProvider::new(Some("sk-ant-test".into()), None).unwrap();
        assert_eq!(provider.default_model(), "claude-sonnet-4-6");
    }

    #[test]
    fn custom_base_url_appends_messages_path() {
        let provider = AnthropicProvider::with_base_url(
            Some("sk-ant-test".into()),
            Some("https://proxy.example.test/anthropic/v1/".into()),
            None,
        )
        .unwrap();
        assert_eq!(provider.base_url, "https://proxy.example.test/anthropic/v1");
        assert_eq!(
            provider.messages_url(),
            "https://proxy.example.test/anthropic/v1/messages"
        );
    }

    #[test]
    fn custom_full_messages_url_is_not_doubled() {
        let provider = AnthropicProvider::with_base_url(
            Some("sk-ant-test".into()),
            Some("https://proxy.example.test/v1/messages".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            provider.messages_url(),
            "https://proxy.example.test/v1/messages"
        );
    }

    #[test]
    fn request_body_forwards_temperature_and_system() {
        let provider = AnthropicProvider::new(Some("sk-ant-test".into()), None).unwrap();
        let req = CompletionRequest {
            model: String::new(),
            messages: vec![
                crate::provider::Message {
                    role: "system".into(),
                    content: "Be brief.".into(),
                },
                crate::provider::Message {
                    role: "user".into(),
                    content: "Hello".into(),
                },
            ],
            temperature: Some(0.0),
            max_tokens: Some(128),
            json_mode: false,
        };
        let body = provider.request_body(&req, provider.default_model());
        assert_eq!(body["system"], "Be brief.");
        assert_eq!(body["temperature"], 0.0);
        assert_eq!(body["max_tokens"], 128);
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    // Env var fallback tests mutate process-global state and race with parallel tests.
    // The code path is trivial (load_api_key -> env::var().ok()). Run in isolation if needed:
    //   cargo test -p webclaw-llm env_var -- --ignored --test-threads=1
    #[test]
    #[ignore = "mutates process env; run with --test-threads=1"]
    fn env_var_key_fallback() {
        unsafe { std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-env") };
        let provider = AnthropicProvider::new(None, None).expect("should construct from env");
        assert_eq!(provider.key, "sk-ant-env");
        unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
    }

    #[test]
    #[ignore = "mutates process env; run with --test-threads=1"]
    fn no_key_returns_none() {
        unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
        assert!(AnthropicProvider::new(None, None).is_none());
    }
}

//! Telnyx AI inference model_provider.

use crate::traits::{ChatMessage, ModelProvider};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use zeroclaw_api::model_provider::BASELINE_TIMEOUT_SECS;

/// Telnyx Inference Engine public endpoint.
pub(crate) const BASE_URL: &str = "https://api.telnyx.com/v2/ai";

// Scope the loopback endpoint to one provider construction.
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_BASE_URL: String; }

pub struct TelnyxModelProvider {
    /// `[providers.models.telnyx.<alias>]` config-key alias.
    alias: String,
    /// Telnyx API key
    api_key: Option<String>,
    max_tokens: Option<u32>,
    timeout_secs: u64,
    #[cfg(test)]
    test_base_url: Option<String>,
}

/// Typed builder for [`TelnyxModelProvider`].
///
/// Only `alias` is required; `api_key` falls back to the
/// `TELNYX_API_KEY` environment variable.
#[must_use]
pub struct TelnyxBuilder {
    alias: String,
    api_key: Option<String>,
    max_tokens: Option<u32>,
    timeout_secs: Option<u64>,
}

impl TelnyxBuilder {
    /// Set an explicit Telnyx API key. When unset, `build()` reads
    /// `TELNYX_API_KEY` from the environment via `resolve_telnyx_api_key`.
    pub fn api_key(mut self, api_key: Option<&str>) -> Self {
        self.api_key = api_key.map(str::to_string);
        self
    }

    /// Optional cap on generated tokens.
    pub fn max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens.filter(|&limit| limit > 0);
        self
    }

    /// Override the HTTP request timeout in seconds. Zero is ignored.
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        if secs > 0 {
            self.timeout_secs = Some(secs);
        }
        self
    }

    pub fn build(self) -> TelnyxModelProvider {
        TelnyxModelProvider {
            alias: self.alias,
            api_key: resolve_telnyx_api_key(self.api_key.as_deref()),
            max_tokens: self.max_tokens,
            timeout_secs: self.timeout_secs.unwrap_or(BASELINE_TIMEOUT_SECS),
            #[cfg(test)]
            test_base_url: TEST_BASE_URL.try_with(Clone::clone).ok(),
        }
    }
}

impl TelnyxModelProvider {
    /// Entry point. Only `alias` is required; every other field is set
    /// via a labelled chain method on the returned [`TelnyxBuilder`].
    pub fn builder(alias: &str) -> TelnyxBuilder {
        TelnyxBuilder {
            alias: alias.to_string(),
            api_key: None,
            max_tokens: None,
            timeout_secs: None,
        }
    }

    /// List available models from Telnyx AI.
    /// Returns a list of model IDs that can be used with the chat API.
    pub async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        let api_key = self.api_key.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "api_key"})),
                "telnyx: API key not configured"
            );
            anyhow::Error::msg("Telnyx API key not set. Set TELNYX_API_KEY environment variable.")
        })?;

        let response = self
            .http_client()
            .get(self.endpoint_url("models"))
            .header("Authorization", format!("Bearer {}", api_key))
            .send()
            .await?;

        if !response.status().is_success() {
            let error = response.text().await?;
            anyhow::bail!("Failed to list Telnyx models: {}", error);
        }

        let models_response: ModelsResponse = response.json().await?;
        Ok(models_response.data.into_iter().map(|m| m.id).collect())
    }

    fn http_client(&self) -> Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
            "model_provider.telnyx",
            self.timeout_secs,
            10,
        )
    }

    fn endpoint_url(&self, path: &str) -> String {
        #[cfg(test)]
        if let Some(base_url) = &self.test_base_url {
            return format!("{base_url}/{path}");
        }
        format!("{BASE_URL}/{path}")
    }
}

fn resolve_telnyx_api_key(api_key: Option<&str>) -> Option<String> {
    api_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(ToString::to_string)
}

/// Response from the /models endpoint
#[derive(Debug, Deserialize)]
struct ModelsResponse {
    data: Vec<ModelInfo>,
}

#[derive(Debug, Deserialize)]
struct ModelInfo {
    id: String,
}

/// Request body for chat completions
#[derive(Debug, serde::Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

#[derive(Debug, serde::Serialize)]
struct Message {
    role: String,
    content: String,
}

/// Response from chat completions API
#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    content: String,
}

impl TelnyxModelProvider {
    async fn history_inner(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<String> {
        if let Some(budget) = budget {
            budget.ensure_available()?;
        }
        let api_key = self.api_key.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "api_key"})),
                "telnyx: API key not configured"
            );
            anyhow::Error::msg(
                "Telnyx API key not set. Set TELNYX_API_KEY environment variable or run `zeroclaw quickstart --model-provider telnyx --api-key <key>`.",
            )
        })?;

        let api_messages: Vec<Message> = messages
            .iter()
            .map(|m| Message {
                role: m.role.clone(),
                content: m.content.clone(),
            })
            .collect();

        let request = ChatRequest {
            model: model.to_string(),
            messages: api_messages,
            temperature,
            max_tokens: self.max_tokens,
            thinking_level: None,
        };

        let client = match budget {
            Some(_) => crate::bounded::timeout_client("model_provider.telnyx", self.timeout_secs)?,
            None => self.http_client(),
        };
        let request = client
            .post(self.endpoint_url("chat/completions"))
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .json(&request);
        let response = crate::bounded::send(request, budget, None).await?;

        if !response.status().is_success() {
            let status = response.status();
            let error = response.text().await?;
            let sanitized = super::sanitize_api_error(&error);
            anyhow::bail!("Telnyx API error ({}): {}", status, sanitized);
        }

        let chat_response: ChatResponse = response.json().await?;

        chat_response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message.content)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "telnyx: empty choices in response"
                );
                anyhow::Error::msg("No response from Telnyx")
            })
    }
}

#[async_trait]
impl ModelProvider for TelnyxModelProvider {
    // ── ModelProvider-family defaults ──
    fn default_base_url(&self) -> Option<&str> {
        Some(BASE_URL)
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let api_key = self.api_key.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "api_key"})),
                "telnyx: API key not configured"
            );
            anyhow::Error::msg(
                "Telnyx API key not set. Set TELNYX_API_KEY environment variable or run `zeroclaw quickstart --model-provider telnyx --api-key <key>`.",
            )
        })?;

        let mut messages = Vec::new();

        if let Some(sys) = system_prompt {
            messages.push(Message {
                role: "system".to_string(),
                content: sys.to_string(),
            });
        }

        messages.push(Message {
            role: "user".to_string(),
            content: message.to_string(),
        });

        let request = ChatRequest {
            model: model.to_string(),
            messages,
            temperature,
            max_tokens: self.max_tokens,
            thinking_level: None,
        };

        let response = self
            .http_client()
            .post(self.endpoint_url("chat/completions"))
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let error = response.text().await?;
            let sanitized = super::sanitize_api_error(&error);
            anyhow::bail!("Telnyx API error ({}): {}", status, sanitized);
        }

        let chat_response: ChatResponse = response.json().await?;

        chat_response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message.content)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "telnyx: empty choices in response"
                );
                anyhow::Error::msg("No response from Telnyx")
            })
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        self.history_inner(messages, model, temperature, None).await
    }

    async fn chat_with_attempt_budget(
        &self,
        request: crate::traits::ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        _policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: &zeroclaw_api::model_provider::GenerationAttemptBudget,
    ) -> anyhow::Result<crate::traits::ChatResponse> {
        budget.ensure_available()?;
        let mut messages = request.messages.to_vec();
        if let Some(tools) = request.tools.filter(|tools| !tools.is_empty()) {
            let instructions = crate::traits::build_tool_instructions_text(tools);
            if let Some(system) = messages.iter_mut().find(|message| message.role == "system") {
                if !system.content.is_empty() {
                    system.content.push_str("\n\n");
                }
                system.content.push_str(&instructions);
            } else {
                messages.insert(0, ChatMessage::system(instructions));
            }
        }
        let text = self
            .history_inner(&messages, model, temperature, Some(budget))
            .await?;
        let response = crate::traits::ChatResponse {
            output_blocks: Vec::new(),
            text: Some(text),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        };
        if response.is_semantically_empty_terminal() {
            return Err(crate::traits::SemanticEmptyTerminalCompletion.into());
        }
        Ok(response)
    }

    async fn warmup(&self) -> anyhow::Result<()> {
        // Pre-warm the connection pool
        let _ = self
            .http_client()
            .get(self.endpoint_url("models"))
            .send()
            .await;
        Ok(())
    }
}

/// Popular Telnyx AI models for easy reference.
pub mod models {
    /// OpenAI GPT-4o (recommended for most tasks)
    pub const GPT_4O: &str = "openai/gpt-4o";
    /// OpenAI GPT-4o Mini (fast and cost-effective)
    pub const GPT_4O_MINI: &str = "openai/gpt-4o-mini";
    /// OpenAI GPT-4 Turbo
    pub const GPT_4_TURBO: &str = "openai/gpt-4-turbo";
    /// Anthropic Claude 3.5 Sonnet (via Telnyx proxy)
    pub const CLAUDE_3_5_SONNET: &str = "anthropic/claude-3.5-sonnet";
    /// Meta Llama 3.1 70B Instruct
    pub const LLAMA_3_1_70B: &str = "meta-llama/llama-3.1-70b-instruct";
    /// Meta Llama 3.1 8B Instruct (fast)
    pub const LLAMA_3_1_8B: &str = "meta-llama/llama-3.1-8b-instruct";
    /// Mistral Large
    pub const MISTRAL_LARGE: &str = "mistralai/mistral-large";
    /// Mistral Small (fast)
    pub const MISTRAL_SMALL: &str = "mistralai/mistral-small";
}

impl ::zeroclaw_api::attribution::Attributable for TelnyxModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Telnyx,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_provider_with_key() {
        let model_provider = TelnyxModelProvider::builder("test")
            .api_key(Some("test-key"))
            .build();
        assert!(model_provider.api_key.is_some());
    }

    #[test]
    fn creates_provider_without_key() {
        let _provider = TelnyxModelProvider::builder("test").api_key(None).build();
        // Will be None if env vars not set
    }

    #[test]
    fn builder_accepts_positive_timeouts_and_ignores_zero() {
        let builder = || TelnyxModelProvider::builder("test");
        assert_eq!(builder().build().timeout_secs, BASELINE_TIMEOUT_SECS);
        assert_eq!(
            builder().timeout_secs(0).build().timeout_secs,
            BASELINE_TIMEOUT_SECS
        );
        assert_eq!(builder().timeout_secs(45).build().timeout_secs, 45);
        assert_eq!(
            builder()
                .timeout_secs(45)
                .timeout_secs(0)
                .build()
                .timeout_secs,
            45
        );
    }

    #[test]
    fn model_constants_are_valid() {
        assert!(models::GPT_4O.starts_with("openai/"));
        assert!(models::CLAUDE_3_5_SONNET.starts_with("anthropic/"));
        assert!(models::LLAMA_3_1_70B.starts_with("meta-llama/"));
        assert!(models::MISTRAL_LARGE.starts_with("mistralai/"));
    }

    #[test]
    fn resolve_key_from_parameter() {
        let key = resolve_telnyx_api_key(Some("direct-key"));
        assert_eq!(key, Some("direct-key".to_string()));
    }

    #[test]
    fn resolve_key_trims_whitespace() {
        let key = resolve_telnyx_api_key(Some("  spaced-key  "));
        assert_eq!(key, Some("spaced-key".to_string()));
    }

    #[test]
    fn models_response_deserializes() {
        let json = r#"{
            "data": [
                {"id": "openai/gpt-4o"},
                {"id": "anthropic/claude-3.5-sonnet"}
            ]
        }"#;

        let response: ModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.data.len(), 2);
        assert_eq!(response.data[0].id, "openai/gpt-4o");
    }

    #[test]
    fn chat_request_serializes() {
        let req = ChatRequest {
            model: "openai/gpt-4o".to_string(),
            messages: vec![
                Message {
                    role: "system".to_string(),
                    content: "You are helpful.".to_string(),
                },
                Message {
                    role: "user".to_string(),
                    content: "Hello".to_string(),
                },
            ],
            temperature: Some(0.7),
            max_tokens: None,
            thinking_level: None,
        };

        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("openai/gpt-4o"));
        assert!(json.contains("system"));
        assert!(json.contains("user"));
    }

    #[test]
    fn chat_response_deserializes() {
        let json = r#"{"choices":[{"message":{"content":"Hello from Telnyx!"}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.choices[0].message.content, "Hello from Telnyx!");
    }

    #[tokio::test]
    async fn sends_configured_token_cap_on_both_chat_paths() -> anyhow::Result<()> {
        use axum::{Json, Router, routing::post};
        use serde_json::{Value, json};

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/chat/completions",
            post(|Json(body): Json<Value>| async move {
                Json(json!({"choices": [{"message": {"content": body.to_string()}}]}))
            }),
        );
        let server = zeroclaw_spawn::spawn!(async move { axum::serve(listener, app).await });
        let _server_guard = scopeguard::guard(server, |server| server.abort());

        for (cap, expected) in [(Some(256), Some(256)), (None, None), (Some(0), None)] {
            let provider = TEST_BASE_URL.sync_scope(base_url.clone(), || {
                TelnyxModelProvider::builder("test")
                    .api_key(Some("test-key"))
                    .max_tokens(cap)
                    .build()
            });

            let model = "test-model";
            let direct = provider
                .chat_with_system(None, "hello", model, None)
                .await?;
            let history = provider
                .chat_with_history(&[ChatMessage::user("hello")], model, None)
                .await?;
            for echo in [direct, history] {
                let body: Value = serde_json::from_str(&echo)?;
                assert_eq!(body.get("max_tokens"), expected.map(Value::from).as_ref());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn chat_obeys_configured_timeout() {
        use serde_json::json;
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"choices": [{"message": {"content": "ok"}}]}))
                    .set_delay(Duration::from_secs(3)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = TEST_BASE_URL.sync_scope(server.uri(), || {
            TelnyxModelProvider::builder("test")
                .api_key(Some("test-key"))
                .timeout_secs(1)
                .build()
        });
        let error = provider
            .simple_chat("hello", "test-model", None)
            .await
            .expect_err("one-second timeout should fire before the mock response");
        assert!(
            error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout),
            "expected request timeout, got {error:#}"
        );
    }

    #[tokio::test]
    async fn existing_provider_uses_reloaded_proxy_for_chat_and_list_models() -> anyhow::Result<()>
    {
        use crate::traits::ChatRequest as ProviderChatRequest;
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_config::schema::{ProxyConfig, ProxyScope, set_runtime_proxy_config};

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let origin = MockServer::start().await;
        let proxy = MockServer::start().await;
        for (server, value) in [(&origin, "direct"), (&proxy, "proxied")] {
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{"message": {"content": value}}]
                })))
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .and(path("/models"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": [{"id": value}]
                })))
                .mount(server)
                .await;
        }
        let provider = TEST_BASE_URL.sync_scope(origin.uri(), || {
            TelnyxModelProvider::builder("test")
                .api_key(Some("test-key"))
                .build()
        });
        let model = "test-model";
        assert_eq!(provider.simple_chat("hello", model, None).await?, "direct");

        let mut proxy_config = ProxyConfig {
            enabled: true,
            http_proxy: Some(proxy.uri()),
            scope: ProxyScope::Services,
            services: vec!["model_provider.*".into()],
            ..Default::default()
        };
        // Check the config-file selector without applying it to other providers' tests.
        proxy_config.validate()?;
        assert!(proxy_config.should_apply_to_service("model_provider.telnyx"));
        proxy_config.services = vec!["model_provider.telnyx".into()];
        set_runtime_proxy_config(proxy_config);

        assert_eq!(provider.simple_chat("hello", model, None).await?, "proxied");
        let chat = provider
            .chat(
                ProviderChatRequest {
                    messages: &[ChatMessage::user("hello")],
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                model,
                None,
            )
            .await?;
        assert_eq!(chat.text.as_deref(), Some("proxied"));
        assert_eq!(provider.list_models().await?, ["proxied"]);
        Ok(())
    }
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;
    use crate::bounded::tests as fixture;

    #[tokio::test]
    async fn telnyx_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::CHAT_OK),
            fixture::Reply::json(200, fixture::CHAT_OK),
        ])
        .await;
        let provider = TelnyxModelProvider::builder("fixture")
            .api_key(Some("fixture-key"))
            .build();
        fixture::assert_two_requests(&provider, &server).await;
    }
}

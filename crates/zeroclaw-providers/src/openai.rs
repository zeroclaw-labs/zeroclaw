use crate::compatible::{MAX_MODELS_RESPONSE_BYTES, read_body_capped};
use crate::openai_codex::{
    ResponsesSseFrames, ResponsesStreamApiError, ResponsesStreamState, ResponsesToolSpec,
    append_utf8_stream_chunk, build_responses_input, convert_tools,
    deserialize_present_responses_status, first_nonempty, observe_rejected_responses_json,
    parse_responses_usage, process_sse_chunk, responses_api_error, responses_status_error,
};
use crate::openai_reasoning::{
    NativeEffort, ReasoningApi, ReasoningCall, ReasoningContext, profile_temperature,
};
use crate::opencode_session::OPENCODE_SESSION_HEADER;
use crate::stream_guard::AbortOnDrop;
use crate::traits::{
    ChatMessage, ChatRequest as ProviderChatRequest, ChatResponse as ProviderChatResponse,
    ModelProvider, ProviderCapabilities, StreamChunk, StreamError, StreamEvent, StreamOptions,
    StreamResult, TokenUsage, ToolCall as ProviderToolCall,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream;
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use zeroclaw_api::tool::ToolSpec;

/// OpenAI's public API endpoint.
pub(crate) const BASE_URL: &str = "https://api.openai.com/v1";

/// Default endpoint for the OpenAI Responses API.
pub(crate) const RESPONSES_URL: &str = "https://api.openai.com/v1/responses";

pub struct OpenAiModelProvider {
    /// `[providers.models.openai.<alias>]` config-key alias.
    alias: String,
    base_url: String,
    canonical_base_url: &'static str,
    single_tool_rounds_supported: bool,
    credential: Option<String>,
    max_tokens: Option<u32>,
    top_p: Option<f64>,
    top_k: Option<u32>,
    min_p: Option<f64>,
    timeout_secs: u64,
    reasoning_surface: Option<super::openai_reasoning::ReasoningSurface>,
}

#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

#[derive(Debug, Serialize)]
struct Message {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

impl crate::dispatch::accounting::ObserveRejectedStringWire for ChatResponse {
    fn observe_rejected_usage(wire: &serde_json::Value) {
        crate::dispatch::accounting::observe_raw_string_usage(wire.get("usage"), true);
    }
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Option<String>,
}

impl ResponseMessage {
    fn effective_content(&self) -> String {
        self.content.clone().unwrap_or_default()
    }
}

/// String-only completions have no native tool-call escape hatch. An empty or
/// reasoning-only result is therefore a typed terminal failure, not a valid
/// string result for direct callers that do not use the structured chat API.
fn require_terminal_text(content: String) -> anyhow::Result<String> {
    if zeroclaw_api::model_provider::strip_think_tags(&content).is_empty() {
        return Err(anyhow::Error::new(
            zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion,
        ));
    }
    Ok(content)
}

#[derive(Debug, Serialize)]
struct NativeChatRequest {
    model: String,
    messages: Vec<NativeMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<NativeToolSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

#[derive(Debug, Serialize)]
struct NativeMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<NativeToolCall>>,
    /// Raw reasoning content from thinking models; pass-through for model_providers
    /// that require it in assistant tool-call history messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
}

/// OpenAI chat-completions native tool entry. Shared with the
/// OpenAI-compatible provider (`compatible.rs`), which emits the same wire
/// shape.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct NativeToolSpec {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) function: NativeToolFunctionSpec,
    /// Unknown sibling fields from parsed caller-supplied specs, preserved
    /// verbatim so the `chat_with_tools` round-trip validates without
    /// silently altering the payload. Empty (serializes nothing) for
    /// internally built specs.
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct NativeToolFunctionSpec {
    pub(crate) name: String,
    pub(crate) description: String,
    /// `Arc`-shared with the tool registry's stored schema — serialized
    /// transparently, never deep-cloned per request
    pub(crate) parameters: std::sync::Arc<serde_json::Value>,
    /// Unknown sibling fields (e.g. OpenAI `strict`) from parsed
    /// caller-supplied specs, preserved verbatim. Empty for internally
    /// built specs.
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}

pub(crate) fn parse_native_tool_spec(value: serde_json::Value) -> anyhow::Result<NativeToolSpec> {
    let spec: NativeToolSpec = serde_json::from_value(value).map_err(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "openai: invalid tool spec"
        );
        anyhow::Error::msg(format!("Invalid OpenAI tool specification: {e}"))
    })?;

    if spec.kind != "function" {
        anyhow::bail!(
            "Invalid OpenAI tool specification: unsupported tool type '{}', expected 'function'",
            spec.kind
        );
    }

    Ok(spec)
}

#[derive(Debug, Serialize, Deserialize)]
struct NativeToolCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    function: NativeFunctionCall,
}

#[derive(Debug, Serialize, Deserialize)]
struct NativeFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct NativeChatResponse {
    choices: Vec<NativeChoice>,
    #[serde(default)]
    usage: Option<UsageInfo>,
}

#[derive(Debug, Deserialize)]
struct UsageInfo {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    /// A wrong-shaped value degrades to `None` instead of failing the whole
    /// response, since this field used to be ignored.
    #[serde(default, deserialize_with = "deserialize_completion_tokens_details")]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

fn deserialize_completion_tokens_details<'de, D>(
    deserializer: D,
) -> Result<Option<CompletionTokensDetails>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

impl UsageInfo {
    fn into_token_usage(self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            cached_input_tokens: self.prompt_tokens_details.and_then(|d| d.cached_tokens),
            cache_creation_input_tokens: None,
            reasoning_tokens: self
                .completion_tokens_details
                .and_then(|d| d.reasoning_tokens),
            ..Default::default()
        }
    }
}

#[derive(Debug, Deserialize)]
struct NativeChoice {
    message: NativeResponseMessage,
}

#[derive(Debug, Deserialize)]
struct NativeResponseMessage {
    #[serde(default)]
    content: Option<String>,
    /// Reasoning/thinking models may return output in `reasoning_content`.
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<NativeToolCall>>,
}

impl NativeResponseMessage {
    fn effective_content(&self) -> Option<String> {
        self.content
            .as_ref()
            .filter(|content| !content.is_empty())
            .cloned()
    }
}

/// Typed builder for [`OpenAiModelProvider`].
///
/// Only `alias` is required. `base_url` defaults to the module-level
/// `BASE_URL` constant, `credential` treats whitespace-only inputs as
/// missing, and `timeout_secs` uses the 120 s workspace default.
#[must_use]
pub struct OpenAiBuilder {
    alias: String,
    credential: Option<String>,
    base_url: Option<String>,
    canonical_base_url: Option<&'static str>,
    single_tool_rounds_supported: bool,
    max_tokens: Option<u32>,
    top_p: Option<f64>,
    top_k: Option<u32>,
    min_p: Option<f64>,
    timeout_secs: Option<u64>,
    reasoning_surface: Option<super::openai_reasoning::ReasoningSurface>,
}

impl OpenAiBuilder {
    pub(crate) fn reasoning_surface(
        mut self,
        surface: super::openai_reasoning::ReasoningSurface,
    ) -> Self {
        self.reasoning_surface = Some(surface);
        self
    }

    pub(crate) fn single_tool_rounds_supported(mut self, supported: bool) -> Self {
        self.single_tool_rounds_supported = supported;
        self
    }

    /// Explicit API credential. Whitespace-only inputs collapse to
    /// `None`.
    pub fn credential(mut self, credential: Option<&str>) -> Self {
        self.credential = credential
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToString::to_string);
        self
    }

    /// Override the API endpoint. Trailing slashes are stripped.
    pub fn base_url(mut self, base_url: &str) -> Self {
        self.base_url = Some(base_url.trim_end_matches('/').to_string());
        self
    }

    pub(crate) fn canonical_base_url(mut self, base_url: &'static str) -> Self {
        self.canonical_base_url = Some(base_url);
        self
    }

    /// Set the maximum output tokens for API requests.
    pub fn max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Set the nucleus sampling `top_p` threshold for API requests.
    pub fn top_p(mut self, top_p: Option<f64>) -> Self {
        self.top_p = top_p;
        self
    }

    /// Set the top-K sampling `top_k` token limit for API requests.
    pub fn top_k(mut self, top_k: Option<u32>) -> Self {
        self.top_k = top_k;
        self
    }

    /// Set the minimum probability `min_p` threshold for API requests.
    pub fn min_p(mut self, min_p: Option<f64>) -> Self {
        self.min_p = min_p;
        self
    }

    /// Override the HTTP request timeout for LLM API calls. Values of 0
    /// are ignored (the default 120 s is kept) so a stray `Some(0)` from
    /// config cannot silently disable the safety timeout.
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        if secs > 0 {
            self.timeout_secs = Some(secs);
        }
        self
    }

    pub fn build(self) -> OpenAiModelProvider {
        OpenAiModelProvider {
            alias: self.alias,
            base_url: self.base_url.unwrap_or_else(|| BASE_URL.to_string()),
            canonical_base_url: self.canonical_base_url.unwrap_or(BASE_URL),
            single_tool_rounds_supported: self.single_tool_rounds_supported,
            reasoning_surface: self.reasoning_surface,
            credential: self.credential,
            max_tokens: self.max_tokens,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            timeout_secs: self.timeout_secs.unwrap_or(120),
        }
    }
}

impl OpenAiModelProvider {
    fn profile_effort(
        &self,
        model: &str,
        level: Option<zeroclaw_api::model_provider::ThinkingLevel>,
        has_tools: bool,
        call: ReasoningCall,
    ) -> Option<NativeEffort> {
        ReasoningContext {
            surface: self.reasoning_surface,
            api: ReasoningApi::ChatCompletions,
            alias: &self.alias,
            model,
            has_tools,
            custom_endpoint: self.base_url != BASE_URL,
            call,
        }
        .resolve_level(level, None, None)
    }

    /// Entry point. Only `alias` is required; every other field is set
    /// via a labelled chain method on the returned [`OpenAiBuilder`].
    pub fn builder(alias: &str) -> OpenAiBuilder {
        OpenAiBuilder {
            alias: alias.to_string(),
            credential: None,
            base_url: None,
            canonical_base_url: None,
            single_tool_rounds_supported: false,
            reasoning_surface: None,
            max_tokens: None,
            top_p: None,
            top_k: None,
            min_p: None,
            timeout_secs: None,
        }
    }

    /// Adjust temperature for models that have specific requirements.
    /// Some OpenAI models (like gpt-5-mini, o1, o3, etc) only accept temperature=1.0.
    fn adjust_temperature_for_model(model: &str, requested_temperature: f64) -> f64 {
        // Models that require temperature=1.0
        let requires_1_0 = matches!(
            model,
            "gpt-5"
                | "gpt-5-2025-08-07"
                | "gpt-5-mini"
                | "gpt-5-mini-2025-08-07"
                | "gpt-5-nano"
                | "gpt-5-nano-2025-08-07"
                | "gpt-5.1-chat-latest"
                | "gpt-5.2-chat-latest"
                | "gpt-5.3-chat-latest"
                | "o1"
                | "o1-2024-12-17"
                | "o1-mini"
                | "o1-mini-2024-09-12"
                | "o3"
                | "o3-2025-04-16"
                | "o3-mini"
                | "o3-mini-2025-01-31"
                | "o4-mini"
                | "o4-mini-2025-04-16"
        );

        if requires_1_0 {
            1.0
        } else {
            requested_temperature
        }
    }

    fn convert_tools(tools: Option<&[ToolSpec]>) -> Option<Vec<NativeToolSpec>> {
        tools.map(|items| {
            items
                .iter()
                .map(|tool| NativeToolSpec {
                    kind: "function".to_string(),
                    extra: serde_json::Map::new(),
                    function: NativeToolFunctionSpec {
                        extra: serde_json::Map::new(),
                        name: tool.name.clone(),
                        description: tool.description.clone(),
                        parameters: std::sync::Arc::clone(&tool.parameters),
                    },
                })
                .collect()
        })
    }

    fn convert_messages(messages: &[ChatMessage]) -> Vec<NativeMessage> {
        messages
            .iter()
            .map(|m| {
                if m.role == "assistant"
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(&m.content)
                    && let Some(tool_calls_value) = value.get("tool_calls")
                    && let Ok(parsed_calls) =
                        serde_json::from_value::<Vec<ProviderToolCall>>(tool_calls_value.clone())
                {
                    let tool_calls = parsed_calls
                        .into_iter()
                        .map(|tc| {
                            let name = tc.name;
                            NativeToolCall {
                                id: Some(tc.id),
                                kind: Some("function".to_string()),
                                function: NativeFunctionCall {
                                    arguments: crate::compatible::sanitize_tool_arguments(
                                        &name,
                                        &tc.arguments,
                                    ),
                                    name,
                                },
                            }
                        })
                        .collect::<Vec<_>>();
                    let content = crate::request_payload::non_empty_string_field(&value, "content");
                    let reasoning_content = value
                        .get("reasoning_content")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string);
                    return NativeMessage {
                        role: "assistant".to_string(),
                        content,
                        tool_call_id: None,
                        tool_calls: Some(tool_calls),
                        reasoning_content,
                    };
                }

                if m.role == "tool"
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(&m.content)
                {
                    let tool_call_id = value
                        .get("tool_call_id")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string);
                    let content = value
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string);
                    return NativeMessage {
                        role: "tool".to_string(),
                        content,
                        tool_call_id,
                        tool_calls: None,
                        reasoning_content: None,
                    };
                }

                NativeMessage {
                    role: m.role.clone(),
                    content: Some(m.content.clone()),
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                }
            })
            .collect()
    }

    fn parse_native_response(message: NativeResponseMessage) -> ProviderChatResponse {
        let text = message.effective_content();
        let reasoning_content = message.reasoning_content.clone();
        let tool_calls = message
            .tool_calls
            .unwrap_or_default()
            .into_iter()
            .map(|tc| ProviderToolCall {
                id: tc.id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                name: tc.function.name,
                arguments: tc.function.arguments,
                extra_content: None,
            })
            .collect::<Vec<_>>();

        ProviderChatResponse {
            text,
            tool_calls,
            usage: None,
            reasoning_content,
        }
    }

    fn http_client(&self) -> Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
            "model_provider.openai",
            self.timeout_secs,
            10,
        )
    }
}

impl OpenAiModelProvider {
    async fn chat_inner(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ProviderChatResponse> {
        if let Some(budget) = budget {
            budget.ensure_available()?;
        }
        let credential = self.credential.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "credentials"})),
                "openai: API key not configured"
            );
            anyhow::Error::msg("OpenAI API key not set. Set OPENAI_API_KEY or edit config.toml.")
        })?;

        let tools = Self::convert_tools(request.tools);
        let tools_count = tools.as_ref().map_or(0, Vec::len);
        let effort = self.profile_effort(
            model,
            request.thinking_level,
            tools_count > 0,
            ReasoningCall::Turn,
        );
        let adjusted_temperature = profile_temperature(
            temperature.map(|t| Self::adjust_temperature_for_model(model, t)),
            effort,
        );
        let native_request = NativeChatRequest {
            model: model.to_string(),
            messages: Self::convert_messages(request.messages),
            temperature: adjusted_temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            tool_choice: tools
                .as_ref()
                .and_then(|t| (!t.is_empty()).then(|| "auto".to_string())),
            parallel_tool_calls: (tools_count > 0
                && policy == zeroclaw_api::model_provider::ToolRoundPolicy::Single
                && self.supports_single_tool_rounds(model))
            .then_some(false),
            tools,
            max_tokens: self.max_tokens,
            reasoning_effort: effort.map(|effort| effort.as_str().to_owned()),
        };
        if ::zeroclaw_log::debug_enabled() {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                    .with_attrs(::serde_json::json!({
                        "provider": "openai",
                        "alias": &self.alias,
                        "request_api": "chat_completions",
                        "model": model,
                        "stream": false,
                        "tools_count": tools_count,
                        "tool_choice": native_request.tool_choice.as_deref(),
                    })),
                "openai provider request prepared"
            );
        }

        let client = match budget {
            Some(_) => crate::bounded::timeout_client("model_provider.openai", self.timeout_secs)?,
            None => self.http_client(),
        };
        let request = client
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {credential}"))
            .json(&native_request);
        let response = crate::bounded::send(request, budget, None).await?;

        if !response.status().is_success() {
            return Err(super::api_error("OpenAI", response).await);
        }

        let native_response: NativeChatResponse = response.json().await?;
        let usage = native_response.usage.map(UsageInfo::into_token_usage);
        let message = native_response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "openai: empty choices in response"
                );
                anyhow::Error::msg("No response from OpenAI")
            })?;
        let mut result = Self::parse_native_response(message);
        result.usage = usage;
        Ok(result)
    }
}

#[async_trait]
impl ModelProvider for OpenAiModelProvider {
    fn supports_single_tool_rounds(&self, _model: &str) -> bool {
        self.single_tool_rounds_supported
    }

    // ── ModelProvider-family defaults ──
    fn default_base_url(&self) -> Option<&str> {
        Some(self.canonical_base_url)
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "credentials"})),
                "openai: API key not configured"
            );
            anyhow::Error::msg("OpenAI API key not set. Set OPENAI_API_KEY or edit config.toml.")
        })?;

        let effort = self.profile_effort(
            model,
            zeroclaw_api::current_one_shot_native_thinking_level(),
            false,
            ReasoningCall::OneShot,
        );
        let adjusted_temperature = profile_temperature(
            temperature.map(|t| Self::adjust_temperature_for_model(model, t)),
            effort,
        );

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
            temperature: adjusted_temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            max_tokens: self.max_tokens,
            reasoning_effort: effort.map(|effort| effort.as_str().to_owned()),
        };

        let response = self
            .http_client()
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {credential}"))
            .json(&request)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(super::string_wire_api_error::<ChatResponse>("OpenAI", response).await);
        }

        let crate::dispatch::accounting::StringWireResponse(chat_response) = response
            .json::<crate::dispatch::accounting::StringWireResponse<ChatResponse>>()
            .await?;
        crate::dispatch::accounting::observe_raw_string_usage(chat_response.usage.as_ref(), true);

        chat_response
            .choices
            .into_iter()
            .next()
            .map(|c| require_terminal_text(c.message.effective_content()))
            .transpose()?
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "openai: empty choices in response"
                );
                anyhow::Error::msg("No response from OpenAI")
            })
    }

    async fn chat(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ProviderChatResponse> {
        self.chat_with_tool_round_policy(
            request,
            model,
            temperature,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
        )
        .await
    }

    async fn chat_with_tool_round_policy(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> anyhow::Result<ProviderChatResponse> {
        self.chat_inner(request, model, temperature, policy, None)
            .await
    }

    async fn chat_with_attempt_budget(
        &self,
        request: crate::traits::ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: &zeroclaw_api::model_provider::GenerationAttemptBudget,
    ) -> anyhow::Result<crate::traits::ChatResponse> {
        self.chat_inner(request, model, temperature, policy, Some(budget))
            .await
    }

    fn supports_native_tools(&self) -> bool {
        true
    }

    async fn chat_with_tools(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ProviderChatResponse> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "credentials"})),
                "openai: API key not configured"
            );
            anyhow::Error::msg("OpenAI API key not set. Set OPENAI_API_KEY or edit config.toml.")
        })?;

        let adjusted_temperature =
            temperature.map(|t| Self::adjust_temperature_for_model(model, t));

        let native_tools: Option<Vec<NativeToolSpec>> = if tools.is_empty() {
            None
        } else {
            Some(
                tools
                    .iter()
                    .cloned()
                    .map(parse_native_tool_spec)
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };

        let native_request = NativeChatRequest {
            model: model.to_string(),
            messages: Self::convert_messages(messages),
            temperature: adjusted_temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            // See above: omit tool_choice when the tool list is empty.
            tool_choice: native_tools
                .as_ref()
                .and_then(|t| (!t.is_empty()).then(|| "auto".to_string())),
            tools: native_tools,
            parallel_tool_calls: None,
            max_tokens: self.max_tokens,
            reasoning_effort: None,
        };

        let response = self
            .http_client()
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {credential}"))
            .json(&native_request)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(super::api_error("OpenAI", response).await);
        }

        let native_response: NativeChatResponse = response.json().await?;
        let usage = native_response.usage.map(UsageInfo::into_token_usage);
        let message = native_response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "openai: empty choices in response"
                );
                anyhow::Error::msg("No response from OpenAI")
            })?;
        let mut result = Self::parse_native_response(message);
        result.usage = usage;
        Ok(result)
    }

    async fn warmup(&self) -> anyhow::Result<()> {
        if let Some(credential) = self.credential.as_ref() {
            self.http_client()
                .get(format!("{}/models", self.base_url))
                .header("Authorization", format!("Bearer {credential}"))
                .send()
                .await?
                .error_for_status()?;
        }
        Ok(())
    }

    async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        // OpenAI's /v1/models requires a credential. models.dev is the no-auth
        // path onboard uses before the user has entered a key.
        crate::models_dev::list_models_for("openai").await
    }
}

impl ::zeroclaw_api::attribution::Attributable for OpenAiModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::OpenAi,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

/// Request body for the standard OpenAI Responses API.
#[derive(Debug, Serialize)]
struct ResponsesApiRequest {
    model: String,
    input: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ResponsesToolSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponsesApiReasoning>,
}

#[derive(Debug, Serialize)]
struct ResponsesApiReasoning {
    effort: String,
}

fn has_responses_tools(tools: Option<&[ResponsesToolSpec]>) -> bool {
    tools.is_some_and(|tools| !tools.is_empty())
}

/// Non-streaming response body from `/v1/responses`.
#[derive(Debug, Deserialize)]
struct ResponsesApiBody {
    #[serde(default)]
    output: Vec<serde_json::Value>,
    #[serde(default)]
    output_text: Option<String>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "deserialize_present_responses_status")]
    status: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    incomplete_details: Option<serde_json::Value>,
}

/// A valid terminal failure is a response outcome, not a JSON decode error.
struct StringResponsesApiBody(Result<ResponsesApiBody, ResponsesStreamApiError>);

impl<'de> Deserialize<'de> for StringResponsesApiBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::dispatch::accounting::string_usage_observation_enabled() {
            return ResponsesApiBody::deserialize(deserializer).map(|body| Self(Ok(body)));
        }
        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        match serde_json::from_str::<ResponsesApiBody>(raw.get()) {
            Ok(body) => {
                crate::dispatch::accounting::observe_responses_string_usage(body.usage.as_ref());
                if let Some(error) = responses_status_error(
                    body.status.as_ref(),
                    body.error.as_ref(),
                    body.incomplete_details.as_ref(),
                ) {
                    Ok(Self(Err(error)))
                } else {
                    Ok(Self(Ok(body)))
                }
            }
            Err(decode_error) => match observe_rejected_responses_json(raw.get()) {
                Some(terminal) => Ok(Self(Err(terminal))),
                None => Err(serde::de::Error::custom(decode_error)),
            },
        }
    }
}

fn extract_responses_api_text(body: &ResponsesApiBody) -> Option<String> {
    if let Some(text) = first_nonempty(body.output_text.as_deref()) {
        return Some(text);
    }
    for item in &body.output {
        if item.get("type").and_then(serde_json::Value::as_str) != Some("message") {
            continue;
        }
        if let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) {
            for part in parts {
                if part.get("type").and_then(serde_json::Value::as_str) == Some("output_text")
                    && let Some(text) =
                        first_nonempty(part.get("text").and_then(serde_json::Value::as_str))
                {
                    return Some(text);
                }
            }
        }
    }
    None
}

fn extract_responses_api_tool_calls(body: &ResponsesApiBody) -> Vec<ProviderToolCall> {
    body.output
        .iter()
        .filter(|item| {
            item.get("type").and_then(serde_json::Value::as_str) == Some("function_call")
        })
        .filter_map(|item| {
            let name = item
                .get("name")
                .and_then(serde_json::Value::as_str)?
                .to_string();
            let arguments = item
                .get("arguments")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("{}")
                .to_string();
            let id = item
                .get("call_id")
                .and_then(serde_json::Value::as_str)
                .or_else(|| item.get("id").and_then(serde_json::Value::as_str))
                .map(ToString::to_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            Some(ProviderToolCall {
                id,
                name,
                arguments,
                extra_content: None,
            })
        })
        .collect()
}

#[derive(Default)]
struct ResponsesRequestIds {
    client: Option<uuid::Uuid>,
    provider: Option<String>,
}

impl ResponsesRequestIds {
    fn attach_client_id(&mut self, request: &mut reqwest::Request) {
        let url = request.url();
        if url.scheme() == "https"
            && url.port_or_known_default() == Some(443)
            && matches!(
                (url.host_str(), url.path()),
                (Some("api.openai.com"), "/v1/responses")
                    | (Some("chatgpt.com"), "/backend-api/codex/responses")
            )
            && !request.headers().contains_key("x-client-request-id")
        {
            let id = uuid::Uuid::new_v4();
            if let Ok(value) = HeaderValue::from_str(&id.to_string()) {
                request.headers_mut().insert("x-client-request-id", value);
                self.client = Some(id);
            }
        }
    }

    fn observe_response(&mut self, headers: &HeaderMap) {
        self.provider = ["x-request-id", "x-oai-request-id"]
            .into_iter()
            .filter_map(|name| headers.get(name)?.to_str().ok())
            .find(|id| {
                id.len() <= 128
                    && (uuid::Uuid::parse_str(id).is_ok()
                        || id.strip_prefix("req_").is_some_and(|suffix| {
                            !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
                        }))
            })
            .map(str::to_owned);
    }

    fn log_failure(&self, phase: &'static str, status: Option<u16>) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_category(::zeroclaw_log::EventCategory::Provider)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "phase": phase,
                    "http_status": status,
                    "client_request_id": self.client.map(|id| id.to_string()),
                    "provider_request_id": self.provider,
                })),
            "OpenAI Responses stream failed"
        );
    }
}

/// Publish failure evidence before sending the error. Only the consumer
/// polls the corresponding dispatch leaf; the HTTP task has no such scope.
#[derive(Clone, Default)]
pub(crate) struct ResponsesRequestDelivery(
    std::sync::Arc<std::sync::OnceLock<crate::dispatch::AttemptUsageOutcome>>,
);

impl ResponsesRequestDelivery {
    pub(crate) fn mark_not_sent(&self) {
        let _ = self
            .0
            .set(crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration);
    }

    pub(crate) fn settle(&self, event: &StreamResult<StreamEvent>) {
        if event.is_err()
            && let Some(outcome) = self.0.get()
        {
            crate::dispatch::accounting::finish_current_attempt_with_outcome(outcome.clone());
        }
    }
}

/// Drive a Responses API SSE connection to completion, emitting events on `tx`.
/// `request_builder` must already have URL, auth headers, `Accept: text/event-stream`,
/// and the JSON body attached. `idle_timeout` is the streaming client's
/// read-idle bound; it names the bound that fired in timeout errors, including
/// whether `timeout_secs` can raise it. Sends `StreamEvent::Final` on clean
/// stream end.
pub(crate) async fn run_responses_sse(
    request_builder: reqwest::RequestBuilder,
    tx: &tokio::sync::mpsc::Sender<StreamResult<StreamEvent>>,
    delivery: &ResponsesRequestDelivery,
    count_tokens: bool,
    idle_timeout: super::StreamIdleBound,
) {
    let mut ids = ResponsesRequestIds::default();
    let (client, request) = request_builder.build_split();
    let result = match request {
        Ok(mut request) => {
            ids.attach_client_id(&mut request);
            client.execute(request).await
        }
        Err(error) => {
            delivery.mark_not_sent();
            Err(error)
        }
    };
    let http_response = match result {
        Ok(r) => r,
        Err(err) => {
            ids.log_failure("send", None);
            let _ = tx
                .send(Err(if err.is_connect() {
                    StreamError::ConnectFailed(super::stream_idle_error_message(&err, idle_timeout))
                } else {
                    StreamError::ModelProvider(super::stream_idle_error_message(&err, idle_timeout))
                }))
                .await;
            return;
        }
    };

    ids.observe_response(http_response.headers());
    if !http_response.status().is_success() {
        let status = http_response.status();
        ids.log_failure("status", Some(status.as_u16()));
        let body = http_response.text().await.unwrap_or_default();
        let sanitized = super::sanitize_api_error(&body);
        let _ = tx
            .send(Err(StreamError::ModelProvider(format!(
                "OpenAI API error ({status}): {sanitized}"
            ))))
            .await;
        return;
    }

    let mut state = ResponsesStreamState::with_failure_capture();
    let mut frames = ResponsesSseFrames::default();
    let mut at_start = true;
    let mut byte_stream = http_response.bytes_stream();
    let mut pending_utf8: Vec<u8> = Vec::new();
    let mut chunk_buf = String::new();

    'stream: loop {
        let decoded = match byte_stream.next().await {
            Some(Ok(bytes)) => append_utf8_stream_chunk(&mut chunk_buf, &mut pending_utf8, &bytes),
            Some(Err(err)) => {
                ids.log_failure("read", None);
                let _ = tx
                    .send(Err(StreamError::ModelProvider(
                        super::stream_idle_error_message(&err, idle_timeout),
                    )))
                    .await;
                return;
            }
            None => break,
        };

        // Cursor-based SSE framing: scan all complete records in `chunk_buf`
        // without shifting on each event, then compact once per read.
        if at_start && !chunk_buf.is_empty() {
            at_start = false;
            if chunk_buf.starts_with('\u{feff}') {
                chunk_buf.drain(..'\u{feff}'.len_utf8());
            }
        }
        let mut stop_stream = false;
        loop {
            let chunk_str = match frames.next(&chunk_buf) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    ids.log_failure("stream_error", None);
                    let _ = tx
                        .send(Err(StreamError::ModelProvider(error.to_string())))
                        .await;
                    return;
                }
            };
            match process_sse_chunk(chunk_str, &mut state) {
                Ok(events) => {
                    for event in events {
                        if let StreamEvent::TextDelta(ref chunk) = event {
                            let event = if count_tokens {
                                StreamEvent::TextDelta(
                                    StreamChunk::delta(chunk.delta.clone()).with_token_estimate(),
                                )
                            } else {
                                event
                            };
                            if tx.send(Ok(event)).await.is_err() {
                                return;
                            }
                        } else if tx.send(Ok(event)).await.is_err() {
                            return;
                        }
                    }
                    if state.saw_completion {
                        stop_stream = true;
                        break;
                    }
                }
                Err(err) => {
                    if err.downcast_ref::<ResponsesStreamApiError>().is_some() {
                        ids.log_failure("stream_error", None);
                        if let Ok(remaining) = frames.remaining(&chunk_buf)
                            && let Some(outcome) = state
                                .failure_outcome(remaining, &pending_utf8, &mut byte_stream)
                                .await
                        {
                            let _ = delivery.0.set(outcome);
                        }
                        let _ = tx
                            .send(Err(StreamError::ModelProvider(err.to_string())))
                            .await;
                        return;
                    }
                }
            }
        }
        frames.compact(&mut chunk_buf);
        if stop_stream {
            break 'stream;
        }
        if let Err(err) = decoded {
            ids.log_failure("decode", None);
            let _ = tx
                .send(Err(StreamError::ModelProvider(err.to_string())))
                .await;
            return;
        }
    }

    if !state.saw_completion
        && !chunk_buf.trim().is_empty()
        && let Ok(events) = process_sse_chunk(&chunk_buf, &mut state)
    {
        for event in events {
            let _ = tx.send(Ok(event)).await;
        }
    }

    if !state.saw_text_delta
        && let Some(text) = state.fallback_text.filter(|t| !t.is_empty())
    {
        let chunk = if count_tokens {
            StreamChunk::delta(text).with_token_estimate()
        } else {
            StreamChunk::delta(text)
        };
        let _ = tx.send(Ok(StreamEvent::TextDelta(chunk))).await;
    }

    if !state.saw_completion {
        ids.log_failure("incomplete", None);
    }
    crate::stream_guard::finish_sse_stream(
        tx,
        state.saw_completion,
        "response.completed or [DONE]",
    )
    .await;
}

pub struct OpenAiResponsesModelProvider {
    alias: String,
    responses_url: String,
    single_tool_rounds_supported: bool,
    credential: Option<String>,
    max_tokens: Option<u32>,
    top_p: Option<f64>,
    top_k: Option<u32>,
    min_p: Option<f64>,
    reasoning_effort: Option<String>,
    reasoning_surface: Option<super::openai_reasoning::ReasoningSurface>,
    /// HTTP request timeout in seconds for non-streaming LLM API calls.
    /// Streaming SSE calls use `streaming_client`, which sets no overall
    /// timeout (long-running responses aren't killed mid-stream) and derives
    /// its read-idle bound as `max(300 s, timeout_secs)` via
    /// `stream_idle_timeout`: the 300 s floor applies when this field is
    /// unset or lower, and a higher value raises the idle bound to match.
    /// Default: 120 (matches `OpenAiCompatibleModelProvider`).
    timeout_secs: u64,
    extra_headers: std::collections::HashMap<String, String>,
}

/// Typed builder for [`OpenAiResponsesModelProvider`].
///
/// Only `alias` is required. `api_url` defaults to the OpenAI Responses
/// endpoint; if a custom URL is supplied, `/responses` is appended when
/// not already present so callers can pass either shape. Every runtime
/// override (`timeout_secs` / `max_tokens` / `reasoning_effort` /
/// `extra_headers`) is set via a chain method on this builder before
/// [`Self::build`] — the built provider itself has no post-construction
/// mutators.
#[must_use]
pub struct OpenAiResponsesBuilder {
    alias: String,
    api_url: Option<String>,
    single_tool_rounds_supported: bool,
    credential: Option<String>,
    max_tokens: Option<u32>,
    top_p: Option<f64>,
    top_k: Option<u32>,
    min_p: Option<f64>,
    reasoning_effort: Option<String>,
    reasoning_surface: Option<super::openai_reasoning::ReasoningSurface>,
    timeout_secs: Option<u64>,
    extra_headers: std::collections::HashMap<String, String>,
}

impl OpenAiResponsesBuilder {
    pub(crate) fn reasoning_surface(
        mut self,
        surface: Option<super::openai_reasoning::ReasoningSurface>,
    ) -> Self {
        self.reasoning_surface = surface;
        self
    }

    pub(crate) fn single_tool_rounds_supported(mut self, supported: bool) -> Self {
        self.single_tool_rounds_supported = supported;
        self
    }

    /// Override the API endpoint. The `/responses` suffix is appended
    /// automatically if the input does not already end in it.
    pub fn api_url(mut self, api_url: &str) -> Self {
        self.api_url = Some(api_url.to_string());
        self
    }

    /// Explicit API credential. Whitespace-only inputs collapse to
    /// `None`.
    pub fn credential(mut self, credential: Option<&str>) -> Self {
        self.credential = credential
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToString::to_string);
        self
    }

    pub fn max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn top_p(mut self, top_p: Option<f64>) -> Self {
        self.top_p = top_p;
        self
    }

    pub fn top_k(mut self, top_k: Option<u32>) -> Self {
        self.top_k = top_k;
        self
    }

    pub fn min_p(mut self, min_p: Option<f64>) -> Self {
        self.min_p = min_p;
        self
    }

    pub fn reasoning_effort(mut self, reasoning_effort: Option<String>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    /// Override the non-streaming HTTP request timeout. Values of 0 are
    /// ignored (the default 120 s is kept) so a stray `Some(0)` from
    /// config cannot silently disable the safety timeout — same guard
    /// applied by [`OpenAiBuilder::timeout_secs`],
    /// [`crate::compatible::OpenAiCompatibleBuilder::timeout_secs`], and
    /// [`crate::openrouter::OpenRouterBuilder::timeout_secs`].
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        if secs > 0 {
            self.timeout_secs = Some(secs);
        }
        self
    }

    /// Set extra HTTP headers to include on every request. Reserved
    /// keys (e.g. `Authorization`) are dropped at request-build time —
    /// see [`OpenAiResponsesModelProvider`] for details.
    pub fn extra_headers(mut self, headers: std::collections::HashMap<String, String>) -> Self {
        self.extra_headers = headers;
        self
    }

    pub fn build(self) -> OpenAiResponsesModelProvider {
        let responses_url = self
            .api_url
            .as_deref()
            .map(|url| {
                let trimmed = url.trim_end_matches('/');
                if trimmed.ends_with("/responses") {
                    trimmed.to_string()
                } else {
                    format!("{trimmed}/responses")
                }
            })
            .unwrap_or_else(|| RESPONSES_URL.to_string());
        OpenAiResponsesModelProvider {
            alias: self.alias,
            responses_url,
            single_tool_rounds_supported: self.single_tool_rounds_supported,
            credential: self.credential,
            max_tokens: self.max_tokens,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            reasoning_effort: self.reasoning_effort,
            reasoning_surface: self.reasoning_surface,
            timeout_secs: self.timeout_secs.unwrap_or(120),
            extra_headers: self.extra_headers,
        }
    }
}

impl OpenAiResponsesModelProvider {
    fn profile_effort(
        &self,
        model: &str,
        level: Option<zeroclaw_api::model_provider::ThinkingLevel>,
        has_tools: bool,
        call: ReasoningCall,
    ) -> Option<NativeEffort> {
        ReasoningContext {
            surface: self.reasoning_surface,
            api: ReasoningApi::Responses,
            alias: &self.alias,
            model,
            has_tools,
            custom_endpoint: self.responses_url.trim_end_matches('/') != RESPONSES_URL,
            call,
        }
        .resolve_level(
            level,
            self.reasoning_effort.as_deref(),
            self.reasoning_effort.as_deref(),
        )
    }

    fn apply_profile_effort(
        &self,
        request: &mut ResponsesApiRequest,
        level: Option<zeroclaw_api::model_provider::ThinkingLevel>,
        call: ReasoningCall,
    ) {
        if let Some(effort) = self.profile_effort(
            &request.model,
            level,
            has_responses_tools(request.tools.as_deref()),
            call,
        ) {
            request.reasoning = Some(ResponsesApiReasoning {
                effort: effort.as_str().to_owned(),
            });
            request.temperature = profile_temperature(request.temperature, Some(effort));
        } else {
            request.temperature = Self::fallback_temperature(
                &request.model,
                request.temperature,
                request
                    .reasoning
                    .as_ref()
                    .map(|reasoning| reasoning.effort.as_str()),
            );
        }
    }

    // Custom Responses aliases may lack a native profile. Only a turn override
    // selecting reasoning should suppress their configured sampling behavior.
    fn fallback_temperature(
        model: &str,
        temperature: Option<f64>,
        effort: Option<&str>,
    ) -> Option<f64> {
        if zeroclaw_api::reasoning_effort_override().is_some()
            && super::is_openai_reasoning_model(model)
            && effort.is_some_and(|value| value != "none")
        {
            None
        } else {
            temperature
        }
    }

    /// Entry point. Only `alias` is required; every other field is set
    /// via a labelled chain method on the returned [`OpenAiResponsesBuilder`].
    pub fn builder(alias: &str) -> OpenAiResponsesBuilder {
        OpenAiResponsesBuilder {
            alias: alias.to_string(),
            api_url: None,
            single_tool_rounds_supported: false,
            credential: None,
            max_tokens: None,
            top_p: None,
            top_k: None,
            min_p: None,
            reasoning_effort: None,
            reasoning_surface: None,
            timeout_secs: None,
            extra_headers: std::collections::HashMap::new(),
        }
    }

    /// `reasoning.effort` for `model`: this turn's effort fitted to a
    /// reasoning model, else the configured one.
    fn reasoning_effort_for_model(
        &self,
        model: &str,
        turn_effort: Option<&'static str>,
    ) -> Option<String> {
        turn_effort
            .filter(|_| super::is_openai_reasoning_model(model))
            .map(|effort| super::turn_reasoning_effort_for_model(model, effort).to_string())
            .or_else(|| self.reasoning_effort.clone())
    }

    fn build_request(
        &self,
        instructions: Option<String>,
        input: Vec<serde_json::Value>,
        tools: Option<Vec<ResponsesToolSpec>>,
        model: &str,
        temperature: Option<f64>,
        stream: bool,
    ) -> ResponsesApiRequest {
        let has_tools = has_responses_tools(tools.as_deref());
        let reasoning = self
            .reasoning_effort_for_model(model, zeroclaw_api::reasoning_effort_override())
            .map(|effort| ResponsesApiReasoning { effort });
        ResponsesApiRequest {
            model: model.to_string(),
            input,
            instructions,
            stream,
            tools,
            tool_choice: has_tools.then(|| "auto".to_string()),
            parallel_tool_calls: has_tools.then_some(true),
            temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            max_output_tokens: self.max_tokens,
            reasoning,
        }
    }

    fn build_default_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (key, value) in &self.extra_headers {
            if key.eq_ignore_ascii_case("authorization") {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "header": key,
                            "reason": "reserved_authorization_overridden_by_provider_credential",
                        })),
                    "Dropping reserved 'Authorization' entry from extra_headers; built-in provider credential is authoritative. Rotate the credential via the 'credential' constructor argument instead."
                );
                continue;
            }
            match (
                HeaderName::from_bytes(key.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                (Ok(name), Ok(val)) => {
                    headers.insert(name, val);
                }
                _ => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"header": key})),
                        "Skipping invalid extra header name or value"
                    );
                }
            }
        }
        headers
    }

    /// OpenCode affinity header value for the calling conversation, or `None`
    /// when this provider does not target OpenCode.
    ///
    /// `responses_url` is the full endpoint rather than a base URL; the target
    /// test parses its host, so it matches either shape. Returns `None` when
    /// the operator already pinned a valid header value through
    /// `extra_headers`, which `build_default_headers` puts on every request; a
    /// second value here would send the header twice. A pinned value
    /// `build_default_headers` skips as invalid does not count.
    fn opencode_session_value(&self) -> Option<String> {
        if crate::opencode_session::operator_pinned_session(&self.extra_headers) {
            return None;
        }
        crate::opencode_session::session_token(&self.responses_url)
    }

    /// Attach the OpenCode affinity header, for request paths that build in the
    /// caller's task. The streaming path resolves the value before its spawn.
    fn apply_opencode_session_header(
        &self,
        req: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        match self.opencode_session_value() {
            Some(session) => req.header(OPENCODE_SESSION_HEADER, session),
            None => req,
        }
    }

    fn http_client(&self) -> Client {
        let default_headers = self.build_default_headers();
        if default_headers.is_empty()
            && !crate::opencode_session::is_opencode_target(&self.responses_url)
        {
            return zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
                "model_provider.openai",
                self.timeout_secs,
                10,
            );
        }
        let mut builder = Client::builder()
            .timeout(std::time::Duration::from_secs(self.timeout_secs))
            .connect_timeout(std::time::Duration::from_secs(10));
        if !default_headers.is_empty() {
            builder = builder.default_headers(default_headers);
        }
        let builder = crate::opencode_session::restrict_redirects(builder, &self.responses_url);
        let builder = zeroclaw_config::schema::apply_runtime_proxy_to_builder(
            builder,
            "model_provider.openai",
        );
        builder.build().unwrap_or_else(|_| Client::new())
    }

    /// Sibling `/models` endpoint next to the configured `/responses` URL,
    /// following the same OpenAI-compatible convention used elsewhere in
    /// this crate (base URL with the wire-specific suffix stripped, plus
    /// `/models`).
    fn models_url(&self) -> String {
        let base = self
            .responses_url
            .trim_end_matches('/')
            .strip_suffix("/responses")
            .unwrap_or(&self.responses_url)
            .trim_end_matches('/');
        format!("{base}/models")
    }

    fn streaming_client(&self) -> (Client, Option<HeaderValue>) {
        let default_headers = self.build_default_headers();
        let client_request_id = default_headers.get("x-client-request-id").cloned();
        let read_timeout_secs = super::stream_idle_timeout(self.timeout_secs)
            .duration()
            .as_secs();
        if default_headers.is_empty()
            && !crate::opencode_session::is_opencode_target(&self.responses_url)
        {
            return (
                zeroclaw_config::schema::build_runtime_proxy_client_with_read_timeout(
                    "model_provider.openai",
                    read_timeout_secs,
                    10,
                ),
                None,
            );
        }
        let mut builder = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(std::time::Duration::from_secs(read_timeout_secs));
        if !default_headers.is_empty() {
            builder = builder.default_headers(default_headers);
        }
        let builder = crate::opencode_session::restrict_redirects(builder, &self.responses_url);
        let builder = zeroclaw_config::schema::apply_runtime_proxy_to_builder(
            builder,
            "model_provider.openai",
        );
        match builder.build() {
            Ok(client) => (client, client_request_id),
            Err(_) => (Client::new(), None),
        }
    }
}

impl OpenAiResponsesModelProvider {
    fn bounded_http_client(&self) -> anyhow::Result<Client> {
        let builder = Client::builder()
            .timeout(std::time::Duration::from_secs(self.timeout_secs))
            .connect_timeout(std::time::Duration::from_secs(10))
            .default_headers(self.build_default_headers());
        crate::bounded::client(builder, Some("model_provider.openai"))
    }

    async fn chat_inner(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ProviderChatResponse> {
        if let Some(budget) = budget {
            budget.ensure_available()?;
        }
        let credential = self.credential.as_ref().ok_or_else(|| {
            anyhow::Error::msg("OpenAI API key not set. Set OPENAI_API_KEY or edit config.toml.")
        })?;
        let (instructions, input) = build_responses_input(request.messages, model);
        let instructions = instructions.filter(|text| !text.is_empty());
        let tools = convert_tools(request.tools);
        let tools_count = tools.as_ref().map_or(0, Vec::len);
        let mut req = self.build_request(instructions, input, tools, model, temperature, false);
        self.apply_profile_effort(&mut req, request.thinking_level, ReasoningCall::Turn);
        if tools_count > 0
            && policy == zeroclaw_api::model_provider::ToolRoundPolicy::Single
            && self.supports_single_tool_rounds(model)
        {
            req.parallel_tool_calls = Some(false);
        }
        if ::zeroclaw_log::debug_enabled() {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                    .with_attrs(::serde_json::json!({
                        "provider": "openai",
                        "alias": &self.alias,
                        "request_api": "responses",
                        "model": model,
                        "stream": false,
                        "tools_count": tools_count,
                        "tool_choice": req.tool_choice.as_deref(),
                        "parallel_tool_calls": req.parallel_tool_calls,
                    })),
                "openai responses provider request prepared"
            );
        }
        let client = match budget {
            Some(_) => self.bounded_http_client()?,
            None => self.http_client(),
        };
        let request = self
            .apply_opencode_session_header(
                client
                    .post(&self.responses_url)
                    .header("Authorization", format!("Bearer {credential}")),
            )
            .json(&req);
        let response = crate::bounded::send(request, budget, None).await?;
        if !response.status().is_success() {
            return Err(super::api_error("OpenAI", response).await);
        }
        let body: ResponsesApiBody = response.json().await?;
        Ok(ProviderChatResponse {
            text: extract_responses_api_text(&body),
            tool_calls: extract_responses_api_tool_calls(&body),
            usage: parse_responses_usage(body.usage.as_ref()),
            reasoning_content: None,
        })
    }
}

#[async_trait]
impl ModelProvider for OpenAiResponsesModelProvider {
    fn supports_single_tool_rounds(&self, _model: &str) -> bool {
        self.single_tool_rounds_supported
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            prompt_caching: false,
            extended_thinking: false,
        }
    }

    /// Reports the instance's resolved endpoint so callers can verify which
    /// host a responses provider will actually hit (e.g. a compat family's
    /// default base vs. OpenAI's).
    fn default_base_url(&self) -> Option<&str> {
        Some(&self.responses_url)
    }

    fn default_wire_api(&self) -> &str {
        "responses"
    }

    fn supports_native_tools(&self) -> bool {
        true
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_streaming_tool_events(&self) -> bool {
        true
    }

    /// Configured Responses-wire aliases (custom/self-hosted endpoints using
    /// `wire_api = "responses"`) have no default public fallback the way the
    /// OpenAI family does, so an unimplemented listing method here silently
    /// drops the configured endpoint in favor of a generic catalog. Probe
    /// the sibling `/models` endpoint next to the configured `/responses`
    /// URL, the same OpenAI-compatible convention `OpenAiCompatibleModelProvider`
    /// uses, so a credentialed or header-authenticated alias returns its own
    /// live models instead of an unrelated public list.
    async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        let url = self.models_url();
        let mut request = self.http_client().get(&url);
        if let Some(credential) = self.credential.as_deref() {
            request = request.header("Authorization", format!("Bearer {credential}"));
        }
        let response = request.send().await.map_err(|error| {
            anyhow::Error::msg(format!(
                "OpenAI Responses model list request failed: {url}: {error}"
            ))
        })?;
        if !response.status().is_success() {
            let status = response.status();
            anyhow::bail!("OpenAI Responses model list failed at {url}: HTTP {status}");
        }
        let bytes = read_body_capped(response, MAX_MODELS_RESPONSE_BYTES).await?;
        crate::compatible::parse_model_ids_from_bytes(&bytes)
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            anyhow::Error::msg("OpenAI API key not set. Set OPENAI_API_KEY or edit config.toml.")
        })?;
        let mut messages = Vec::new();
        if let Some(sys) = system_prompt {
            messages.push(ChatMessage::system(sys));
        }
        messages.push(ChatMessage::user(message));
        let (instructions, input) = build_responses_input(&messages, model);
        let instructions = instructions.filter(|text| !text.is_empty());
        let mut req = self.build_request(instructions, input, None, model, temperature, false);
        self.apply_profile_effort(
            &mut req,
            zeroclaw_api::current_one_shot_native_thinking_level(),
            ReasoningCall::OneShot,
        );
        let response = self
            .apply_opencode_session_header(
                self.http_client()
                    .post(&self.responses_url)
                    .header("Authorization", format!("Bearer {credential}")),
            )
            .json(&req)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(responses_api_error("OpenAI", response).await);
        }
        let StringResponsesApiBody(body) = response.json().await?;
        let body = body.inspect_err(|_| {
            crate::dispatch::accounting::finish_current_string_attempt_after_completed_response();
        })?;
        extract_responses_api_text(&body)
            .ok_or_else(|| anyhow::Error::msg("No response from OpenAI"))
    }

    async fn chat(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ProviderChatResponse> {
        self.chat_with_tool_round_policy(
            request,
            model,
            temperature,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
        )
        .await
    }

    async fn chat_with_tool_round_policy(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> anyhow::Result<ProviderChatResponse> {
        self.chat_inner(request, model, temperature, policy, None)
            .await
    }

    async fn chat_with_attempt_budget(
        &self,
        request: crate::traits::ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: &zeroclaw_api::model_provider::GenerationAttemptBudget,
    ) -> anyhow::Result<crate::traits::ChatResponse> {
        self.chat_inner(request, model, temperature, policy, Some(budget))
            .await
    }

    fn stream_chat(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        self.stream_chat_with_tool_round_policy(
            request,
            model,
            temperature,
            options,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
        )
    }

    fn stream_chat_with_tool_round_policy(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        if !options.enabled {
            return stream::once(async { Ok(StreamEvent::Final) }).boxed();
        }

        let credential = match self.credential.clone() {
            Some(c) => c,
            None => {
                let err = StreamError::ModelProvider("OpenAI API key not set".to_string());
                return stream::once(async move {
                    crate::dispatch::accounting::finish_current_attempt_rejected_before_generation(
                    );
                    Err(err)
                })
                .boxed();
            }
        };

        let single_tool_rounds = policy == zeroclaw_api::model_provider::ToolRoundPolicy::Single
            && self.supports_single_tool_rounds(model);
        let messages_owned = request.messages.to_vec();
        let tools_owned = request.tools.map(<[ToolSpec]>::to_vec);
        let model = model.to_string();
        let responses_url = self.responses_url.clone();
        // Resolved before the spawn: `spawn!` propagates the tracing span but
        // not task-locals, so the conversation scope is unreadable inside.
        let opencode_session = self.opencode_session_value();
        let count_tokens = options.count_tokens;
        let effort = self.profile_effort(
            &model,
            request.thinking_level,
            request.tools.is_some_and(|tools| !tools.is_empty()),
            ReasoningCall::Turn,
        );
        let reasoning_effort = effort.map(|effort| effort.as_str().to_owned()).or_else(|| {
            self.reasoning_effort_for_model(&model, zeroclaw_api::reasoning_effort_override())
        });
        let temperature = match effort {
            Some(_) => profile_temperature(temperature, effort),
            None => Self::fallback_temperature(&model, temperature, reasoning_effort.as_deref()),
        };
        let max_tokens = self.max_tokens;
        let top_p = self.top_p;
        let top_k = self.top_k;
        let min_p = self.min_p;
        let (client, configured_request_id) = self.streaming_client();
        let idle_timeout = super::stream_idle_timeout(self.timeout_secs);
        let alias = ::zeroclaw_log::debug_enabled().then(|| self.alias.clone());

        let (tx, rx) = tokio::sync::mpsc::channel::<StreamResult<StreamEvent>>(100);
        let delivery = ResponsesRequestDelivery::default();
        let send_delivery = delivery.clone();
        let handle = ::zeroclaw_spawn::spawn!(async move {
            let (instructions, input) = build_responses_input(&messages_owned, &model);
            let instructions = instructions.filter(|text| !text.is_empty());
            let tools = convert_tools(tools_owned.as_deref());
            let tools_count = tools.as_ref().map_or(0, Vec::len);
            let has_tools = has_responses_tools(tools.as_deref());
            let reasoning = reasoning_effort.map(|effort| ResponsesApiReasoning { effort });
            let req = ResponsesApiRequest {
                model,
                input,
                instructions,
                stream: true,
                tools,
                tool_choice: has_tools.then(|| "auto".to_string()),
                parallel_tool_calls: has_tools.then_some(!single_tool_rounds),
                temperature,
                top_p,
                top_k,
                min_p,
                max_output_tokens: max_tokens,
                reasoning,
            };
            if let Some(alias) = alias.as_deref() {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                        .with_attrs(::serde_json::json!({
                            "provider": "openai",
                            "alias": alias,
                            "request_api": "responses",
                            "model": &req.model,
                            "stream": true,
                            "tools_count": tools_count,
                            "tool_choice": req.tool_choice.as_deref(),
                            "parallel_tool_calls": req.parallel_tool_calls,
                        })),
                    "openai responses streaming provider request prepared"
                );
            }

            let mut request_builder = client
                .post(&responses_url)
                .header("Authorization", format!("Bearer {credential}"))
                .header("Accept", "text/event-stream");
            // reqwest merges client defaults only after the request is built.
            // Make a configured ID visible to the ID generator before send.
            if let Some(id) = configured_request_id {
                request_builder = request_builder.header("x-client-request-id", id);
            }
            if let Some(session) = opencode_session.as_deref() {
                request_builder = request_builder.header(OPENCODE_SESSION_HEADER, session);
            }
            let request_builder = request_builder.json(&req);

            run_responses_sse(
                request_builder,
                &tx,
                &send_delivery,
                count_tokens,
                idle_timeout,
            )
            .await;
        });

        let guard = AbortOnDrop::new(handle.abort_handle());
        stream::unfold((rx, guard), |(mut rx, guard)| async move {
            rx.recv().await.map(|event| (event, (rx, guard)))
        })
        .inspect(move |event| delivery.settle(event))
        .boxed()
    }
}

impl ::zeroclaw_api::attribution::Attributable for OpenAiResponsesModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::OpenAi,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tool_round_policy_tests {
    use super::*;
    use crate::ProviderDispatch;
    use crate::traits::ToolRoundPolicy;
    use axum::{Json, Router, routing::post};
    use std::sync::{Arc, Mutex};

    struct ModelPolicyCapture {
        calls: Arc<Mutex<Vec<(String, ToolRoundPolicy)>>>,
        fail_once: std::sync::atomic::AtomicBool,
        streaming: bool,
    }

    impl zeroclaw_api::attribution::Attributable for ModelPolicyCapture {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "policy-capture"
        }
    }

    #[async_trait]
    impl ModelProvider for ModelPolicyCapture {
        fn supports_single_tool_rounds(&self, model: &str) -> bool {
            model == "supported-model"
        }
        fn supports_native_tools(&self) -> bool {
            true
        }
        fn supports_streaming(&self) -> bool {
            self.streaming
        }
        fn supports_streaming_tool_events(&self) -> bool {
            self.streaming
        }
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!()
        }
        async fn chat_with_tool_round_policy(
            &self,
            _request: ProviderChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
            policy: ToolRoundPolicy,
        ) -> anyhow::Result<ProviderChatResponse> {
            self.calls.lock().unwrap().push((model.into(), policy));
            if self
                .fail_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                anyhow::bail!("503 temporarily unavailable");
            }
            Ok(ProviderChatResponse {
                text: Some("ok".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }
        fn stream_chat_with_tool_round_policy(
            &self,
            _request: ProviderChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
            policy: ToolRoundPolicy,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.calls.lock().unwrap().push((model.into(), policy));
            stream::iter([
                Ok(StreamEvent::TextDelta(StreamChunk::delta("ok"))),
                Ok(StreamEvent::Final),
            ])
            .boxed()
        }
    }

    fn model_capture(
        calls: &Arc<Mutex<Vec<(String, ToolRoundPolicy)>>>,
        fail_once: bool,
        streaming: bool,
    ) -> Box<dyn ModelProvider> {
        Box::new(ModelPolicyCapture {
            calls: Arc::clone(calls),
            fail_once: std::sync::atomic::AtomicBool::new(fail_once),
            streaming,
        })
    }

    #[tokio::test]
    async fn model_routes_retries_and_reachable_fallbacks_preserve_tool_round_policy() {
        use crate::reliable::{ReliableModelProvider, ReliableModelProviderEntry};
        use crate::router::{Route, RouterModelProvider};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let messages = [ChatMessage::user("go")];
        let request = ProviderChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        for (streaming, retries) in [(false, 0), (false, 1), (true, 0)] {
            let reliable = ReliableModelProvider::new_with_entries(
                "reliable",
                vec![
                    ReliableModelProviderEntry::new_pinned(
                        "primary",
                        "custom.primary",
                        "primary",
                        "supported-model",
                        model_capture(&calls, false, streaming),
                    ),
                    ReliableModelProviderEntry::new_pinned(
                        "fallback",
                        "custom.fallback",
                        "fallback",
                        "unsupported-model",
                        model_capture(&calls, false, streaming),
                    ),
                ],
                0,
                1,
            );
            assert!(!reliable.supports_single_tool_rounds("supported-model"));
            let reliable = ReliableModelProvider::new(
                "reliable",
                vec![
                    (
                        "custom.primary".into(),
                        model_capture(&calls, !streaming, streaming),
                    ),
                    (
                        "custom.fallback".into(),
                        model_capture(&calls, false, streaming),
                    ),
                ],
                retries,
                1,
            );
            assert!(reliable.supports_single_tool_rounds("supported-model"));
            assert!(!reliable.supports_single_tool_rounds("unsupported-model"));
            let router = RouterModelProvider::new(
                "router",
                vec![("custom.reliable".into(), Box::new(reliable))],
                vec![(
                    "single".into(),
                    Route {
                        provider_name: "custom.reliable".into(),
                        model: "supported-model".into(),
                    },
                )],
                "unsupported-model".into(),
            );
            assert!(!router.supports_single_tool_rounds("unsupported-model"));
            assert!(router.supports_single_tool_rounds("hint:single"));
            let dispatch = ProviderDispatch::from_ref(&router);
            calls.lock().unwrap().clear();
            if streaming {
                let mut events = dispatch.stream_chat_with_tool_round_policy(
                    request,
                    "hint:single",
                    None,
                    StreamOptions::new(true),
                    ToolRoundPolicy::Single,
                );
                while let Some(event) = events.next().await {
                    event.unwrap();
                }
            } else {
                dispatch
                    .chat_with_tool_round_policy(
                        request,
                        "hint:single",
                        None,
                        ToolRoundPolicy::Single,
                    )
                    .await
                    .unwrap();
            }
            let recorded = calls.lock().unwrap();
            assert_eq!(recorded.len(), if streaming { 1 } else { 2 });
            assert!(
                recorded
                    .iter()
                    .all(|(model, policy)| model == "supported-model"
                        && *policy == ToolRoundPolicy::Single)
            );
        }
        let reliable = ReliableModelProvider::new(
            "fallback",
            vec![("custom.primary".into(), model_capture(&calls, false, false))],
            0,
            1,
        )
        .with_model_fallbacks(std::collections::HashMap::from([(
            "supported-model".into(),
            vec!["unsupported-model".into()],
        )]));
        assert!(!reliable.supports_single_tool_rounds("supported-model"));
    }

    async fn wire_body(
        wire: u8,
        streaming: bool,
        policy: Option<ToolRoundPolicy>,
        tool_shape: u8,
    ) -> serde_json::Value {
        // The proxy tests point the process-wide runtime proxy at a throwaway
        // server for the OpenAI services; a client built while one of them
        // runs would send this fixture's request there instead.
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let captured = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&captured);
        let path = match wire {
            0 => "/chat/completions",
            1 => "/responses",
            _ => "/v1/messages",
        };
        let app = Router::new().route(path, post(move |Json(body): Json<serde_json::Value>| {
            let capture = Arc::clone(&capture);
            async move {
                *capture.lock().unwrap() = Some(body);
                let response = match (wire, streaming) {
                    (0, _) => r#"{"choices":[{"message":{"content":"ok"}}]}"#.to_string(),
                    (1, false) => r#"{"output_text":"ok","output":[]}"#.to_string(),
                    (1, true) => "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"output_text\":\"ok\"}}\n\n".to_string(),
                    (_, false) => r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#.to_string(),
                    (_, true) => concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    ).to_string(),
                };
                let content_type = if streaming && wire != 0 { "text/event-stream" } else { "application/json" };
                ([("content-type", content_type)], response)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        // The factory denies custom hosts. Opt in this local protocol fixture only.
        let provider: Box<dyn ModelProvider> = match wire {
            0 => Box::new(
                OpenAiModelProvider::builder("fixture")
                    .base_url(&url)
                    .credential(Some("test-key"))
                    .single_tool_rounds_supported(true)
                    .build(),
            ),
            1 => Box::new(
                OpenAiResponsesModelProvider::builder("fixture")
                    .api_url(&url)
                    .credential(Some("test-key"))
                    .single_tool_rounds_supported(true)
                    .build(),
            ),
            _ => Box::new(
                crate::anthropic::AnthropicModelProvider::builder("fixture")
                    .base_url(&url)
                    .credential(Some("test-key"))
                    .single_tool_rounds_supported(true)
                    .build(),
            ),
        };
        let provider = crate::model_pin::ModelPinnedProvider::builder("pinned")
            .pinned_model("fixture-model")
            .inner(provider)
            .build();
        let provider: Box<dyn ModelProvider> = Box::new(
            crate::vision_override::VisionOverrideProvider::new(Box::new(provider), true),
        );
        let provider: Box<dyn ModelProvider> = if wire == 0 && streaming {
            Box::new(crate::router::RouterModelProvider::new(
                "synthetic",
                vec![("openai.fixture".into(), provider)],
                vec![],
                "fixture-model".into(),
            ))
        } else {
            provider
        };
        let provider: Arc<dyn ModelProvider> = Arc::from(provider);
        assert!(provider.supports_single_tool_rounds("ignored"));
        let dispatch = ProviderDispatch::new(Arc::clone(&provider));
        let messages = [
            ChatMessage::user("continue"),
            ChatMessage::assistant(
                r#"{"content":"working","tool_calls":[{"id":"call-one","name":"echo","arguments":"{}"}]}"#,
            ),
            ChatMessage::tool(
                r#"{"tool_call_id":"call-one","tool_name":"echo","content":"result-one"}"#,
            ),
        ];
        let tools = if tool_shape == 2 {
            vec![ToolSpec::new(
                "echo",
                "Echo",
                serde_json::json!({"type": "object"}),
            )]
        } else {
            vec![]
        };
        let request = ProviderChatRequest {
            messages: &messages,
            tools: (tool_shape != 0).then_some(tools.as_slice()),
            thinking_level: None,
            thinking: None,
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            if streaming {
                let mut stream = match policy {
                    Some(policy) => dispatch.stream_chat_with_tool_round_policy(
                        request,
                        "ignored",
                        None,
                        StreamOptions::new(true),
                        policy,
                    ),
                    None => {
                        dispatch.stream_chat(request, "ignored", None, StreamOptions::new(true))
                    }
                };
                let mut final_seen = false;
                while let Some(event) = stream.next().await {
                    if matches!(event.unwrap(), StreamEvent::Final) {
                        final_seen = true;
                        break;
                    }
                }
                assert!(final_seen);
            } else {
                match policy {
                    Some(policy) => dispatch
                        .chat_with_tool_round_policy(request, "ignored", None, policy)
                        .await
                        .unwrap(),
                    None => dispatch.chat(request, "ignored", None).await.unwrap(),
                };
            }
        })
        .await
        .unwrap();
        server.abort();
        let body = captured.lock().unwrap().take().unwrap();
        assert_eq!(body["model"], "fixture-model");
        body
    }

    #[tokio::test]
    async fn goal_openai_string_raw_usage_is_optional_and_lossless() {
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let replies = Arc::new(Mutex::new(std::collections::VecDeque::from(vec![
            serde_json::json!({"choices":[{"message":{"content":"ok"}}]}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":null}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":8}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":8,"completion_tokens":"bad"}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":null}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":null}}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":null,"completion_tokens":3}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":null,"completion_tokens":null}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":8,"completion_tokens":null}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":0,"completion_tokens":0}}),
            serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":8,"completion_tokens":"bad"}}),
        ])));
        let replies_for_route = Arc::clone(&replies);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(_body): Json<serde_json::Value>| {
                let replies = Arc::clone(&replies_for_route);
                async move { Json(replies.lock().unwrap().pop_front().unwrap()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = OpenAiModelProvider::builder("fixture")
            .base_url(&url)
            .credential(Some("test-key"))
            .build();
        let dispatch = ProviderDispatch::new(Arc::new(provider));
        for case in 0..10 {
            let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
            assert_eq!(
                scope
                    .scope(dispatch.chat_with_system(None, "hello", "model", None))
                    .await
                    .unwrap(),
                "ok"
            );
            let report = scope.take();
            let outcome = report.attempts()[0].outcome();
            assert!(match case {
                0 | 1 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Missing),
                2 => matches!(
                    outcome,
                    crate::dispatch::AttemptUsageOutcome::Invalid {
                        reason: crate::dispatch::InvalidUsageReason::MissingOutput,
                        ..
                    }
                ),
                3 =>
                    matches!(outcome, crate::dispatch::AttemptUsageOutcome::Invalid { reason: crate::dispatch::InvalidUsageReason::MalformedUsage, observed } if observed.input_tokens == Some(8)),
                4 | 5 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Complete(usage)
                    if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
                        && usage.cached_input_tokens.is_none()),
                6 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Invalid {
                    reason: crate::dispatch::InvalidUsageReason::MissingInput, observed
                } if observed.output_tokens == Some(3)),
                7 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Missing),
                8 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Invalid {
                    reason: crate::dispatch::InvalidUsageReason::MissingOutput, observed
                } if observed.input_tokens == Some(8)),
                9 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Complete(usage)
                    if usage.input_tokens == Some(0) && usage.output_tokens == Some(0)),
                _ => false,
            });
        }
        let ordinary = crate::dispatch::AccountedChatScope::new();
        assert_eq!(
            ordinary
                .scope(dispatch.chat_with_system(None, "hello", "model", None))
                .await
                .unwrap(),
            "ok"
        );
        assert!(matches!(
            ordinary.take().attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::Missing
        ));
        server.abort();
    }

    #[tokio::test]
    async fn goal_openai_string_null_usage_matches_structured_dispatch() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, InvalidUsageReason};
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn signature(
            outcome: &AttemptUsageOutcome,
        ) -> (
            u8,
            Option<InvalidUsageReason>,
            Option<u64>,
            Option<u64>,
            Option<u64>,
        ) {
            match outcome {
                AttemptUsageOutcome::Missing => (0, None, None, None, None),
                AttemptUsageOutcome::Complete(usage) => (
                    1,
                    None,
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_input_tokens,
                ),
                AttemptUsageOutcome::Invalid { observed, reason } => (
                    2,
                    Some(*reason),
                    observed.input_tokens,
                    observed.output_tokens,
                    observed.cached_input_tokens,
                ),
                AttemptUsageOutcome::OutcomeUnknown { .. } => panic!("unexpected unknown outcome"),
                AttemptUsageOutcome::RejectedBeforeGeneration => {
                    panic!("unexpected pre-generation rejection")
                }
            }
        }

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let usages = [
            (
                serde_json::json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":null}),
                (1, None, Some(8), Some(3), None),
            ),
            (
                serde_json::json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":null}}),
                (1, None, Some(8), Some(3), None),
            ),
            (
                serde_json::json!({"prompt_tokens":null,"completion_tokens":3}),
                (
                    2,
                    Some(InvalidUsageReason::MissingInput),
                    None,
                    Some(3),
                    None,
                ),
            ),
            (
                serde_json::json!({"prompt_tokens":null,"completion_tokens":null}),
                (0, None, None, None, None),
            ),
            (serde_json::json!({}), (0, None, None, None, None)),
            (
                serde_json::json!({"prompt_tokens":8,"completion_tokens":null}),
                (
                    2,
                    Some(InvalidUsageReason::MissingOutput),
                    Some(8),
                    None,
                    None,
                ),
            ),
            (
                serde_json::json!({"prompt_tokens":0,"completion_tokens":0}),
                (1, None, Some(0), Some(0), None),
            ),
        ];
        let replies = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let replies_for_route = Arc::clone(&replies);
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_route = Arc::clone(&requests);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(_body): Json<serde_json::Value>| {
                let replies = Arc::clone(&replies_for_route);
                let requests = Arc::clone(&requests_for_route);
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    Json(replies.lock().unwrap().pop_front().unwrap())
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let _server = scopeguard::guard(server, |server| server.abort());
        let provider = OpenAiModelProvider::builder("fixture")
            .base_url(&url)
            .credential(Some("test-key"))
            .build();
        let dispatch = ProviderDispatch::new(Arc::new(provider));
        let messages = [ChatMessage::user("hello")];

        for (case, (usage, expected)) in usages.into_iter().enumerate() {
            let body = serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":usage});
            replies.lock().unwrap().extend([body.clone(), body]);
            let string_scope = AccountedChatScope::new_with_string_usage();
            assert_eq!(
                string_scope
                    .scope(dispatch.chat_with_system(None, "hello", "model", None))
                    .await
                    .unwrap(),
                "ok"
            );
            let string_report = string_scope.take();
            let structured_scope = AccountedChatScope::new();
            structured_scope
                .scope(dispatch.chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "model",
                    None,
                ))
                .await
                .unwrap();
            let structured_report = structured_scope.take();
            assert_eq!(string_report.attempts().len(), 1);
            assert_eq!(structured_report.attempts().len(), 1);
            assert_eq!(signature(string_report.attempts()[0].outcome()), expected);
            assert_eq!(
                signature(string_report.attempts()[0].outcome()),
                signature(structured_report.attempts()[0].outcome())
            );
            assert_eq!(requests.load(Ordering::SeqCst), 2 * (case + 1));
        }
    }

    #[tokio::test]
    async fn goal_string_usage_preserves_openai_and_anthropic_wires() {
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        for wire in 0..6 {
            let captured = Arc::new(Mutex::new(None));
            let capture = Arc::clone(&captured);
            let path = match wire {
                0 | 4 => "/chat/completions",
                1 | 3 | 5 => "/responses",
                _ => "/v1/messages",
            };
            let app = Router::new().route(path, post(move |Json(body): Json<serde_json::Value>| {
                let capture = Arc::clone(&capture);
                async move {
                    *capture.lock().unwrap() = Some(body);
                    Json(match wire {
                        0 => serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":8,"completion_tokens":3}}),
                        1 => serde_json::json!({"output_text":"ok","output":[],"usage":{"input_tokens":8,"output_tokens":3}}),
                        3 => serde_json::json!({"output_text":"ok","output":[],"usage":{"input_tokens":8,"output_tokens":3,"input_tokens_details":{"cached_tokens":"bad"}}}),
                        4 => serde_json::json!({"choices":null,"usage":{"prompt_tokens":8,"completion_tokens":3}}),
                        5 => serde_json::json!({"output":null,"usage":{"input_tokens":8,"output_tokens":3}}),
                        _ => serde_json::json!({"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":3}}),
                    })
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = ::zeroclaw_spawn::spawn!(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let provider: Arc<dyn ModelProvider> = match wire {
                0 | 4 => Arc::new(
                    OpenAiModelProvider::builder("fixture")
                        .base_url(&url)
                        .credential(Some("test-key"))
                        .build(),
                ),
                1 | 3 | 5 => Arc::new(
                    OpenAiResponsesModelProvider::builder("fixture")
                        .api_url(&url)
                        .credential(Some("test-key"))
                        .build(),
                ),
                _ => Arc::new(
                    crate::anthropic::AnthropicModelProvider::builder("fixture")
                        .base_url(&url)
                        .credential(Some("test-key"))
                        .build(),
                ),
            };
            let dispatch = ProviderDispatch::new(provider);
            let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
            let text = scope
                .scope(dispatch.chat_with_system(
                    Some("system"),
                    "hello",
                    "fixture-model",
                    Some(0.4),
                ))
                .await;
            let report = scope.take();
            server.abort();
            if wire >= 4 {
                assert!(text.is_err());
                assert!(report.accepted_route().is_none());
            } else {
                assert_eq!(text.unwrap(), "ok");
            }
            match report.attempts()[0].outcome() {
                crate::dispatch::AttemptUsageOutcome::Complete(usage) if wire < 3 => {
                    assert_eq!(
                        (usage.input_tokens, usage.output_tokens),
                        (Some(8), Some(3))
                    );
                }
                crate::dispatch::AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(usage),
                } if wire >= 4 => {
                    assert_eq!(
                        (usage.input_tokens, usage.output_tokens),
                        (Some(8), Some(3))
                    );
                }
                crate::dispatch::AttemptUsageOutcome::Invalid {
                    observed,
                    reason: crate::dispatch::InvalidUsageReason::MalformedUsage,
                } if wire == 3 => {
                    assert_eq!(
                        (observed.input_tokens, observed.output_tokens),
                        (Some(8), Some(3))
                    );
                    assert_eq!(observed.cached_input_tokens, None);
                }
                other => panic!("unexpected wire {wire} accounting: {other:?}"),
            }
            let body = captured.lock().unwrap().take().unwrap();
            assert_eq!(body["model"], "fixture-model");
            assert_eq!(body["temperature"], 0.4);
            assert!(body.to_string().contains("system"));
            assert!(body.to_string().contains("hello"));
            if wire == 2 {
                assert!(body.get("thinking").is_none());
            }
        }
    }

    #[tokio::test]
    async fn native_tool_round_flags_reach_stream_and_chat_wires_without_changing_defaults() {
        for wire in 0..3 {
            for streaming in [false, true] {
                for tool_shape in 0..3 {
                    let single =
                        wire_body(wire, streaming, Some(ToolRoundPolicy::Single), tool_shape).await;
                    let batch =
                        wire_body(wire, streaming, Some(ToolRoundPolicy::Batch), tool_shape).await;
                    let legacy = wire_body(wire, streaming, None, tool_shape).await;
                    assert_eq!(batch, legacy, "legacy and explicit Batch wire must match");
                    if tool_shape != 2 {
                        assert_eq!(single, batch, "tool-less request shape must not change");
                        assert!(single.get("parallel_tool_calls").is_none());
                        assert!(single.get("tool_choice").is_none());
                    } else if wire == 2 {
                        assert_eq!(single["tool_choice"]["type"], "auto");
                        assert_eq!(single["tool_choice"]["disable_parallel_tool_use"], true);
                        assert!(batch.get("tool_choice").is_none());
                    } else {
                        assert_eq!(single["parallel_tool_calls"], false);
                        if wire == 1 {
                            assert_eq!(batch["parallel_tool_calls"], true);
                        } else {
                            assert!(batch.get("parallel_tool_calls").is_none());
                        }
                    }
                    if wire == 2 {
                        let messages = single["messages"].as_array().unwrap();
                        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
                        assert_eq!(messages[1]["content"][1]["id"], "call-one");
                        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
                        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call-one");
                    } else if wire == 0 {
                        assert_eq!(single["messages"][1]["tool_calls"][0]["id"], "call-one");
                        assert_eq!(single["messages"][2]["tool_call_id"], "call-one");
                    } else {
                        let input = single["input"].as_array().unwrap();
                        let call = input
                            .iter()
                            .find(|item| item["type"] == "function_call")
                            .unwrap();
                        let result = input
                            .iter()
                            .find(|item| item["type"] == "function_call_output")
                            .unwrap();
                        assert_eq!(call["call_id"], "call-one");
                        assert_eq!(result["call_id"], "call-one");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn responses_request_ids_are_scoped_and_validated() {
        use super::{HeaderMap, HeaderValue, ResponsesRequestIds};
        use reqwest::{Method, Request};

        let mut ids = ResponsesRequestIds::default();
        let mut request = Request::new(
            Method::POST,
            "https://chatgpt.com/backend-api/codex/responses"
                .parse()
                .unwrap(),
        );
        ids.attach_client_id(&mut request);
        let first = ids.client.expect("first-party correlation ID");
        assert_eq!(request.headers()["x-client-request-id"], first.to_string());
        ids.attach_client_id(&mut request);
        assert_eq!(request.headers()["x-client-request-id"], first.to_string());

        let mut custom = Request::new(
            Method::POST,
            "https://example.test/responses".parse().unwrap(),
        );
        let mut custom_ids = ResponsesRequestIds::default();
        custom_ids.attach_client_id(&mut custom);
        assert!(custom_ids.client.is_none());
        assert!(!custom.headers().contains_key("x-client-request-id"));

        let provider = super::OpenAiResponsesModelProvider::builder("fixture")
            .extra_headers([("X-Client-Request-Id".into(), "fixture-request".into())].into())
            .build();
        let (client, configured_id) = provider.streaming_client();
        let mut pinned = client
            .post(super::RESPONSES_URL)
            .header("x-client-request-id", configured_id.unwrap())
            .build()
            .unwrap();
        let mut pinned_ids = ResponsesRequestIds::default();
        pinned_ids.attach_client_id(&mut pinned);
        assert!(pinned_ids.client.is_none());
        assert_eq!(pinned.headers()["x-client-request-id"], "fixture-request");

        let mut headers = HeaderMap::new();
        let codex_id = "00000000-0000-4000-8000-000000000001";
        headers.insert("x-oai-request-id", HeaderValue::from_static(codex_id));
        ids.observe_response(&headers);
        assert_eq!(ids.provider.as_deref(), Some(codex_id));
        headers.insert("x-request-id", HeaderValue::from_static("req_synthetic503"));
        ids.observe_response(&headers);
        assert_eq!(ids.provider.as_deref(), Some("req_synthetic503"));
        headers.insert("x-request-id", HeaderValue::from_static("invalid"));
        ids.observe_response(&headers);
        assert_eq!(ids.provider.as_deref(), Some(codex_id));
        for invalid in ["Bearer not-a-request-id", "req_", "req_value with spaces"] {
            headers.insert("x-request-id", HeaderValue::from_static(invalid));
            headers.insert("x-oai-request-id", HeaderValue::from_static(invalid));
            ids.observe_response(&headers);
            assert!(ids.provider.is_none());
        }
    }

    use super::*;

    #[tokio::test]
    async fn goal_string_usage_rejects_unsuccessful_openai_responses_status() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};
        use axum::{Json, Router, routing::post};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        use serde_json::json;

        for (status, malformed_output, failure_reason) in [
            (Some(json!("incomplete")), false, Some("output limit")),
            (Some(json!("failed")), false, Some("provider failed")),
            (Some(json!("failed")), true, Some("provider failed")),
            (Some(json!("cancelled")), false, None),
            (Some(json!("in_progress")), false, None),
            (Some(json!({"unexpected": true})), false, None),
            (Some(serde_json::Value::Null), false, None),
            (Some(json!("completed")), false, None),
            (None, false, None),
        ] {
            let successful = status
                .as_ref()
                .is_none_or(|status| status.as_str() == Some("completed"));
            let requests = Arc::new(AtomicUsize::new(0));
            let app = Router::new().route("/responses", {
                let requests = Arc::clone(&requests);
                post(move || {
                    let requests = Arc::clone(&requests);
                    let status = status.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        let mut response = json!({
                            "output_text": "response text",
                            "output": if malformed_output { serde_json::Value::Null } else { json!([]) },
                            "usage": {"input_tokens": 8, "output_tokens": 3}
                        });
                        if let Some(status) = status {
                            if status == "incomplete" {
                                response["incomplete_details"] = json!({"reason": failure_reason});
                            } else if let Some(reason) = failure_reason {
                                response["error"] = json!({"message": reason});
                            }
                            response["status"] = status;
                        }
                        Json(response)
                    }
                })
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = ::zeroclaw_spawn::spawn!(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let provider = OpenAiResponsesModelProvider::builder("fixture")
                .api_url(&url)
                .credential(Some("test-key"))
                .build();
            let dispatch = ProviderDispatch::from_ref(&provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let result = scope
                .scope(dispatch.chat_with_system(None, "hello", "fixture-model", None))
                .await;
            if successful {
                assert_eq!(result.unwrap(), "response text");
                scope.mark_logical_success();
            } else {
                let error = result.unwrap_err();
                let terminal = error.downcast_ref::<ResponsesStreamApiError>().unwrap();
                assert_eq!(
                    terminal.0,
                    failure_reason.unwrap_or("response did not complete")
                );
            }
            let report = scope.take();
            assert_eq!(report.accepted_route().is_some(), successful);
            assert_eq!(report.rejected_attempts().len(), usize::from(!successful));
            let [attempt] = report.attempts() else {
                panic!("expected one physical attempt");
            };
            assert!(matches!(
                attempt.outcome(),
                AttemptUsageOutcome::Complete(usage)
                    if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3))
            ));
            assert_eq!(requests.load(Ordering::SeqCst), 1);
            let ordinary = provider
                .chat_with_system(None, "hello", "fixture-model", None)
                .await;
            if malformed_output {
                assert!(
                    ordinary
                        .unwrap_err()
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(reqwest::Error::is_decode)
                );
            } else {
                assert_eq!(ordinary.unwrap(), "response text");
            }
            assert_eq!(requests.load(Ordering::SeqCst), 2);
            server.abort();
        }
    }

    #[tokio::test]
    async fn responses_model_listing_parses_normal_body() {
        use axum::{Json, Router, routing::get};
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/models",
            get(|| async {
                Json(serde_json::json!({
                    "data": [{"id": "z-model"}, {"id": "a-model"}]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind Responses model-list test server");
        let addr = listener
            .local_addr()
            .expect("Responses model-list test address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve Responses model-list test");
        });

        let provider = OpenAiResponsesModelProvider::builder("test")
            .api_url(&format!("http://{addr}"))
            .credential(Some("test-key"))
            .build();
        assert_eq!(
            provider
                .list_models()
                .await
                .expect("normal Responses catalog must parse"),
            vec!["a-model", "z-model"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn responses_model_listing_omits_empty_authorization_header() {
        use axum::{Json, Router, extract::Request, http::StatusCode, routing::get};
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/models",
            get(|request: Request| async move {
                if request.headers().get("authorization").is_some() {
                    Err(StatusCode::BAD_REQUEST)
                } else {
                    Ok(Json(serde_json::json!({
                        "data": [{"id": "unauthenticated-model"}]
                    })))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind Responses model-list test server");
        let addr = listener
            .local_addr()
            .expect("Responses model-list test address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve Responses model-list test");
        });

        let provider = OpenAiResponsesModelProvider::builder("test")
            .api_url(&format!("http://{addr}"))
            .build();
        assert_eq!(
            provider
                .list_models()
                .await
                .expect("unauthenticated Responses catalog must parse"),
            vec!["unauthenticated-model"]
        );
        server.abort();
    }

    /// A header-only configured Responses profile (a `Cookie`/`X-Auth`
    /// bridge rather than a credential resolved into `Authorization`) must
    /// reach `/models` carrying its configured `extra_headers`, and a real
    /// authorization failure on that path must stay actionable rather than
    /// being replaced by unrelated public catalog data.
    #[tokio::test]
    async fn responses_model_listing_carries_header_only_profile_and_surfaces_auth_failure() {
        use axum::{Json, Router, extract::Request, http::StatusCode, routing::get};
        use tokio::net::TcpListener;

        // Success case: the configured X-Auth header must arrive, and no
        // Authorization header should be synthesized for a header-only profile.
        let app = Router::new().route(
            "/models",
            get(|request: Request| async move {
                let headers = request.headers();
                if headers.get("authorization").is_some() {
                    return Err(StatusCode::BAD_REQUEST);
                }
                match headers.get("x-auth").and_then(|value| value.to_str().ok()) {
                    Some("bridge-token") => Ok(Json(serde_json::json!({
                        "data": [{"id": "header-only-model"}]
                    }))),
                    // Without the configured header the endpoint rejects the
                    // request, which is what the failure case below asserts.
                    _ => Err(StatusCode::FORBIDDEN),
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind header-only Responses test server");
        let addr = listener
            .local_addr()
            .expect("header-only Responses test address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve header-only Responses test");
        });

        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Auth".to_string(), "bridge-token".to_string());
        let provider = OpenAiResponsesModelProvider::builder("header-only")
            .api_url(&format!("http://{addr}"))
            .extra_headers(headers)
            .build();
        assert_eq!(
            provider
                .list_models()
                .await
                .expect("a header-only Responses profile must reach /models with its headers"),
            vec!["header-only-model"],
            "the configured extra_headers must be carried into the catalog request"
        );

        // Failure case: same endpoint, no configured bridge header. The 403
        // must surface as an actionable error, not an empty/public fallback.
        let unauthenticated = OpenAiResponsesModelProvider::builder("header-only-missing")
            .api_url(&format!("http://{addr}"))
            .build();
        let error = unauthenticated
            .list_models()
            .await
            .expect_err("a genuine Responses authorization failure must stay actionable");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("403"),
            "expected the endpoint's real authorization failure, got: {rendered}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn responses_model_listing_bounds_success_body() {
        use axum::{Router, body::Body, response::Response, routing::get};
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/models",
            get(|| async {
                Response::builder()
                    .status(200)
                    .body(Body::from(vec![
                        b'x';
                        (MAX_MODELS_RESPONSE_BYTES as usize) + 1
                    ]))
                    .expect("oversized test response")
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind Responses model-list test server");
        let addr = listener
            .local_addr()
            .expect("Responses model-list test address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve Responses model-list test");
        });

        let provider = OpenAiResponsesModelProvider::builder("test")
            .api_url(&format!("http://{addr}"))
            .credential(Some("test-key"))
            .build();
        let error = provider
            .list_models()
            .await
            .expect_err("oversized Responses catalog must be rejected");
        assert!(error.to_string().contains("exceeds"));
        server.abort();
    }

    #[tokio::test]
    async fn responses_completed_ignores_trailing_events_without_eof() {
        use axum::{Router, response::IntoResponse, routing::post};

        let app = Router::new().route(
            "/responses",
            post(|| async {
                let first = futures_util::stream::once(async {
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                        b"data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"output_text\":\"fallback\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"after-terminal\"}\n\n",
                    ))
                });
                let open = futures_util::stream::pending::<
                    Result<axum::body::Bytes, std::convert::Infallible>,
                >();
                axum::body::Body::from_stream(first.chain(open)).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind Responses SSE test server");
        let addr = listener.local_addr().expect("Responses SSE test address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve Responses SSE test");
        });
        let request = reqwest::Client::new().post(format!("http://{addr}/responses"));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamResult<StreamEvent>>(16);

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_responses_sse(
                request,
                &tx,
                &Default::default(),
                false,
                crate::StreamIdleBound::Fixed(crate::STREAM_IDLE_TIMEOUT),
            ),
        )
        .await
        .expect("response.completed must finish without waiting for EOF");
        drop(tx);
        server.abort();

        let mut text = None;
        let mut saw_final = false;
        while let Some(event) = rx.recv().await {
            match event {
                Ok(StreamEvent::TextDelta(chunk)) => text = Some(chunk.delta),
                Ok(StreamEvent::Final) => saw_final = true,
                _ => {}
            }
        }
        assert_eq!(text.as_deref(), Some("fallback"));
        assert!(saw_final, "response.completed must emit Final");
    }

    async fn capture_responses_bodies(
        stream: bool,
    ) -> (
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        String,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::http::header;
        use axum::response::IntoResponse;
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};
        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&captured);
        let app = Router::new().route(
            "/responses",
            post(move |Json(body): Json<serde_json::Value>| {
                let sink = Arc::clone(&sink);
                async move {
                    sink.lock().unwrap().push(body);
                    if stream {
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"output_text\":\"ok\"}}\n\n",
                        )
                            .into_response()
                    } else {
                        Json(serde_json::json!({"output_text": "ok", "output": []}))
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (captured, format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn responses_api_key_requests_use_developer_prompt_for_gpt62_only() {
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let messages = vec![
            ChatMessage::system("PROMPT-UNIQUE"),
            ChatMessage::user("hi"),
        ];
        let tools = vec![ToolSpec::new(
            "shell",
            "run",
            serde_json::json!({"type": "object"}),
        )];

        for (stream, bounded) in [(false, false), (false, true), (true, false)] {
            let (captured, url, server) = capture_responses_bodies(stream).await;
            let provider = OpenAiResponsesModelProvider::builder("test")
                .api_url(&url)
                .credential(Some("test-key"))
                .build();
            for model in ["gpt-6.2-sol", "us.openai.gpt-6.2-astra", "gpt-6.1"] {
                let request = ProviderChatRequest {
                    messages: &messages,
                    tools: Some(&tools),
                    thinking_level: None,
                    thinking: None,
                };
                if stream {
                    let mut events =
                        provider.stream_chat(request, model, None, StreamOptions::new(true));
                    while let Some(event) = events.next().await {
                        event.expect("stream event");
                    }
                } else if bounded {
                    use zeroclaw_api::model_provider::{GenerationAttemptBudget, ToolRoundPolicy};

                    let budget = GenerationAttemptBudget::new(1);
                    provider
                        .chat_with_attempt_budget(
                            request,
                            model,
                            None,
                            ToolRoundPolicy::Batch,
                            &budget,
                        )
                        .await
                        .expect("bounded chat");
                    assert_eq!(budget.remaining(), 0);
                } else {
                    provider.chat(request, model, None).await.expect("chat");
                }
            }
            server.abort();

            let bodies = captured.lock().unwrap();
            assert_eq!(bodies.len(), 3);
            for body in &bodies[..2] {
                assert!(
                    body.get("instructions").is_none(),
                    "stream={stream}, bounded={bounded}: {body}"
                );
                let input = body["input"].as_array().unwrap();
                assert_eq!(input[0]["type"], "message");
                assert_eq!(input[0]["role"], "developer");
                assert_eq!(input[0]["content"][0]["type"], "input_text");
                assert_eq!(input[0]["content"][0]["text"], "PROMPT-UNIQUE");
                assert_eq!(input[1]["role"], "user");
                assert_eq!(body.to_string().matches("PROMPT-UNIQUE").count(), 1);
                assert_eq!(body["tools"][0]["name"], "shell");
            }
            assert_eq!(bodies[1]["model"], "us.openai.gpt-6.2-astra");
            let legacy = &bodies[2];
            assert_eq!(legacy["instructions"], "PROMPT-UNIQUE");
            assert_eq!(legacy["input"].as_array().unwrap().len(), 1);
            assert_eq!(legacy["input"][0]["role"], "user");
            assert_eq!(legacy["tools"][0]["name"], "shell");
        }
    }

    #[tokio::test]
    async fn responses_api_key_empty_system_keeps_instructions_semantically_valid() {
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let (captured, url, server) = capture_responses_bodies(false).await;
        let provider = OpenAiResponsesModelProvider::builder("test")
            .api_url(&url)
            .credential(Some("test-key"))
            .build();
        let messages = vec![ChatMessage::system(""), ChatMessage::user("hi")];
        for model in ["gpt-6.2-sol", "gpt-6.1"] {
            provider
                .chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    model,
                    None,
                )
                .await
                .expect("chat");
        }
        server.abort();
        let bodies = captured.lock().unwrap();
        for body in bodies.iter() {
            assert!(body.get("instructions").is_none(), "{body}");
        }
        // No empty developer placeholder for GPT-6.2; only the user turn remains.
        assert_eq!(bodies[0]["input"].as_array().unwrap().len(), 1);
        assert_eq!(bodies[0]["input"][0]["role"], "user");
    }

    #[tokio::test]
    async fn responses_api_key_missing_system_preserves_default_prompt() {
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let (captured, url, server) = capture_responses_bodies(false).await;
        let provider = OpenAiResponsesModelProvider::builder("test")
            .api_url(&url)
            .credential(Some("test-key"))
            .build();
        let messages = [ChatMessage::user("hi")];
        for model in ["gpt-6.2-sol", "gpt-6.1"] {
            provider
                .chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    model,
                    None,
                )
                .await
                .expect("chat");
        }
        server.abort();

        let bodies = captured.lock().unwrap();
        let [modern, legacy] = bodies.as_slice() else {
            panic!("expected two requests, got {}", bodies.len());
        };
        let fallback = "You are ZeroClaw, a concise and helpful coding assistant.";
        let user = serde_json::json!({
            "type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]
        });
        let developer = serde_json::json!({
            "type": "message", "role": "developer",
            "content": [{"type": "input_text", "text": fallback}]
        });
        assert!(modern.get("instructions").is_none(), "{modern}");
        assert_eq!(modern["input"], serde_json::json!([developer, &user]));
        assert_eq!(legacy["instructions"], fallback);
        assert_eq!(legacy["input"], serde_json::json!([user]));
    }

    #[tokio::test]
    async fn responses_chat_propagates_usage() {
        use axum::{Json, Router, routing::post};
        use tokio::net::TcpListener;

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let app = Router::new().route(
            "/responses",
            post(|| async {
                Json(serde_json::json!({
                    "output_text": "ok",
                    "output": [],
                    "usage": {
                        "input_tokens": 120,
                        "input_tokens_details": {"cached_tokens": 45},
                        "output_tokens": 30
                    }
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = OpenAiResponsesModelProvider::builder("test")
            .api_url(&format!("http://{addr}"))
            .credential(Some("test-key"))
            .build();
        let messages = vec![ChatMessage::user("hello")];

        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-4o-mini",
                None,
            )
            .await
            .expect("chat should succeed");

        let usage = response
            .usage
            .expect("provider-reported usage should propagate");
        assert_eq!(usage.input_tokens, Some(120));
        assert_eq!(usage.cached_input_tokens, Some(45));
        assert_eq!(usage.output_tokens, Some(30));
        server_handle.abort();
    }

    #[tokio::test]
    async fn responses_provider_honors_runtime_proxy_config() {
        use axum::{Json, Router, extract::State, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;
        use zeroclaw_config::schema::{ProxyConfig, ProxyScope, set_runtime_proxy_config};

        async fn proxy_response(State(hits): State<Arc<AtomicUsize>>) -> Json<serde_json::Value> {
            hits.fetch_add(1, Ordering::SeqCst);
            Json(serde_json::json!({
                "output_text": "proxied",
                "output": []
            }))
        }

        async fn direct_response(State(hits): State<Arc<AtomicUsize>>) -> Json<serde_json::Value> {
            hits.fetch_add(1, Ordering::SeqCst);
            Json(serde_json::json!({
                "output_text": "direct",
                "output": []
            }))
        }

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;

        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_app = Router::new()
            .fallback(proxy_response)
            .with_state(Arc::clone(&proxy_hits));
        let proxy_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(proxy_listener, proxy_app).await.unwrap();
        });

        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let direct_app = Router::new()
            .route("/responses", post(direct_response))
            .with_state(Arc::clone(&direct_hits));
        let direct_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(direct_listener, direct_app).await.unwrap();
        });

        set_runtime_proxy_config(ProxyConfig {
            enabled: true,
            http_proxy: Some(format!("http://{proxy_addr}")),
            scope: ProxyScope::Services,
            services: vec!["model_provider.openai".to_string()],
            ..Default::default()
        });

        let provider = OpenAiResponsesModelProvider::builder("test")
            .api_url(&format!("http://{direct_addr}"))
            .credential(Some("test-key"))
            .build();
        let client = provider.http_client();
        let (streaming_client, _) = provider.streaming_client();
        set_runtime_proxy_config(ProxyConfig::default());

        let response = client
            .post(&provider.responses_url)
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("responses request should succeed through runtime proxy");
        let body: serde_json::Value = response
            .json()
            .await
            .expect("proxy should return a Responses-shaped JSON body");
        let streaming_response = streaming_client
            .post(&provider.responses_url)
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("streaming responses request should succeed through runtime proxy");
        let streaming_body: serde_json::Value = streaming_response
            .json()
            .await
            .expect("proxy should return a Responses-shaped JSON body");

        proxy_server.abort();
        direct_server.abort();

        assert_eq!(
            body.get("output_text").and_then(serde_json::Value::as_str),
            Some("proxied"),
            "Responses requests must use the runtime proxy client path for model_provider.openai"
        );
        assert_eq!(
            streaming_body
                .get("output_text")
                .and_then(serde_json::Value::as_str),
            Some("proxied"),
            "streaming Responses requests must use the runtime proxy client path for model_provider.openai"
        );
        assert_eq!(
            proxy_hits.load(Ordering::SeqCst),
            2,
            "runtime proxy server should receive the Responses request"
        );
        assert_eq!(
            direct_hits.load(Ordering::SeqCst),
            0,
            "direct Responses endpoint must not be contacted when the runtime proxy applies"
        );
    }

    #[test]
    fn creates_with_key() {
        let p = OpenAiModelProvider::builder("test")
            .credential(Some("openai-test-credential"))
            .build();
        assert_eq!(p.credential.as_deref(), Some("openai-test-credential"));
    }

    #[test]
    fn creates_without_key() {
        let p = OpenAiModelProvider::builder("test")
            .credential(None)
            .build();
        assert!(p.credential.is_none());
    }

    #[test]
    fn responses_url_appends_responses_to_custom_base() {
        let p = OpenAiResponsesModelProvider::builder("opencode")
            .api_url("https://opencode.ai/zen/v1")
            .credential(None)
            .build();
        assert_eq!(p.responses_url, "https://opencode.ai/zen/v1/responses");
    }

    #[test]
    fn responses_url_defaults_to_openai_when_base_absent() {
        let p = OpenAiResponsesModelProvider::builder("test")
            .credential(None)
            .build();
        assert_eq!(p.responses_url, RESPONSES_URL);
    }

    #[test]
    fn opencode_session_header_follows_the_built_request_destination() {
        // Header selection must agree with the parser that addresses the
        // request, not with a textual reading of the configured URI.
        for (api_url, expected_host) in [
            // `\` ends the authority; `@opencode.ai/zen/v1` is only path.
            (
                "https://relay.example\\@opencode.ai/zen/v1",
                "relay.example",
            ),
            // A percent-encoded host decodes to the relay.
            ("https://%6fpencode.ai/zen/v1", "opencode.ai"),
        ] {
            let provider = OpenAiResponsesModelProvider::builder("opencode")
                .api_url(api_url)
                .credential(Some("test-key"))
                .build();
            let request = provider
                .apply_opencode_session_header(reqwest::Client::new().post(&provider.responses_url))
                .build()
                .expect("request must build");
            let host = request.url().host_str().expect("request must have a host");
            assert_eq!(host, expected_host, "{api_url}");
            assert_eq!(
                request.headers().contains_key(OPENCODE_SESSION_HEADER),
                host == "opencode.ai",
                "{api_url}: header selection must match the request host {host}"
            );
        }
    }

    #[test]
    fn opencode_session_pin_counts_only_when_the_value_is_valid() {
        let provider_with = |value: &str| {
            OpenAiResponsesModelProvider::builder("opencode")
                .api_url("https://opencode.ai/zen/v1")
                .credential(Some("test-key"))
                .extra_headers(std::collections::HashMap::from([(
                    "x-opencode-session".to_string(),
                    value.to_string(),
                )]))
                .build()
        };
        assert!(
            provider_with("pinned-by-operator")
                .opencode_session_value()
                .is_none(),
            "a valid operator pin must win over the derived value"
        );
        assert!(
            provider_with("bad\nvalue")
                .opencode_session_value()
                .is_some(),
            "an invalid pinned value must not suppress the derived token"
        );
    }

    #[test]
    fn opencode_responses_clients_carry_the_cross_host_redirect_policy() {
        // reqwest's `Debug` names the redirect policy only when it is not the
        // default, so this checks both clients the Responses provider builds.
        let has_policy = |client: Client| format!("{client:?}").contains("redirect_policy");
        let provider = |api_url: &str| {
            OpenAiResponsesModelProvider::builder("opencode")
                .api_url(api_url)
                .credential(Some("test-key"))
                .build()
        };

        let opencode = provider("https://opencode.ai/zen/v1");
        assert!(has_policy(opencode.http_client()));
        assert!(has_policy(opencode.streaming_client().0));

        let other = provider("https://api.openai.com/v1");
        assert!(!has_policy(other.http_client()));
        assert!(!has_policy(other.streaming_client().0));
    }

    #[test]
    fn responses_provider_defaults_timeout_to_120() {
        let p = OpenAiResponsesModelProvider::builder("test").build();
        assert_eq!(
            p.timeout_secs, 120,
            "fresh provider must default timeout_secs to 120 (matches OpenAiCompatibleModelProvider)"
        );
    }

    #[test]
    fn responses_provider_defaults_extra_headers_to_empty() {
        let p = OpenAiResponsesModelProvider::builder("test").build();
        assert!(
            p.extra_headers.is_empty(),
            "fresh provider must default extra_headers to an empty HashMap"
        );
    }

    #[test]
    fn models_url_strips_responses_suffix_from_custom_base() {
        let p = OpenAiResponsesModelProvider::builder("custom")
            .api_url("https://custom.example.com/v1")
            .credential(Some("key"))
            .build();
        assert_eq!(p.responses_url, "https://custom.example.com/v1/responses");
        assert_eq!(p.models_url(), "https://custom.example.com/v1/models");
    }

    #[tokio::test]
    async fn list_models_probes_configured_endpoint_for_responses_wire_alias() {
        // A credentialed custom Responses-wire alias (`wire_api = "responses"`)
        // must list from its own configured `/models` endpoint rather than
        // silently falling back to a generic public catalog when the trait
        // default is used.
        use axum::Router;
        use axum::routing::get;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let captured_auth: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let captured_for_route = captured_auth.clone();
        let app = Router::new().route(
            "/v1/models",
            get(move |headers: axum::http::HeaderMap| {
                let captured = captured_for_route.clone();
                async move {
                    *captured.lock().unwrap() = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    axum::Json(serde_json::json!({
                        "data": [{"id": "custom-endpoint-only-model"}]
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = OpenAiResponsesModelProvider::builder("custom")
            .api_url(&format!("http://{addr}/v1"))
            .credential(Some("secret-key"))
            .build();

        let models = provider
            .list_models()
            .await
            .expect("configured Responses-wire alias must list from its own endpoint");
        assert_eq!(models, vec!["custom-endpoint-only-model".to_string()]);
        assert_eq!(
            captured_auth.lock().unwrap().as_deref(),
            Some("Bearer secret-key"),
            "the configured credential must reach the catalog probe"
        );

        server_handle.abort();
    }

    #[tokio::test]
    async fn list_models_surfaces_a_genuine_responses_endpoint_failure() {
        use axum::Router;
        use axum::routing::get;
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/v1/models",
            get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = OpenAiResponsesModelProvider::builder("custom")
            .api_url(&format!("http://{addr}/v1"))
            .credential(Some("bad-key"))
            .build();

        let error = provider
            .list_models()
            .await
            .expect_err("a genuine native listing failure must remain actionable");
        assert!(
            error.to_string().contains("HTTP 401"),
            "expected the real endpoint failure, got: {error}"
        );

        server_handle.abort();
    }

    #[test]
    fn timeout_secs_overrides_default() {
        let p = OpenAiResponsesModelProvider::builder("test")
            .timeout_secs(45)
            .build();
        assert_eq!(
            p.timeout_secs, 45,
            "builder .timeout_secs(...) must override the 120 default"
        );
    }

    #[test]
    fn extra_headers_propagates() {
        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Title".to_string(), "zeroclaw".to_string());
        headers.insert(
            "HTTP-Referer".to_string(),
            "https://example.com".to_string(),
        );
        let p = OpenAiResponsesModelProvider::builder("test")
            .extra_headers(headers)
            .build();
        assert_eq!(
            p.extra_headers.len(),
            2,
            "builder .extra_headers(...) must store the configured headers"
        );
        assert_eq!(
            p.extra_headers.get("X-Title").map(String::as_str),
            Some("zeroclaw"),
            "configured extra_headers entry must be retrievable by name"
        );
        assert_eq!(
            p.extra_headers.get("HTTP-Referer").map(String::as_str),
            Some("https://example.com"),
            "configured extra_headers entry must be retrievable by name"
        );
    }

    #[test]
    fn build_default_headers_is_empty_when_no_extra_headers() {
        let p = OpenAiResponsesModelProvider::builder("test").build();
        let headers = p.build_default_headers();
        assert!(
            headers.is_empty(),
            "build_default_headers must return an empty HeaderMap when extra_headers is empty"
        );
    }

    #[test]
    fn build_default_headers_includes_every_configured_entry() {
        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Title".to_string(), "zeroclaw".to_string());
        headers.insert(
            "HTTP-Referer".to_string(),
            "https://example.com".to_string(),
        );
        let p = OpenAiResponsesModelProvider::builder("test")
            .extra_headers(headers)
            .build();
        let default_headers = p.build_default_headers();
        assert_eq!(
            default_headers.len(),
            2,
            "every configured extra_headers entry must appear in build_default_headers output"
        );
        assert_eq!(
            default_headers.get("X-Title").and_then(|v| v.to_str().ok()),
            Some("zeroclaw"),
            "X-Title must round-trip into the HeaderMap"
        );
        assert_eq!(
            default_headers
                .get("HTTP-Referer")
                .and_then(|v| v.to_str().ok()),
            Some("https://example.com"),
            "HTTP-Referer must round-trip into the HeaderMap"
        );
    }

    #[test]
    fn build_default_headers_skips_invalid_header_name_without_panicking() {
        // A name with a space is invalid per RFC 7230; `HeaderName::from_bytes`
        // returns `Err`. The builder must log WARN and skip the entry rather
        // than panicking, matching `OpenAiCompatibleModelProvider::http_client`.
        let mut headers = std::collections::HashMap::new();
        headers.insert("X Valid".to_string(), "ok".to_string()); // space → invalid
        headers.insert("X-Also-Valid".to_string(), "ok".to_string());
        let p = OpenAiResponsesModelProvider::builder("test")
            .extra_headers(headers)
            .build();
        let default_headers = p.build_default_headers();
        assert_eq!(
            default_headers.len(),
            1,
            "only the valid header name should land in the HeaderMap"
        );
        assert!(
            default_headers.get("X-Also-Valid").is_some(),
            "X-Also-Valid must be present in the HeaderMap"
        );
    }

    #[test]
    fn build_default_headers_skips_invalid_header_value_without_panicking() {
        // A value containing a NUL byte is invalid per RFC 7230;
        // `HeaderValue::from_str` returns `Err`. The builder must skip
        // the entry rather than panicking.
        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Bad-Value".to_string(), "has\0nul".to_string()); // NUL → invalid
        headers.insert("X-Good-Value".to_string(), "ok".to_string());
        let p = OpenAiResponsesModelProvider::builder("test")
            .extra_headers(headers)
            .build();
        let default_headers = p.build_default_headers();
        assert_eq!(
            default_headers.len(),
            1,
            "only the valid header value should land in the HeaderMap"
        );
        assert!(
            default_headers.get("X-Good-Value").is_some(),
            "X-Good-Value must be present in the HeaderMap"
        );
    }

    #[test]
    fn build_default_headers_drops_authorization_in_favor_of_builtin() {
        let mut headers = std::collections::HashMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer operator-override".to_string(),
        );
        let p = OpenAiResponsesModelProvider::builder("test")
            .api_url("sk-builtin")
            .extra_headers(headers)
            .build();
        let default_headers = p.build_default_headers();
        assert!(
            default_headers.get("Authorization").is_none(),
            "operator-set Authorization must be dropped from default_headers so the built-in provider credential stays authoritative on the wire"
        );
        assert_eq!(
            default_headers.len(),
            0,
            "the only configured extra_headers entry was the reserved Authorization and must not appear in the resulting HeaderMap"
        );
    }

    #[test]
    fn build_default_headers_drops_authorization_case_insensitively() {
        // `authorization`, `AUTHORIZATION`, `Authorization` must all be
        // dropped — reqwest stores header names lowercased internally,
        // so the public contract is "any case". Verify all three.
        for variant in [
            "Authorization",
            "authorization",
            "AUTHORIZATION",
            "AuThOrIzAtIoN",
        ] {
            let mut headers = std::collections::HashMap::new();
            headers.insert(variant.to_string(), "Bearer x".to_string());
            let p = OpenAiResponsesModelProvider::builder("test")
                .api_url("sk-builtin")
                .extra_headers(headers)
                .build();
            let default_headers = p.build_default_headers();
            assert!(
                default_headers.get("Authorization").is_none(),
                "case variant {variant:?} must be dropped from default_headers (case-insensitive)"
            );
            assert_eq!(
                default_headers.len(),
                0,
                "case variant {variant:?} must produce an empty HeaderMap (only reserved Authorization configured)"
            );
        }
    }

    #[test]
    fn build_default_headers_preserves_non_authorization_extra_headers() {
        let mut headers = std::collections::HashMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer operator-override".to_string(),
        );
        headers.insert("X-Title".to_string(), "zeroclaw".to_string());
        headers.insert(
            "HTTP-Referer".to_string(),
            "https://example.com".to_string(),
        );
        headers.insert("X-Trace-Id".to_string(), "trace-123".to_string());
        let p = OpenAiResponsesModelProvider::builder("test")
            .api_url("sk-builtin")
            .extra_headers(headers)
            .build();
        let default_headers = p.build_default_headers();
        assert_eq!(
            default_headers.len(),
            3,
            "only the reserved Authorization is dropped; the three other custom headers must flow through"
        );
        assert!(
            default_headers.get("Authorization").is_none(),
            "Authorization must not appear in default_headers regardless of other entries"
        );
        assert_eq!(
            default_headers.get("X-Title").and_then(|v| v.to_str().ok()),
            Some("zeroclaw"),
            "X-Title must round-trip"
        );
        assert_eq!(
            default_headers
                .get("HTTP-Referer")
                .and_then(|v| v.to_str().ok()),
            Some("https://example.com"),
            "HTTP-Referer must round-trip"
        );
        assert_eq!(
            default_headers
                .get("X-Trace-Id")
                .and_then(|v| v.to_str().ok()),
            Some("trace-123"),
            "X-Trace-Id must round-trip"
        );
    }

    #[test]
    fn empty_key_is_treated_as_missing() {
        // Whitespace-only / empty credentials collapse to None so a stray
        // "" from config cannot produce a bogus `Bearer ` header. Matches
        // the trim-then-filter contract shared with anthropic/openrouter/
        // azure/compat.
        let p = OpenAiModelProvider::builder("test")
            .credential(Some(""))
            .build();
        assert!(p.credential.is_none());

        let p = OpenAiModelProvider::builder("test")
            .credential(Some("  \t  "))
            .build();
        assert!(p.credential.is_none());
    }

    #[tokio::test]
    async fn chat_fails_without_key() {
        let p = OpenAiModelProvider::builder("test")
            .credential(None)
            .build();
        let result = p.chat_with_system(None, "hello", "gpt-4o", Some(0.7)).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("API key not set"));
    }

    #[tokio::test]
    async fn chat_with_system_fails_without_key() {
        let p = OpenAiModelProvider::builder("test")
            .credential(None)
            .build();
        let result = p
            .chat_with_system(Some("You are ZeroClaw"), "test", "gpt-4o", Some(0.5))
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn string_completion_rejects_empty_and_think_only_text() {
        for text in ["", "  \n", "<think>internal reasoning</think>"] {
            let error = require_terminal_text(text.to_string())
                .expect_err("a string-only semantic-empty completion must fail");
            assert!(error.chain().any(|cause| {
                cause.is::<zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion>()
            }));
        }
    }

    #[test]
    fn string_completion_keeps_visible_text() {
        assert_eq!(
            require_terminal_text("final answer".to_string()).unwrap(),
            "final answer"
        );
    }

    #[test]
    fn request_serializes_with_system_message() {
        let req = ChatRequest {
            model: "gpt-4o".to_string(),
            messages: vec![
                Message {
                    role: "system".to_string(),
                    content: "You are ZeroClaw".to_string(),
                },
                Message {
                    role: "user".to_string(),
                    content: "hello".to_string(),
                },
            ],
            temperature: Some(0.7),
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
            reasoning_effort: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"role\":\"system\""));
        assert!(json.contains("\"role\":\"user\""));
        assert!(json.contains("gpt-4o"));
    }

    #[test]
    fn request_serializes_without_system() {
        let req = ChatRequest {
            model: "gpt-4o".to_string(),
            messages: vec![Message {
                role: "user".to_string(),
                content: "hello".to_string(),
            }],
            temperature: Some(0.0),
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
            reasoning_effort: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("system"));
        assert!(json.contains("\"temperature\":0.0"));
    }

    #[test]
    fn response_deserializes_single_choice() {
        let json = r#"{"choices":[{"message":{"content":"Hi!"}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.choices.len(), 1);
        assert_eq!(resp.choices[0].message.effective_content(), "Hi!");
    }

    #[test]
    fn response_deserializes_empty_choices() {
        let json = r#"{"choices":[]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert!(resp.choices.is_empty());
    }

    #[test]
    fn response_deserializes_multiple_choices() {
        let json = r#"{"choices":[{"message":{"content":"A"}},{"message":{"content":"B"}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.choices.len(), 2);
        assert_eq!(resp.choices[0].message.effective_content(), "A");
    }

    #[test]
    fn response_with_unicode() {
        let json = r#"{"choices":[{"message":{"content":"Hello \u03A9"}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            resp.choices[0].message.effective_content(),
            "Hello \u{03A9}"
        );
    }

    #[test]
    fn response_with_long_content() {
        let long = "x".repeat(100_000);
        let json = format!(r#"{{"choices":[{{"message":{{"content":"{long}"}}}}]}}"#);
        let resp: ChatResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(
            resp.choices[0].message.content.as_ref().unwrap().len(),
            100_000
        );
    }

    #[tokio::test]
    async fn warmup_without_key_is_noop() {
        let model_provider = OpenAiModelProvider::builder("test")
            .credential(None)
            .build();
        let result = model_provider.warmup().await;
        assert!(result.is_ok());
    }

    // ----------------------------------------------------------
    // Reasoning model fallback tests (reasoning_content)
    // ----------------------------------------------------------

    #[test]
    fn reasoning_content_does_not_become_empty_final_content() {
        let json = r#"{"choices":[{"message":{"content":"","reasoning_content":"Thinking..."}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.choices[0].message.effective_content(), "");
    }

    #[test]
    fn reasoning_content_does_not_become_missing_final_content() {
        let json =
            r#"{"choices":[{"message":{"content":null,"reasoning_content":"Thinking..."}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.choices[0].message.effective_content(), "");
    }

    #[test]
    fn reasoning_content_not_used_when_content_present() {
        let json = r#"{"choices":[{"message":{"content":"Hello","reasoning_content":"Ignored"}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.choices[0].message.effective_content(), "Hello");
    }

    #[test]
    fn native_response_reasoning_content_does_not_become_final_text() {
        let json =
            r#"{"choices":[{"message":{"content":"","reasoning_content":"Native thinking"}}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let msg = &resp.choices[0].message;
        assert_eq!(msg.effective_content(), None);
    }

    #[test]
    fn native_response_reasoning_content_ignored_when_content_present() {
        let json =
            r#"{"choices":[{"message":{"content":"Real answer","reasoning_content":"Ignored"}}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let msg = &resp.choices[0].message;
        assert_eq!(msg.effective_content(), Some("Real answer".to_string()));
    }

    #[tokio::test]
    async fn chat_with_tools_fails_without_key() {
        let p = OpenAiModelProvider::builder("test")
            .credential(None)
            .build();
        let messages = vec![ChatMessage::user("hello".to_string())];
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": {
                "name": "shell",
                "description": "Run a shell command",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" }
                    },
                    "required": ["command"]
                }
            }
        })];
        let result = p
            .chat_with_tools(&messages, &tools, "gpt-4o", Some(0.7))
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("API key not set"));
    }

    #[tokio::test]
    async fn chat_with_tools_rejects_invalid_tool_shape() {
        let p = OpenAiModelProvider::builder("test")
            .credential(Some("openai-test-credential"))
            .build();
        let messages = vec![ChatMessage::user("hello".to_string())];
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": {
                "name": "shell",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" }
                    },
                    "required": ["command"]
                }
            }
        })];

        let result = p
            .chat_with_tools(&messages, &tools, "gpt-4o", Some(0.7))
            .await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid OpenAI tool specification")
        );
    }

    #[test]
    fn native_tool_spec_deserializes_from_openai_format() {
        let json = serde_json::json!({
            "type": "function",
            "function": {
                "name": "shell",
                "description": "Run a shell command",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" }
                    },
                    "required": ["command"]
                }
            }
        });
        let spec = parse_native_tool_spec(json).unwrap();
        assert_eq!(spec.kind, "function");
        assert_eq!(spec.function.name, "shell");
    }

    #[test]
    fn native_response_parses_usage() {
        let json = r#"{
            "choices": [{"message": {"content": "Hello"}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 50}
        }"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let usage = resp.usage.unwrap();
        assert_eq!(usage.prompt_tokens, Some(100));
        assert_eq!(usage.completion_tokens, Some(50));
    }

    #[tokio::test]
    async fn chat_completions_usage_keeps_reasoning_tokens() {
        use axum::{Json, Router, routing::post};

        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                Json(serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {
                        "prompt_tokens": 120,
                        "completion_tokens": 400,
                        "total_tokens": 520,
                        "prompt_tokens_details": {"cached_tokens": 45},
                        "completion_tokens_details": {"reasoning_tokens": 320}
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let _ = axum::serve(listener, app).await;
        });
        let provider = OpenAiModelProvider::builder("test")
            .credential(Some("sk-test"))
            .base_url(&format!("http://{addr}"))
            .build();
        let messages = vec![ChatMessage::user("hello")];

        let chat_usage = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "o4-mini",
                None,
            )
            .await
            .expect("chat should succeed")
            .usage
            .expect("usage should propagate");
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": {"name": "shell", "description": "run", "parameters": {"type": "object"}}
        })];
        let tools_usage = provider
            .chat_with_tools(&messages, &tools, "o4-mini", None)
            .await
            .expect("chat_with_tools should succeed")
            .usage
            .expect("usage should propagate");
        server.abort();

        for usage in [chat_usage, tools_usage] {
            assert_eq!(usage.input_tokens, Some(120));
            assert_eq!(usage.output_tokens, Some(400));
            assert_eq!(usage.cached_input_tokens, Some(45));
            assert_eq!(usage.reasoning_tokens, Some(320));
        }
    }

    #[test]
    fn native_response_usage_tolerates_missing_or_malformed_completion_details() {
        for usage in [
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7}),
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7, "completion_tokens_details": null}),
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7, "completion_tokens_details": "n/a"}),
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7, "completion_tokens_details": {}}),
        ] {
            let resp: NativeChatResponse = serde_json::from_value(serde_json::json!({
                "choices": [{"message": {"content": "Hello"}}],
                "usage": usage
            }))
            .unwrap();
            let usage = resp.usage.unwrap().into_token_usage();
            assert_eq!(usage.output_tokens, Some(7));
            assert_eq!(usage.reasoning_tokens, None);
        }
    }

    #[test]
    fn native_response_parses_without_usage() {
        let json = r#"{"choices": [{"message": {"content": "Hello"}}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        assert!(resp.usage.is_none());
    }

    // ═══════════════════════════════════════════════════════════════════════
    // reasoning_content pass-through tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn parse_native_response_captures_reasoning_content() {
        let json = r#"{"choices":[{"message":{
            "content":"answer",
            "reasoning_content":"thinking step",
            "tool_calls":[{"id":"call_1","type":"function","function":{"name":"shell","arguments":"{}"}}]
        }}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let message = resp.choices.into_iter().next().unwrap().message;
        let parsed = OpenAiModelProvider::parse_native_response(message);
        assert_eq!(parsed.reasoning_content.as_deref(), Some("thinking step"));
        assert_eq!(parsed.text.as_deref(), Some("answer"));
        assert_eq!(parsed.tool_calls.len(), 1);
    }

    #[test]
    fn parse_native_response_rejects_reasoning_only_terminal_text() {
        let json =
            r#"{"choices":[{"message":{"content":"","reasoning_content":"thinking step"}}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let message = resp.choices.into_iter().next().unwrap().message;
        let parsed = OpenAiModelProvider::parse_native_response(message);
        assert_eq!(parsed.reasoning_content.as_deref(), Some("thinking step"));
        assert!(parsed.is_semantically_empty_terminal());
    }

    #[test]
    fn parse_native_response_none_reasoning_content_for_normal_model() {
        let json = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let message = resp.choices.into_iter().next().unwrap().message;
        let parsed = OpenAiModelProvider::parse_native_response(message);
        assert!(parsed.reasoning_content.is_none());
    }

    #[test]
    fn convert_messages_round_trips_reasoning_content() {
        use zeroclaw_api::model_provider::ChatMessage;

        let history_json = serde_json::json!({
            "content": "I will check",
            "tool_calls": [{
                "id": "tc_1",
                "name": "shell",
                "arguments": "{}"
            }],
            "reasoning_content": "Let me think..."
        });

        let messages = vec![ChatMessage::assistant(history_json.to_string())];
        let native = OpenAiModelProvider::convert_messages(&messages);
        assert_eq!(native.len(), 1);
        assert_eq!(
            native[0].reasoning_content.as_deref(),
            Some("Let me think...")
        );
    }

    #[test]
    fn convert_messages_no_reasoning_content_when_absent() {
        use zeroclaw_api::model_provider::ChatMessage;

        let history_json = serde_json::json!({
            "content": "I will check",
            "tool_calls": [{
                "id": "tc_1",
                "name": "shell",
                "arguments": "{}"
            }]
        });

        let messages = vec![ChatMessage::assistant(history_json.to_string())];
        let native = OpenAiModelProvider::convert_messages(&messages);
        assert_eq!(native.len(), 1);
        assert!(native[0].reasoning_content.is_none());
    }

    #[test]
    fn convert_messages_sanitizes_invalid_tool_arguments_to_empty_object() {
        // Pins that the openai `convert_messages` call site of
        // `sanitize_tool_arguments` is wired in. The helper contract itself is
        // covered in `compatible::tests::sanitize_tool_arguments_*`.
        use zeroclaw_api::model_provider::ChatMessage;

        let messages = vec![ChatMessage::assistant(
            r#"{"content":"trying","tool_calls":[{"id":"call_bad","name":"shell","arguments":"{\"command\":\"rm -rf"}]}"#.to_string(),
        )];

        let native = OpenAiModelProvider::convert_messages(&messages);
        let tool_calls = native[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id.as_deref(), Some("call_bad"));
        assert_eq!(tool_calls[0].function.name, "shell");
        assert_eq!(tool_calls[0].function.arguments, "{}");
    }

    #[test]
    fn convert_messages_passes_through_valid_tool_arguments() {
        // Companion regression: valid JSON must round-trip byte-for-byte.
        use zeroclaw_api::model_provider::ChatMessage;

        let messages = vec![ChatMessage::assistant(
            r#"{"content":"using","tool_calls":[{"id":"call_ok","name":"shell","arguments":"{\"command\":\"pwd\"}"}]}"#.to_string(),
        )];

        let native = OpenAiModelProvider::convert_messages(&messages);
        let tool_calls = native[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls[0].function.arguments, r#"{"command":"pwd"}"#);
    }

    #[test]
    fn native_message_omits_reasoning_content_when_none() {
        let msg = NativeMessage {
            role: "assistant".to_string(),
            content: Some("hi".to_string()),
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(!json.contains("reasoning_content"));
    }

    #[test]
    fn native_message_includes_reasoning_content_when_some() {
        let msg = NativeMessage {
            role: "assistant".to_string(),
            content: Some("hi".to_string()),
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: Some("thinking...".to_string()),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("reasoning_content"));
        assert!(json.contains("thinking..."));
    }

    // ═══════════════════════════════════════════════════════════════════════
    // Temperature adjustment tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn adjust_temperature_for_o1_models() {
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o1", 0.7),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o1-2024-12-17", 0.5),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o1-mini", 0.5),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o1-mini-2024-09-12", 0.7),
            1.0
        );
    }

    #[test]
    fn adjust_temperature_for_o3_models() {
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o3", 0.7),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o3-2025-04-16", 0.5),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o3-mini", 0.3),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o3-mini-2025-01-31", 0.8),
            1.0
        );
    }

    #[test]
    fn adjust_temperature_for_o4_models() {
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o4-mini", 0.7),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o4-mini-2025-04-16", 0.5),
            1.0
        );
    }

    #[test]
    fn adjust_temperature_for_gpt5_models() {
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5", 0.7),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5-2025-08-07", 0.5),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5-mini", 0.3),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5-mini-2025-08-07", 0.8),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5-nano", 0.6),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5-nano-2025-08-07", 0.4),
            1.0
        );
    }

    #[test]
    fn adjust_temperature_for_gpt5_chat_latest_models() {
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5.1-chat-latest", 0.7),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5.2-chat-latest", 0.5),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-5.3-chat-latest", 0.3),
            1.0
        );
    }

    #[test]
    fn adjust_temperature_preserves_for_standard_models() {
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-4o", 0.7),
            0.7
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-4-turbo", 0.5),
            0.5
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-3.5-turbo", 0.3),
            0.3
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-4", 1.0),
            1.0
        );
    }

    #[test]
    fn adjust_temperature_handles_edge_cases() {
        // Temperature 0.0 should be preserved for standard models
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-4o", 0.0),
            0.0
        );
        // Temperature 1.0 should be preserved for all models
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("o1", 1.0),
            1.0
        );
        assert_eq!(
            OpenAiModelProvider::adjust_temperature_for_model("gpt-4o", 1.0),
            1.0
        );
    }

    #[test]
    fn responses_request_propagates_max_tokens_when_set() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .max_tokens(Some(2048))
            .build();
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            None,
            "gpt-5",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert_eq!(
            json.get("max_output_tokens")
                .and_then(serde_json::Value::as_u64),
            Some(2048),
            "max_tokens configured on the provider must survive into max_output_tokens on the wire body"
        );
    }

    #[test]
    fn responses_request_omits_max_tokens_when_unset() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .build();
        assert!(
            provider.max_tokens.is_none(),
            "fresh provider must default max_tokens to None"
        );
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            None,
            "gpt-5",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert!(
            json.get("max_output_tokens").is_none()
                || json
                    .get("max_output_tokens")
                    .and_then(serde_json::Value::as_null)
                    .is_some(),
            "unset max_tokens must not surface as a wire-bound integer (skipped via skip_serializing_if)"
        );
    }

    #[test]
    fn responses_request_propagates_and_omits_sampling_params() {
        let provider = OpenAiResponsesModelProvider::builder("custom")
            .credential(None)
            .top_p(Some(0.9))
            .top_k(Some(50))
            .min_p(Some(0.05))
            .build();
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            None,
            "gpt-5",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert_eq!(json["top_p"], serde_json::json!(0.9));
        assert_eq!(json["top_k"], serde_json::json!(50));
        assert_eq!(json["min_p"], serde_json::json!(0.05));

        let unset_provider = OpenAiResponsesModelProvider::builder("custom")
            .credential(None)
            .build();
        let unset_req = unset_provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            None,
            "gpt-5",
            None,
            false,
        );
        let unset_json =
            serde_json::to_value(&unset_req).expect("ResponsesApiRequest must serialize");
        assert!(unset_json.get("top_p").is_none());
        assert!(unset_json.get("top_k").is_none());
        assert!(unset_json.get("min_p").is_none());
    }

    #[test]
    fn responses_request_propagates_reasoning_effort_when_set() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .reasoning_effort(Some("high".to_string()))
            .build();
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            None,
            "o3",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        let reasoning = json
            .get("reasoning")
            .expect("reasoning_effort must populate the `reasoning` object");
        assert_eq!(
            reasoning.get("effort").and_then(serde_json::Value::as_str),
            Some("high"),
            ".reasoning_effort(Some(\"high\")) must surface as reasoning.effort = \"high\" on the wire body"
        );
    }

    #[tokio::test]
    async fn responses_request_prefers_turn_reasoning_effort_for_reasoning_models() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .reasoning_effort(Some("low".to_string()))
            .build();
        let effort = |model: &'static str| {
            let req = provider.build_request(
                None,
                vec![serde_json::json!({"role": "user", "content": "hi"})],
                None,
                model,
                None,
                false,
            );
            serde_json::to_value(&req)
                .expect("ResponsesApiRequest must serialize")
                .pointer("/reasoning/effort")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };

        zeroclaw_api::REASONING_EFFORT_OVERRIDE
            .scope(Some("xhigh"), async {
                assert_eq!(effort("gpt-5.2").as_deref(), Some("xhigh"));
                assert_eq!(effort("o3").as_deref(), Some("high"));
                assert_eq!(
                    effort("gpt-4o").as_deref(),
                    Some("low"),
                    "non-reasoning models keep the configured effort"
                );
            })
            .await;
        assert_eq!(effort("o3").as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn custom_responses_turn_reasoning_omits_temperature() {
        let provider = OpenAiResponsesModelProvider::builder("custom")
            .reasoning_effort(Some("none".to_string()))
            .build();
        let request = |model: &str| {
            let mut req = provider.build_request(None, vec![], None, model, Some(0.4), false);
            provider.apply_profile_effort(&mut req, None, ReasoningCall::Turn);
            req
        };
        assert_eq!(request("gpt-5.1").temperature, Some(0.4));
        zeroclaw_api::REASONING_EFFORT_OVERRIDE
            .scope(Some("high"), async {
                let req = request("gpt-5.1");
                assert_eq!(req.reasoning.unwrap().effort, "high");
                assert_eq!(req.temperature, None);
                assert_eq!(request("gpt-4o").temperature, Some(0.4));
            })
            .await;
    }

    #[test]
    fn responses_request_omits_reasoning_when_unset() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .build();
        assert!(
            provider.reasoning_effort.is_none(),
            "fresh provider must default reasoning_effort to None"
        );
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            None,
            "gpt-5",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert!(
            json.get("reasoning").is_none()
                || json
                    .get("reasoning")
                    .and_then(serde_json::Value::as_null)
                    .is_some(),
            "unset reasoning_effort must not surface as a wire-bound object (skipped via skip_serializing_if)"
        );
    }

    #[test]
    fn responses_request_propagates_instructions_and_temperature_and_model() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .api_url("https://api.example.test/v1")
            .credential(None)
            .build();
        let req = provider.build_request(
            Some("You are a careful assistant.".to_string()),
            vec![serde_json::json!({"role": "user", "content": "summarize"})],
            None,
            "gpt-5-mini",
            Some(0.3),
            true,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert_eq!(
            json.get("model").and_then(serde_json::Value::as_str),
            Some("gpt-5-mini"),
            "model argument must reach the wire body verbatim"
        );
        assert_eq!(
            json.get("instructions").and_then(serde_json::Value::as_str),
            Some("You are a careful assistant."),
            "non-None instructions argument must reach the wire body"
        );
        assert_eq!(
            json.get("temperature").and_then(serde_json::Value::as_f64),
            Some(0.3),
            "temperature argument must reach the wire body as f64"
        );
        assert_eq!(
            json.get("stream").and_then(serde_json::Value::as_bool),
            Some(true),
            "stream argument must reach the wire body as bool"
        );
    }

    #[test]
    fn responses_request_propagates_tool_choice_and_parallel_when_tools_present() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .max_tokens(Some(1024))
            .build();
        let tools = Some(vec![ResponsesToolSpec {
            kind: "function".to_string(),
            name: "lookup_weather".to_string(),
            description: "Look up the weather for a city.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"],
            })
            .into(),
            strict: true,
        }]);
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "weather?"})],
            tools,
            "gpt-5",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert_eq!(
            json.get("tool_choice").and_then(serde_json::Value::as_str),
            Some("auto"),
            "with tools present, wire body must carry tool_choice = \"auto\""
        );
        assert_eq!(
            json.get("parallel_tool_calls")
                .and_then(serde_json::Value::as_bool),
            Some(true),
            "with tools present, wire body must carry parallel_tool_calls = true"
        );
        let wire_tools = json
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .expect("tools must be a JSON array on the wire body");
        assert_eq!(
            wire_tools.len(),
            1,
            "exactly one tool spec must reach the wire body"
        );
    }

    #[test]
    fn responses_request_omits_tool_choice_and_parallel_when_tools_absent() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .build();
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            None,
            "gpt-5",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert!(
            json.get("tool_choice").is_none()
                || json
                    .get("tool_choice")
                    .and_then(serde_json::Value::as_null)
                    .is_some(),
            "no tools → tool_choice must be omitted (skipped via skip_serializing_if)"
        );
        assert!(
            json.get("parallel_tool_calls").is_none()
                || json
                    .get("parallel_tool_calls")
                    .and_then(serde_json::Value::as_null)
                    .is_some(),
            "no tools → parallel_tool_calls must be omitted (skipped via skip_serializing_if)"
        );
    }

    #[test]
    fn responses_request_omits_tool_choice_and_parallel_when_tools_empty() {
        let provider = OpenAiResponsesModelProvider::builder("openai")
            .credential(None)
            .build();
        let req = provider.build_request(
            None,
            vec![serde_json::json!({"role": "user", "content": "hi"})],
            Some(Vec::new()),
            "gpt-5",
            None,
            false,
        );
        let json = serde_json::to_value(&req).expect("ResponsesApiRequest must serialize");
        assert!(
            json.get("tool_choice").is_none()
                || json
                    .get("tool_choice")
                    .and_then(serde_json::Value::as_null)
                    .is_some(),
            "empty tools list → tool_choice must be omitted (vLLM rejects tool_choice without non-empty tools)"
        );
        assert!(
            json.get("parallel_tool_calls").is_none()
                || json
                    .get("parallel_tool_calls")
                    .and_then(serde_json::Value::as_null)
                    .is_some(),
            "empty tools list → parallel_tool_calls must be omitted with tool_choice"
        );
        let wire_tools = json
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .expect("tools must be a JSON array on the wire body");
        assert!(
            wire_tools.is_empty(),
            "empty tools should remain an empty tools array; only tool_choice and parallel_tool_calls are suppressed"
        );
    }

    #[test]
    fn stream_idle_timeout_keeps_300s_floor_when_timeout_secs_is_lower() {
        assert_eq!(
            crate::stream_idle_timeout(120),
            crate::StreamIdleBound::Configurable(std::time::Duration::from_secs(300))
        );
        assert_eq!(
            crate::stream_idle_timeout(300),
            crate::StreamIdleBound::Configurable(std::time::Duration::from_secs(300))
        );
    }

    #[test]
    fn stream_idle_timeout_raises_bound_when_timeout_secs_exceeds_floor() {
        assert_eq!(
            crate::stream_idle_timeout(301),
            crate::StreamIdleBound::Configurable(std::time::Duration::from_secs(301))
        );
        assert_eq!(
            crate::stream_idle_timeout(3600),
            crate::StreamIdleBound::Configurable(std::time::Duration::from_secs(3600))
        );
    }

    #[tokio::test]
    async fn responses_sse_names_idle_bound_when_provider_stalls_before_headers() {
        // Accept the connection, then never write a byte: the read-idle bound
        // fires while the streaming client waits for response headers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalled Responses test server");
        let addr = listener
            .local_addr()
            .expect("stalled Responses test server address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            let (_socket, _) = listener
                .accept()
                .await
                .expect("accept stalled Responses test request");
            futures_util::future::pending::<()>().await;
        });
        let client = reqwest::Client::builder()
            .read_timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("build short-read-timeout Responses test client");
        let request = client
            .post(format!("http://{addr}/responses"))
            .header("Accept", "text/event-stream")
            .json(&serde_json::json!({}));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamResult<StreamEvent>>(16);

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_responses_sse(
                request,
                &tx,
                &Default::default(),
                false,
                crate::StreamIdleBound::Configurable(crate::STREAM_IDLE_TIMEOUT),
            ),
        )
        .await
        .expect("stalled Responses stream must hit the read-idle bound");

        let item = rx
            .recv()
            .await
            .expect("stalled Responses stream must yield an error");
        server.abort();
        let message = match item {
            Err(StreamError::ModelProvider(message)) => message,
            Err(other) => panic!("expected a model provider error, got {other:?}"),
            Ok(_) => panic!("expected an error from the stalled Responses stream"),
        };
        assert!(
            message.contains("no data from provider for 300s"),
            "idle message must name the bound that fired: {message}"
        );
        assert!(
            message.contains("stream idle timeout"),
            "idle message must name the idle timeout: {message}"
        );
        assert!(
            message.contains("raise timeout_secs above 300s"),
            "idle message must name the knob that raises the bound: {message}"
        );
    }

    #[tokio::test]
    async fn chat_completions_does_not_advertise_vision_while_responses_emits_input_image() {
        use axum::{Json, Router, extract::State, routing::post};
        use std::sync::{Arc, Mutex};

        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/chat/completions",
                post(
                    |State(log): State<Arc<Mutex<Vec<serde_json::Value>>>>,
                     Json(body): Json<serde_json::Value>| async move {
                        log.lock().unwrap().push(body);
                        Json(serde_json::json!({
                            "choices": [{"message": {"role": "assistant", "content": "ok"}}]
                        }))
                    },
                ),
            )
            .route(
                "/responses",
                post(
                    |State(log): State<Arc<Mutex<Vec<serde_json::Value>>>>,
                     Json(body): Json<serde_json::Value>| async move {
                        log.lock().unwrap().push(body);
                        Json(serde_json::json!({
                            "output": [{
                                "type": "message",
                                "content": [{"type": "output_text", "text": "ok"}]
                            }]
                        }))
                    },
                ),
            )
            .with_state(Arc::clone(&captured));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let _ = axum::serve(listener, app).await;
        });

        let user_msg = ChatMessage::user("describe [IMAGE:data:image/png;base64,QUJD]");

        // 1. Legacy Chat Completions provider: does NOT advertise vision and serializes content as string.
        let chat_provider = OpenAiModelProvider::builder("openai.chat")
            .credential(Some("sk-test"))
            .base_url(&format!("http://{addr}"))
            .build();
        assert!(!chat_provider.capabilities().vision);
        let _ = chat_provider
            .chat_with_history(std::slice::from_ref(&user_msg), "gpt-4o", None)
            .await
            .unwrap();

        // 2. Responses provider: advertises vision AND emits an `input_image` content part.
        let responses_provider = OpenAiResponsesModelProvider::builder("openai.responses")
            .credential(Some("sk-test"))
            .api_url(&format!("http://{addr}/responses"))
            .build();
        assert!(responses_provider.capabilities().vision);
        let req = crate::traits::ChatRequest {
            messages: std::slice::from_ref(&user_msg),
            tools: None,
            thinking: None,
            thinking_level: None,
        };
        let _ = responses_provider.chat(req, "gpt-4o", None).await.unwrap();

        server.abort();

        let payloads = captured.lock().unwrap();
        assert_eq!(payloads.len(), 2);

        // Chat Completions sends user content as a plain string (not image_url parts).
        let chat_user_content = &payloads[0]["messages"][0]["content"];
        assert!(
            chat_user_content.is_string(),
            "Chat Completions payload should remain string content: {chat_user_content}"
        );

        // Responses wire emits an `input_image` block carrying the data URI.
        let responses_content = payloads[1]["input"][0]["content"]
            .as_array()
            .expect("Responses input message content must be an array of parts");
        assert!(
            responses_content.iter().any(|part| {
                part.get("type").and_then(|v| v.as_str()) == Some("input_image")
                    && part.get("image_url").and_then(|v| v.as_str())
                        == Some("data:image/png;base64,QUJD")
            }),
            "Responses payload must include an input_image part: {responses_content:?}"
        );
    }

    #[tokio::test]
    async fn responses_provider_reuses_pooled_keepalive_connections() {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_srv = Arc::clone(&accepted);

        let server = zeroclaw_spawn::spawn!(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepted_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                zeroclaw_spawn::spawn!(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
                        if stream.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let provider = OpenAiResponsesModelProvider::builder("openai.responses.pool")
            .credential(Some("sk-test"))
            .api_url(&format!("http://{addr}/responses"))
            .build();
        let url = format!("http://{addr}/responses");

        // Retry across a few short trials so parallel `#[tokio::test]` runtimes
        // evicting the process-global cache entry cannot cause flakiness under
        // plain `cargo test`; a per-call client can never complete 3 requests
        // on <= 1 accepted TCP connection.
        let mut streaming_reused = false;
        for _ in 0..8 {
            accepted.store(0, std::sync::atomic::Ordering::SeqCst);
            for _ in 0..3 {
                let body = provider
                    .streaming_client()
                    .0
                    .get(&url)
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert_eq!(body, "ok");
            }
            if accepted.load(std::sync::atomic::Ordering::SeqCst) <= 1 {
                streaming_reused = true;
                break;
            }
        }
        assert!(
            streaming_reused,
            "consecutive streaming_client() calls must reuse a pooled TCP connection"
        );

        let mut http_reused = false;
        for _ in 0..8 {
            accepted.store(0, std::sync::atomic::Ordering::SeqCst);
            for _ in 0..3 {
                let body = provider
                    .http_client()
                    .get(&url)
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert_eq!(body, "ok");
            }
            if accepted.load(std::sync::atomic::Ordering::SeqCst) <= 1 {
                http_reused = true;
                break;
            }
        }
        server.abort();
        assert!(
            http_reused,
            "consecutive http_client() calls must reuse a pooled TCP connection"
        );
    }
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;
    use crate::bounded::tests as fixture;

    #[tokio::test]
    async fn chat_completions_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::CHAT_OK),
            fixture::Reply::json(200, fixture::CHAT_OK),
        ])
        .await;
        let provider = OpenAiModelProvider::builder("fixture")
            .credential(Some("fixture-key"))
            .build();
        fixture::assert_two_requests(&provider, &server).await;
    }

    #[tokio::test]
    async fn responses_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::RESPONSES_OK),
            fixture::Reply::json(200, fixture::RESPONSES_OK),
        ])
        .await;
        let provider = OpenAiResponsesModelProvider::builder("fixture")
            .credential(Some("fixture-key"))
            .build();
        fixture::assert_two_requests(&provider, &server).await;
    }
}

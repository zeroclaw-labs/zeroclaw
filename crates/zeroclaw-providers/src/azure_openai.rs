use crate::multimodal;
use crate::traits::{
    ChatMessage, ChatRequest as ProviderChatRequest, ChatResponse as ProviderChatResponse,
    ModelProvider, ProviderCapabilities, TokenUsage, ToolCall as ProviderToolCall, ToolsPayload,
};
use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use zeroclaw_api::model_provider::BASELINE_TIMEOUT_SECS;
use zeroclaw_api::tool::ToolSpec;
use zeroclaw_api::turn_stop::{self, TurnStop, TurnStopCode};
use zeroclaw_config::schema::AzureOpenAiAuthMethod;

mod identity;

const DEFAULT_API_VERSION: &str = "2024-08-01-preview";
// Azure added max_completion_tokens in the 2024-09-01-preview API.
const COMPLETION_TOKEN_LIMIT_API_VERSION: &str = "2024-09-01";

enum Auth {
    ApiKey(Option<String>),
    Identity(identity::TokenCache),
}

// Scope a loopback endpoint to one provider construction.
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_BASE_URL: String; }

pub struct AzureOpenAiModelProvider {
    /// `[providers.models.azure.<alias>]` config-key alias.
    alias: String,
    auth: Auth,
    api_version: String,
    base_url: String,
    /// Operator-configured reasoning effort (minimal/low/medium/high).
    /// Sent only to models that accept it (GPT-5.x / o-series).
    reasoning_effort: Option<String>,
    max_tokens: Option<u32>,
    timeout_secs: u64,
}

#[derive(Debug, Serialize)]
struct ChatRequest {
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(flatten)]
    completion_limit: Option<CompletionLimit>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum CompletionLimit {
    MaxTokens(u32),
    MaxCompletionTokens(u32),
}

#[derive(Debug, Serialize)]
struct Message {
    role: String,
    content: MessageContent,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Parts(Vec<MessagePart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum MessagePart {
    Text { text: String },
    ImageUrl { image_url: ImageUrlPart },
}

#[derive(Debug, Serialize)]
struct ImageUrlPart {
    url: String,
}

impl MessageContent {
    fn user(content: &str) -> Self {
        // Keep prompt-mode tool results in the same text form as native results.
        if !content.contains(multimodal::IMAGE_MARKER_PREFIX)
            || zeroclaw_api::tool_carrier::is_tool_result_carrier("user", content)
        {
            return Self::Text(content.to_string());
        }

        let (text, mut image_refs) = multimodal::parse_user_message_image_refs(content);
        // Only lift inline image data. Loading files and fetching URLs belong
        // to the shared multimodal preparation step.
        image_refs.retain(|url| {
            multimodal::split_base64_image_data_uri(url, multimodal::MAX_IMAGE_MARKER_BYTES).is_ok()
        });
        if image_refs.is_empty() {
            return Self::Text(content.to_string());
        }

        let mut parts = Vec::with_capacity(image_refs.len() + 1);
        if !text.is_empty() {
            parts.push(MessagePart::Text { text });
        }
        parts.extend(image_refs.into_iter().map(|url| MessagePart::ImageUrl {
            image_url: ImageUrlPart { url },
        }));
        Self::Parts(parts)
    }
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

impl crate::dispatch::accounting::ObserveRejectedStringWire for ChatResponse {
    fn observe_rejected_usage(wire: &serde_json::Value) {
        crate::dispatch::accounting::observe_raw_string_usage(wire.get("usage"), false);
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
    messages: Vec<NativeMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<NativeToolSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(flatten)]
    completion_limit: Option<CompletionLimit>,
}

#[derive(Debug, Serialize)]
struct NativeMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<MessageContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<NativeToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct NativeToolSpec {
    #[serde(rename = "type")]
    kind: String,
    function: NativeToolFunctionSpec,
}

#[derive(Debug, Serialize, Deserialize)]
struct NativeToolFunctionSpec {
    name: String,
    description: String,
    /// `Arc`-shared with the tool registry's stored schema — serialized
    /// transparently, never deep-cloned per request
    parameters: std::sync::Arc<serde_json::Value>,
}

fn parse_native_tool_spec(value: serde_json::Value) -> anyhow::Result<NativeToolSpec> {
    let spec: NativeToolSpec = serde_json::from_value(value).map_err(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "azure_openai: invalid tool spec"
        );
        anyhow::Error::msg(format!("Invalid Azure OpenAI tool specification: {e}"))
    })?;

    if spec.kind != "function" {
        anyhow::bail!(
            "Invalid Azure OpenAI tool specification: unsupported tool type '{}', expected 'function'",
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
    /// A wrong-shaped value degrades to `None` instead of failing the whole
    /// response, since these fields used to be ignored.
    #[serde(default, deserialize_with = "deserialize_lenient")]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default, deserialize_with = "deserialize_lenient")]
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

fn deserialize_lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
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

/// Typed builder for [`AzureOpenAiModelProvider`].
///
/// `alias` is the only positional argument. `resource_name` and
/// `deployment_name` — the two halves of Azure's deployment URL — are
/// set via labelled chain methods and are both required at
/// [`Self::build`] time. Credential, API-version override, and
/// reasoning effort and the output cap are optional.
#[must_use]
pub struct AzureOpenAiBuilder {
    alias: String,
    resource_name: Option<String>,
    deployment_name: Option<String>,
    auth: Auth,
    api_version: Option<String>,
    reasoning_effort: Option<String>,
    max_tokens: Option<u32>,
    timeout_secs: Option<u64>,
}

impl AzureOpenAiBuilder {
    /// The `<resource>` half of Azure's deployment URL
    /// `https://<resource>.openai.azure.com/…`. Required.
    pub fn resource_name(mut self, resource: &str) -> Self {
        self.resource_name = Some(resource.to_string());
        self
    }

    /// The `<deployment>` half of Azure's deployment URL
    /// `…/openai/deployments/<deployment>`. Required.
    pub fn deployment_name(mut self, deployment: &str) -> Self {
        self.deployment_name = Some(deployment.to_string());
        self
    }

    /// Explicit API key. Empty / whitespace-only values are treated as
    /// "no credential" (matching the trimming behaviour of the original
    /// positional constructor).
    pub fn credential(mut self, credential: Option<&str>) -> Self {
        self.auth = Auth::ApiKey(
            credential
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
        );
        self
    }

    pub(crate) fn identity_auth(
        mut self,
        method: AzureOpenAiAuthMethod,
        managed_client_id: Option<&str>,
    ) -> Self {
        if let Some(source) = identity::Identity::for_alias(method, managed_client_id) {
            self.auth = Auth::Identity(identity::TokenCache::new(Box::new(source)));
        }
        self
    }

    /// Override the Azure OpenAI `api-version` query string. Defaults to
    /// `DEFAULT_API_VERSION` when unset.
    pub fn api_version(mut self, version: Option<&str>) -> Self {
        self.api_version = version.map(str::to_string);
        self
    }

    /// Reasoning effort passed through for GPT-5 / o-series routing.
    pub fn reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Optional cap on generated tokens for this deployment.
    pub fn max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Override the HTTP request timeout with a positive number of seconds.
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        if secs > 0 {
            self.timeout_secs = Some(secs);
        }
        self
    }

    /// # Panics
    /// Panics if [`Self::resource_name`] or [`Self::deployment_name`]
    /// was not called — Azure needs both to construct the deployment
    /// URL and there is no sensible default for either.
    pub fn build(self) -> AzureOpenAiModelProvider {
        let resource_name = self
            .resource_name
            .expect("AzureOpenAiBuilder: resource_name() is required");
        let deployment_name = self
            .deployment_name
            .expect("AzureOpenAiBuilder: deployment_name() is required");
        let version = self
            .api_version
            .unwrap_or_else(|| DEFAULT_API_VERSION.to_string());
        let base_url = format!(
            "https://{}.openai.azure.com/openai/deployments/{}",
            resource_name, deployment_name
        );
        #[cfg(test)]
        let base_url = TEST_BASE_URL.try_with(Clone::clone).unwrap_or(base_url);
        AzureOpenAiModelProvider {
            alias: self.alias,
            auth: self.auth,
            api_version: version,
            base_url,
            reasoning_effort: self.reasoning_effort,
            max_tokens: self.max_tokens,
            timeout_secs: self.timeout_secs.unwrap_or(BASELINE_TIMEOUT_SECS),
        }
    }
}

impl AzureOpenAiModelProvider {
    /// Entry point. Only `alias` is taken positionally; every other
    /// field (including the two required deployment identifiers) is set
    /// via a labelled chain method on the returned [`AzureOpenAiBuilder`].
    pub fn builder(alias: &str) -> AzureOpenAiBuilder {
        AzureOpenAiBuilder {
            alias: alias.to_string(),
            resource_name: None,
            deployment_name: None,
            auth: Auth::ApiKey(None),
            api_version: None,
            reasoning_effort: None,
            max_tokens: None,
            timeout_secs: None,
        }
    }
    fn chat_completions_url(&self) -> String {
        format!(
            "{}/chat/completions?api-version={}",
            self.base_url, self.api_version
        )
    }

    fn completion_limit(&self) -> Option<CompletionLimit> {
        let cap = self.max_tokens?;
        // Azure API versions use ISO dates with an optional preview suffix.
        let version = self.api_version.trim_end_matches("-preview");
        Some(if version < COMPLETION_TOKEN_LIMIT_API_VERSION {
            CompletionLimit::MaxTokens(cap)
        } else {
            CompletionLimit::MaxCompletionTokens(cap)
        })
    }

    /// The `reasoning_effort` to send for `model`: this turn's effort fitted
    /// to the model, else the configured one, and only when the model
    /// accepts it (GPT-5.x / o-series). Mirrors the compatible provider's
    /// `reasoning_effort_for_model` so Azure parity is maintained.
    fn reasoning_effort_for_model(
        &self,
        model: &str,
        turn_effort: Option<&'static str>,
    ) -> Option<String> {
        if !super::is_openai_reasoning_model(model) {
            return None;
        }
        turn_effort
            .map(|effort| super::turn_reasoning_effort_for_model(model, effort).to_string())
            .or_else(|| self.reasoning_effort.clone())
    }

    async fn send_native_chat_request(
        &self,
        mut headers: HeaderMap,
        request: &mut NativeChatRequest,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<reqwest::Response> {
        let tools_count = request.tools.as_ref().map_or(0, Vec::len);
        let mut auth_retried = false;
        let mut previous_error = None;
        loop {
            let client = match budget {
                Some(_) => crate::bounded::timeout_client(
                    "model_provider.azure_openai",
                    self.timeout_secs,
                )?,
                None => self.http_client()?,
            };
            let request_builder = client
                .post(self.chat_completions_url())
                .headers(headers.clone())
                .json(request);
            let response =
                crate::bounded::send(request_builder, budget, previous_error.take()).await?;
            if response.status().is_success() {
                return Ok(response);
            }

            let status = response.status();
            if !auth_retried && self.invalidate_rejected_auth(status, &headers) {
                let error =
                    Self::identity_http_error(status, response.error_for_status_ref().err(), "");
                if let Some(budget) = budget
                    && budget.ensure_available().is_err()
                {
                    return Err(crate::bounded::exhausted(error));
                }
                auth_retried = true;
                previous_error = Some(error);
                headers = self.auth_headers().await?;
                continue;
            }
            let http_error = response.error_for_status_ref().err();
            let body = response.text().await.unwrap_or_else(|_| {
                "<failed to read Azure OpenAI error response body>".to_string()
            });
            // Retry unless the request already states exactly "none": an
            // absent reasoning_effort defaults to a non-none effort
            // server-side, so it is rejected exactly like "high" and must
            // still be repaired. The comparison is case-sensitive so a
            // differently-spelled "NONE" is normalized to the canonical value
            // a case-sensitive endpoint accepts instead of being treated as
            // already repaired. Setting Some("none") is the fixed point that
            // bounds this loop to one extra request.
            if tools_count > 0
                && request.reasoning_effort.as_deref() != Some("none")
                && super::rejects_tools_with_reasoning_effort(status, &body)
            {
                previous_error = Some(match &self.auth {
                    Auth::ApiKey(_) => super::api_error_from_parts("Azure OpenAI", status, &body),
                    Auth::Identity(_) => Self::identity_http_error(status, http_error, &body),
                });
                request.reasoning_effort = Some("none".to_string());
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Retry)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "alias": &self.alias,
                            "request_api": "chat_completions",
                            "tools_count": tools_count,
                            "reasoning_effort_overridden": true,
                            "reasoning_effort_fallback": "none",
                            "reasoning_effort_override_reason": "endpoint_rejected_tools_with_reasoning",
                            "status": status.as_u16(),
                        })),
                    "azure_openai: retrying with reasoning effort disabled after endpoint capability rejection"
                );
                continue;
            }

            return Err(match &self.auth {
                Auth::ApiKey(_) => super::api_error_from_parts("Azure OpenAI", status, &body),
                Auth::Identity(_) => Self::identity_http_error(status, http_error, &body),
            });
        }
    }

    fn convert_tools(tools: Option<&[ToolSpec]>) -> Option<Vec<NativeToolSpec>> {
        tools.map(|items| {
            items
                .iter()
                .map(|tool| NativeToolSpec {
                    kind: "function".to_string(),
                    function: NativeToolFunctionSpec {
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
                    let content = crate::request_payload::non_empty_string_field(&value, "content")
                        .map(MessageContent::Text);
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
                        .map(|text| MessageContent::Text(text.to_string()));
                    return NativeMessage {
                        role: "tool".to_string(),
                        content,
                        tool_call_id,
                        tool_calls: None,
                        reasoning_content: None,
                    };
                }

                let content = if m.role == "user" {
                    MessageContent::user(&m.content)
                } else {
                    MessageContent::Text(m.content.clone())
                };
                NativeMessage {
                    role: m.role.clone(),
                    content: Some(content),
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

    async fn auth_headers(&self) -> anyhow::Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        match &self.auth {
            Auth::ApiKey(Some(credential)) => {
                let mut value = HeaderValue::from_str(credential)
                    .map_err(|_| anyhow::Error::msg("Invalid Azure OpenAI API key header"))?;
                value.set_sensitive(true);
                headers.insert("api-key", value);
            }
            Auth::ApiKey(None) => anyhow::bail!(
                "Azure OpenAI API key not set. Configure api_key on the Azure provider alias."
            ),
            Auth::Identity(cache) => {
                headers.insert(AUTHORIZATION, cache.header(&self.alias).await?);
            }
        }
        Ok(headers)
    }

    fn identity_http_error(
        status: reqwest::StatusCode,
        http_error: Option<reqwest::Error>,
        body: &str,
    ) -> anyhow::Error {
        let message =
            super::api_error_from_parts("Azure OpenAI", status, "Azure declined the request");
        let error = match http_error {
            Some(error) => anyhow::Error::new(error.without_url()).context(message),
            None => crate::reliable::ProviderHttpError::new(status, message.to_string()).into(),
        };
        if status == reqwest::StatusCode::BAD_REQUEST
            && serde_json::from_str::<serde_json::Value>(body).is_ok_and(|value| {
                value
                    .pointer("/error/code")
                    .and_then(serde_json::Value::as_str)
                    == Some("context_length_exceeded")
            })
        {
            return turn_stop::tag(
                error,
                TurnStop::recoverable(
                    TurnStopCode::ContextOverflow,
                    "Azure OpenAI context overflow",
                ),
            );
        }
        error
    }

    fn http_client(&self) -> anyhow::Result<reqwest::Client> {
        let service = "model_provider.azure_openai";
        if matches!(&self.auth, Auth::ApiKey(_)) {
            return Ok(
                zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
                    service,
                    self.timeout_secs,
                    10,
                ),
            );
        }
        zeroclaw_config::schema::try_build_runtime_proxy_client_without_redirects(
            service,
            self.timeout_secs,
            10,
        )
    }

    /// Azure can revoke a token before it expires. On a 401, drop the rejected
    /// token so that an allowed retry or later generation can acquire a fresh one.
    fn invalidate_rejected_auth(&self, status: reqwest::StatusCode, headers: &HeaderMap) -> bool {
        let Auth::Identity(cache) = &self.auth else {
            return false;
        };
        if status != reqwest::StatusCode::UNAUTHORIZED {
            return false;
        }
        if let Some(rejected) = headers.get(AUTHORIZATION) {
            cache.invalidate(rejected);
        }
        true
    }
}

impl AzureOpenAiModelProvider {
    async fn chat_inner(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ProviderChatResponse> {
        if let Some(budget) = budget {
            budget.ensure_available()?;
        }
        let headers = self.auth_headers().await?;

        let tools = Self::convert_tools(request.tools);
        let mut native_request = NativeChatRequest {
            messages: Self::convert_messages(request.messages),
            temperature,
            // Omit tool_choice when the tool list is empty — Azure (and
            // spec-compliant validators) reject tool_choice without a
            // non-empty tools field (HTTP 400).
            tool_choice: tools
                .as_ref()
                .and_then(|t| (!t.is_empty()).then(|| "auto".to_string())),
            tools,
            reasoning_effort: self
                .reasoning_effort_for_model(model, zeroclaw_api::reasoning_effort_override()),
            completion_limit: self.completion_limit(),
        };

        let response = self
            .send_native_chat_request(headers, &mut native_request, budget)
            .await?;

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
                    "azure_openai: empty choices in response"
                );
                anyhow::Error::msg("No response from Azure OpenAI")
            })?;
        let mut result = Self::parse_native_response(message);
        result.usage = usage;
        Ok(result)
    }
}

#[async_trait]
impl ModelProvider for AzureOpenAiModelProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            prompt_caching: false,
            extended_thinking: false,
        }
    }

    fn convert_tools(&self, tools: &[ToolSpec]) -> ToolsPayload {
        ToolsPayload::OpenAI {
            tools: tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        }
                    })
                })
                .collect(),
        }
    }

    fn supports_native_tools(&self) -> bool {
        true
    }

    fn supports_vision(&self) -> bool {
        true
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let headers = self.auth_headers().await?;

        let mut messages = Vec::new();

        if let Some(sys) = system_prompt {
            messages.push(Message {
                role: "system".to_string(),
                content: MessageContent::Text(sys.to_string()),
            });
        }

        messages.push(Message {
            role: "user".to_string(),
            content: MessageContent::user(message),
        });

        let request = ChatRequest {
            messages,
            temperature,
            reasoning_effort: self
                .reasoning_effort_for_model(model, zeroclaw_api::reasoning_effort_override()),
            completion_limit: self.completion_limit(),
        };

        let client = self.http_client()?;
        let send = |headers: HeaderMap| {
            client
                .post(self.chat_completions_url())
                .headers(headers)
                .json(&request)
                .send()
        };
        let mut response = send(headers.clone()).await?;
        if self.invalidate_rejected_auth(response.status(), &headers) {
            response = send(self.auth_headers().await?).await?;
        }

        if !response.status().is_success() {
            return Err(match &self.auth {
                Auth::ApiKey(_) => {
                    super::string_wire_api_error::<ChatResponse>("Azure OpenAI", response).await
                }
                Auth::Identity(_) => {
                    let status = response.status();
                    let http_error = response.error_for_status_ref().err();
                    let body = match response.text().await {
                        Ok(body) => {
                            crate::dispatch::accounting::observe_completed_string_wire_rejection::<
                                ChatResponse,
                            >(body.as_bytes());
                            body
                        }
                        Err(_) => "<failed to read Azure OpenAI error response body>".to_string(),
                    };
                    Self::identity_http_error(status, http_error, &body)
                }
            });
        }

        let crate::dispatch::accounting::StringWireResponse(chat_response) = response
            .json::<crate::dispatch::accounting::StringWireResponse<ChatResponse>>()
            .await?;
        crate::dispatch::accounting::observe_raw_string_usage(chat_response.usage.as_ref(), false);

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
                    "azure_openai: empty choices in response"
                );
                anyhow::Error::msg("No response from Azure OpenAI")
            })
    }

    async fn chat(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ProviderChatResponse> {
        self.chat_inner(request, model, temperature, None).await
    }

    async fn chat_with_attempt_budget(
        &self,
        request: crate::traits::ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        _policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: &zeroclaw_api::model_provider::GenerationAttemptBudget,
    ) -> anyhow::Result<crate::traits::ChatResponse> {
        self.chat_inner(request, model, temperature, Some(budget))
            .await
    }

    async fn chat_with_tools(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ProviderChatResponse> {
        let headers = self.auth_headers().await?;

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

        let mut native_request = NativeChatRequest {
            messages: Self::convert_messages(messages),
            temperature,
            // See above: omit tool_choice when the tool list is empty.
            tool_choice: native_tools
                .as_ref()
                .and_then(|t| (!t.is_empty()).then(|| "auto".to_string())),
            tools: native_tools,
            reasoning_effort: self
                .reasoning_effort_for_model(model, zeroclaw_api::reasoning_effort_override()),
            completion_limit: self.completion_limit(),
        };

        let response = self
            .send_native_chat_request(headers, &mut native_request, None)
            .await?;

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
                    "azure_openai: empty choices in response"
                );
                anyhow::Error::msg("No response from Azure OpenAI")
            })?;
        let mut result = Self::parse_native_response(message);
        result.usage = usage;
        Ok(result)
    }

    async fn warmup(&self) -> anyhow::Result<()> {
        // Azure OpenAI does not have a lightweight models endpoint,
        // so warmup is a no-op to avoid unnecessary API calls.
        Ok(())
    }
}

impl ::zeroclaw_api::attribution::Attributable for AzureOpenAiModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Azure,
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

    #[tokio::test]
    async fn managed_identity_alias_authenticates_chat_through_factory() -> anyhow::Result<()> {
        use serde_json::json;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Keep the App Service environment isolated from parallel provider tests.
        if std::env::var_os("ZEROCLAW_TEST_AZURE_CHAT_PORT").is_none() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/token"))
                .and(header("X-IDENTITY-HEADER", "test-header"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "synthetic-chat-token",
                    "expires_on": (chrono::Utc::now().timestamp() + 3600).to_string(),
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path(
                    "/openai/deployments/example-deployment/chat/completions",
                ))
                .and(header("Authorization", "Bearer synthetic-chat-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{"message": {"content": "hello from Azure"}}]
                })))
                .expect(1)
                .mount(&server)
                .await;

            const TEST_NAME: &str =
                "azure_openai::tests::managed_identity_alias_authenticates_chat_through_factory";
            let status = tokio::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env("IDENTITY_ENDPOINT", format!("{}/token", server.uri()))
                .env("IDENTITY_HEADER", "test-header")
                .env(
                    "ZEROCLAW_TEST_AZURE_CHAT_PORT",
                    server.address().port().to_string(),
                )
                .env("NO_PROXY", "127.0.0.1")
                .status()
                .await?;
            assert!(
                status.success(),
                "Azure identity subprocess failed: {status}"
            );
            return Ok(());
        }

        let config = toml::from_str(
            r#"
[providers.models.azure.example]
model = "gpt-4o"
resource = "example-resource"
deployment = "example-deployment"
auth_method = "managed_identity"
"#,
        )?;
        let port = std::env::var("ZEROCLAW_TEST_AZURE_CHAT_PORT")?.parse::<u16>()?;
        let base_url = format!("http://127.0.0.1:{port}/openai/deployments/example-deployment");
        let provider = TEST_BASE_URL.sync_scope(base_url, || {
            crate::create_model_provider_for_alias(
                &config,
                "azure",
                "example",
                None,
                &crate::ModelProviderRuntimeOptions::default(),
            )
        })?;
        let response = provider
            .chat_with_system(None, "hello", "gpt-4o", None)
            .await?;
        assert_eq!(response, "hello from Azure");
        Ok(())
    }

    #[tokio::test]
    async fn sends_inline_user_images_and_preserves_tool_result_text() -> anyhow::Result<()> {
        use axum::{Json, Router, routing::post};
        use serde_json::{Value, json};
        use zeroclaw_api::media::{MarkerKind, RenderedMarker};

        const IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("test-key"))
            .build();
        provider.base_url = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/chat/completions",
            post(|Json(body): Json<Value>| async move {
                Json(json!({"choices": [{"message": {"content": body.to_string()}}]}))
            }),
        );
        let server = zeroclaw_spawn::spawn!(async move { axum::serve(listener, app).await });
        let _server_guard = scopeguard::guard(server, |server| server.abort());

        let caption = format!("Describe this image.\n\n[IMAGE:{IMAGE}]");
        let system = "Be concise.";
        let direct = provider
            .chat_with_system(Some(system), &caption, "gpt-4o", None)
            .await?;
        let direct: Value = serde_json::from_str(&direct)?;
        let expected_parts = json!([
            {"type": "text", "text": "Describe this image."},
            {"type": "image_url", "image_url": {"url": IMAGE}}
        ]);
        assert_eq!(direct["messages"][0]["content"], system);
        assert_eq!(direct["messages"][1]["content"], expected_parts);

        let raw_markers =
            "[IMAGE:https://example.invalid/image.png] [IMAGE:data:image/png;base64,A]";
        let text = provider
            .chat_with_system(None, raw_markers, "gpt-4o", None)
            .await?;
        let text: Value = serde_json::from_str(&text)?;
        assert_eq!(text["messages"][0]["content"], raw_markers);

        let tool_text = format!("Marker from tool output: [IMAGE:{IMAGE}]");
        let prompt_tool = zeroclaw_api::tool_carrier::render_prompt_tool_carrier(
            &tool_text,
            &[RenderedMarker {
                target: IMAGE.to_string(),
                kind: MarkerKind::Image,
            }],
        );
        let messages = [
            ChatMessage::user(caption),
            ChatMessage::assistant(
                json!({"tool_calls": [{"id": "call_fixture", "name": "fixture", "arguments": "{}"}]})
                    .to_string(),
            ),
            ChatMessage {
                role: "tool".to_string(),
                content: json!({"tool_call_id": "call_fixture", "content": tool_text}).to_string(),
            },
            ChatMessage::user(&prompt_tool),
        ];
        let tools = [ToolSpec::new(
            "fixture",
            "Synthetic fixture",
            json!({"type": "object", "properties": {}}),
        )];
        let structured = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: Some(&tools),
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-4o",
                None,
            )
            .await?;
        let ToolsPayload::OpenAI { tools } = ModelProvider::convert_tools(&provider, &tools) else {
            anyhow::bail!("expected native Azure tool definitions");
        };
        let tools_chat = provider
            .chat_with_tools(&messages, &tools, "gpt-4o", None)
            .await?;
        for response in [structured, tools_chat] {
            let body: Value = serde_json::from_str(&response.text.unwrap())?;
            assert_eq!(body["messages"][0]["content"], expected_parts);
            assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_fixture");
            assert_eq!(body["messages"][2]["tool_call_id"], "call_fixture");
            assert_eq!(body["messages"][2]["content"], tool_text);
            assert_eq!(body["messages"][3]["content"], prompt_tool);
            assert_eq!(body["tools"][0]["function"]["name"], "fixture");
        }
        Ok(())
    }

    #[test]
    fn url_construction_default_version() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("my-resource")
            .deployment_name("gpt-4o")
            .credential(Some("test-key"))
            .build();
        assert_eq!(
            p.chat_completions_url(),
            "https://my-resource.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-08-01-preview"
        );
    }

    #[test]
    fn url_construction_custom_version() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("my-resource")
            .deployment_name("gpt-4o")
            .credential(Some("test-key"))
            .api_version(Some("2024-06-01"))
            .build();
        assert_eq!(
            p.chat_completions_url(),
            "https://my-resource.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-06-01"
        );
    }

    #[test]
    fn url_construction_preserves_resource_and_deployment() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("contoso-ai")
            .deployment_name("my-gpt35-deployment")
            .credential(Some("key"))
            .build();
        let url = p.chat_completions_url();
        assert!(url.contains("contoso-ai.openai.azure.com"));
        assert!(url.contains("/deployments/my-gpt35-deployment/"));
        assert!(url.contains("api-version=2024-08-01-preview"));
    }

    #[test]
    fn creates_with_credential() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("azure-test-credential"))
            .build();
        assert!(matches!(
            p.auth,
            Auth::ApiKey(Some(key)) if key == "azure-test-credential"
        ));
        assert_eq!(
            p.base_url,
            "https://resource.openai.azure.com/openai/deployments/deployment"
        );
        assert_eq!(p.api_version, DEFAULT_API_VERSION);
    }

    #[test]
    fn creates_without_credential() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .build();
        assert!(matches!(p.auth, Auth::ApiKey(None)));
    }

    #[test]
    fn reasoning_effort_for_model_keeps_configured_effort_for_eligible_models() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .reasoning_effort(Some("high".to_string()))
            .build();

        assert_eq!(
            p.reasoning_effort_for_model("gpt-5", None),
            Some("high".to_string()),
            "eligible models keep the operator-selected effort"
        );
        assert_eq!(
            p.reasoning_effort_for_model("gpt-5-chat-latest", None),
            None,
            "ineligible router models still omit reasoning_effort"
        );
    }

    #[test]
    fn reasoning_effort_for_model_prefers_turn_effort() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .reasoning_effort(Some("low".to_string()))
            .build();

        assert_eq!(
            p.reasoning_effort_for_model("gpt-5", Some("high")),
            Some("high".to_string())
        );
        assert_eq!(
            p.reasoning_effort_for_model("o4-mini", Some("xhigh")),
            Some("high".to_string())
        );
        assert_eq!(
            p.reasoning_effort_for_model("gpt-5-chat-latest", Some("high")),
            None
        );
    }

    #[tokio::test]
    async fn goal_azure_string_malformed_usage_keeps_text_and_valid_sibling() {
        use axum::{Json, Router, routing::post};
        use std::sync::Arc;
        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                Json(serde_json::json!({"choices":[{"message":{"content":"ok"}}],
                "usage":{"prompt_tokens":8,"completion_tokens":-1}}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .build();
        provider.base_url = format!("http://{addr}");
        let dispatch = crate::dispatch::ProviderDispatch::new(Arc::new(provider));
        let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
        assert_eq!(
            scope
                .scope(dispatch.chat_with_system(None, "hello", "model", None))
                .await
                .unwrap(),
            "ok"
        );
        let report = scope.take();
        server.abort();
        assert!(
            matches!(report.attempts()[0].outcome(), crate::dispatch::AttemptUsageOutcome::Invalid {
            reason: crate::dispatch::InvalidUsageReason::MalformedUsage, observed
        } if observed.input_tokens == Some(8) && observed.output_tokens.is_none())
        );
    }

    #[tokio::test]
    async fn goal_azure_string_null_usage_matches_optional_fields() {
        use axum::{Json, Router, routing::post};
        use std::{
            collections::VecDeque,
            sync::{Arc, Mutex},
        };

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let cases = VecDeque::from(vec![
            serde_json::json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":null}),
            serde_json::json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":null}}),
            serde_json::json!({"prompt_tokens":null,"completion_tokens":3}),
            serde_json::json!({"prompt_tokens":null,"completion_tokens":null}),
            serde_json::json!({"prompt_tokens":8,"completion_tokens":null}),
            serde_json::json!({"prompt_tokens":0,"completion_tokens":0}),
            serde_json::json!({}),
        ]);
        let cases = Arc::new(Mutex::new(cases));
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let cases = Arc::clone(&cases);
                async move {
                    let usage = cases.lock().unwrap().pop_front().unwrap();
                    Json(
                        serde_json::json!({"choices":[{"message":{"content":"ok"}}],"usage":usage}),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let _server = scopeguard::guard(server, |server| server.abort());
        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .build();
        provider.base_url = format!("http://{addr}");
        let dispatch = crate::dispatch::ProviderDispatch::new(Arc::new(provider));
        for case in 0..7 {
            let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
            assert_eq!(
                scope
                    .scope(dispatch.chat_with_system(None, "hello", "model", None))
                    .await
                    .unwrap(),
                "ok"
            );
            let report = scope.take();
            assert_eq!(report.attempts().len(), 1);
            let outcome = report.attempts()[0].outcome();
            assert!(
                match case {
                    0 | 1 =>
                        matches!(outcome, crate::dispatch::AttemptUsageOutcome::Complete(usage)
                    if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
                        && usage.cached_input_tokens.is_none()),
                    2 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Invalid {
                    reason: crate::dispatch::InvalidUsageReason::MissingInput, observed
                } if observed.output_tokens == Some(3)),
                    3 | 6 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Missing),
                    4 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Invalid {
                    reason: crate::dispatch::InvalidUsageReason::MissingOutput, observed
                } if observed.input_tokens == Some(8)),
                    5 => matches!(outcome, crate::dispatch::AttemptUsageOutcome::Complete(usage)
                    if usage.input_tokens == Some(0) && usage.output_tokens == Some(0)),
                    _ => false,
                },
                "case {case}: {outcome:?}"
            );
        }
    }

    #[tokio::test]
    async fn goal_string_usage_preserves_azure_request_and_text() {
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};
        let captured = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&captured);
        let app = Router::new().route("/chat/completions", post(move |Json(body): Json<serde_json::Value>| {
            let capture = Arc::clone(&capture);
            async move {
                let choices = if body["messages"][1]["content"] == "malformed" {
                    serde_json::Value::Null
                } else {
                    serde_json::json!([{"message":{"content":"ok"}}])
                };
                *capture.lock().unwrap() = Some(body);
                Json(serde_json::json!({"choices":choices,"usage":{"prompt_tokens":8,"completion_tokens":3}}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .reasoning_effort(Some("high".to_string()))
            .build();
        provider.base_url = format!("http://{addr}");
        let dispatch = crate::dispatch::ProviderDispatch::new(Arc::new(provider));
        let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
        let text = scope
            .scope(dispatch.chat_with_system(Some("system"), "hello", "gpt-5", None))
            .await
            .unwrap();
        let report = scope.take();
        assert_eq!(text, "ok");
        assert!(
            matches!(report.attempts()[0].outcome(), crate::dispatch::AttemptUsageOutcome::Complete(usage)
            if usage.input_tokens == Some(8) && usage.output_tokens == Some(3))
        );
        let body = captured.lock().unwrap().take().unwrap();
        assert_eq!(body["messages"][0]["content"], "system");
        assert_eq!(body["messages"][1]["content"], "hello");
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.get("temperature").is_none());

        let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
        assert!(
            scope
                .scope(dispatch.chat_with_system(Some("system"), "malformed", "gpt-5", None))
                .await
                .is_err()
        );
        let report = scope.take();
        assert!(report.accepted_route().is_none());
        assert!(matches!(
            report.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn endpoint_capability_rejection_retries_once_with_reasoning_disabled() {
        use axum::Json;
        use axum::Router;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let bodies_for_route = Arc::clone(&bodies);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let bodies = Arc::clone(&bodies_for_route);
                async move {
                    let rejects = body.get("tools").is_some()
                        && body
                            .get("reasoning_effort")
                            .and_then(serde_json::Value::as_str)
                            != Some("none");
                    bodies.lock().unwrap().push(body);
                    if rejects {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": {
                                    "message": "Function tools with reasoning effort are not supported",
                                    "param": "reasoning_effort"
                                }
                            })),
                        )
                            .into_response();
                    }
                    Json(serde_json::json!({
                        "choices": [{"message": {"content": "ok"}}]
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .reasoning_effort(Some("high".to_string()))
            .build();
        provider.base_url = format!("http://{addr}");
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![zeroclaw_api::tool::ToolSpec::new(
            "get_weather",
            "Get weather",
            serde_json::json!({"type": "object", "properties": {}}),
        )];

        for thinking_level in [None, Some(zeroclaw_api::model_provider::ThinkingLevel::Low)] {
            let response = provider
                .chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: Some(&tools),
                        thinking_level,
                        thinking: None,
                    },
                    "gpt-5",
                    None,
                )
                .await
                .unwrap();
            assert_eq!(response.text.as_deref(), Some("ok"));
        }

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 4, "each call must retry exactly once");
        assert_eq!(
            bodies[0], bodies[2],
            "profile level must not change the initial Azure request"
        );
        assert_eq!(
            bodies[1], bodies[3],
            "profile level must not change the Azure retry"
        );
        assert_eq!(bodies[0]["reasoning_effort"], "high");
        assert!(bodies[0].get("tools").is_some());
        let mut expected_retry = bodies[0].clone();
        expected_retry["reasoning_effort"] = serde_json::json!("none");
        assert_eq!(
            bodies[1], expected_retry,
            "retry changes only reasoning effort"
        );
        server.abort();
    }

    #[tokio::test]
    async fn azure_retries_once_with_reasoning_none_when_unset() {
        // Regression: the retry guard previously required a pre-existing
        // non-"none" reasoning_effort, so a deployment that sent no effort at
        // all never recovered from a tools/reasoning rejection. An omitted
        // field defaults to a non-none effort server-side, so it must be
        // repaired the same way an explicit "high" is.
        use axum::Json;
        use axum::Router;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let bodies_for_route = Arc::clone(&bodies);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let bodies = Arc::clone(&bodies_for_route);
                async move {
                    let rejects = body.get("tools").is_some()
                        && body
                            .get("reasoning_effort")
                            .and_then(serde_json::Value::as_str)
                            != Some("none");
                    bodies.lock().unwrap().push(body);
                    if rejects {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": {
                                    "message": "Function tools with reasoning effort are not supported",
                                    "param": "reasoning_effort"
                                }
                            })),
                        )
                            .into_response();
                    }
                    Json(serde_json::json!({
                        "choices": [{"message": {"content": "ok"}}]
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .reasoning_effort(None)
            .build();
        provider.base_url = format!("http://{addr}");
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![zeroclaw_api::tool::ToolSpec::new(
            "get_weather",
            "Get weather",
            serde_json::json!({"type": "object", "properties": {}}),
        )];

        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: Some(&tools),
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5",
                None,
            )
            .await
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("ok"));

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2, "fallback must retry exactly once");
        assert!(
            bodies[0].get("reasoning_effort").is_none(),
            "first request must omit reasoning_effort when none is configured; got: {}",
            bodies[0]
        );
        assert_eq!(
            bodies[1]
                .get("reasoning_effort")
                .and_then(serde_json::Value::as_str),
            Some("none"),
            "retry must send an explicit reasoning_effort of none"
        );
        assert!(bodies.iter().all(|body| body.get("tools").is_some()));
        server.abort();
    }

    #[tokio::test]
    async fn azure_does_not_retry_when_reasoning_effort_already_none() {
        // The "none" fixed point must terminate the loop: an endpoint that
        // keeps rejecting a request already carrying "none" must see exactly
        // one request and have its error propagated.
        use axum::Json;
        use axum::Router;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let bodies_for_route = Arc::clone(&bodies);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let bodies = Arc::clone(&bodies_for_route);
                async move {
                    bodies.lock().unwrap().push(body);
                    (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": {
                                "message": "Function tools with reasoning effort are not supported",
                                "param": "reasoning_effort"
                            }
                        })),
                    )
                        .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .reasoning_effort(Some("none".to_string()))
            .build();
        provider.base_url = format!("http://{addr}");
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![zeroclaw_api::tool::ToolSpec::new(
            "get_weather",
            "Get weather",
            serde_json::json!({"type": "object", "properties": {}}),
        )];

        let result = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: Some(&tools),
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5",
                None,
            )
            .await;
        assert!(result.is_err(), "persistent rejection must propagate");

        let bodies = bodies.lock().unwrap();
        assert_eq!(
            bodies.len(),
            1,
            "a request already carrying none must not be retried"
        );
        server.abort();
    }

    #[tokio::test]
    async fn azure_retry_normalizes_uppercase_reasoning_effort_on_the_wire() {
        // Wire-payload regression: a case-sensitive endpoint rejects an
        // operator-supplied "NONE", and the retry must carry the canonical
        // lowercase spelling instead of treating "NONE" as already repaired.
        use axum::Json;
        use axum::Router;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let bodies_for_route = Arc::clone(&bodies);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let bodies = Arc::clone(&bodies_for_route);
                async move {
                    let rejects = body.get("tools").is_some()
                        && body
                            .get("reasoning_effort")
                            .and_then(serde_json::Value::as_str)
                            != Some("none");
                    bodies.lock().unwrap().push(body);
                    if rejects {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": {
                                    "message": "Function tools with reasoning effort are not supported",
                                    "param": "reasoning_effort"
                                }
                            })),
                        )
                            .into_response();
                    }
                    Json(serde_json::json!({
                        "choices": [{"message": {"content": "ok"}}]
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .reasoning_effort(Some("NONE".to_string()))
            .build();
        provider.base_url = format!("http://{addr}");
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![zeroclaw_api::tool::ToolSpec::new(
            "get_weather",
            "Get weather",
            serde_json::json!({"type": "object", "properties": {}}),
        )];

        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: Some(&tools),
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5",
                None,
            )
            .await
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("ok"));

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2, "fallback must retry exactly once");
        assert_eq!(
            bodies[0]
                .get("reasoning_effort")
                .and_then(serde_json::Value::as_str),
            Some("NONE"),
            "the first request preserves the operator-supplied spelling"
        );
        assert_eq!(
            bodies[1]
                .get("reasoning_effort")
                .and_then(serde_json::Value::as_str),
            Some("none"),
            "the retry must normalize to the canonical lowercase none"
        );
        assert!(bodies.iter().all(|body| body.get("tools").is_some()));
        server.abort();
    }

    #[tokio::test]
    async fn plain_and_tool_requests_use_only_the_selected_auth_header() -> anyhow::Result<()> {
        use axum::{
            Json, Router,
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::post,
        };
        use serde_json::{Value, json};

        struct TestTokenSource;

        #[async_trait]
        impl identity::TokenSource for TestTokenSource {
            async fn fetch(&self) -> anyhow::Result<identity::AccessToken> {
                identity::AccessToken::new("synthetic-token", chrono::Utc::now().timestamp() + 3600)
            }
        }

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/chat/completions",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                if body["messages"][0]["content"] == "reject" {
                    return (StatusCode::TOO_MANY_REQUESTS, "synthetic-private-error")
                        .into_response();
                }
                if body["messages"][0]["content"] == "redirect" {
                    return (
                        StatusCode::TEMPORARY_REDIRECT,
                        [("location", "/redirected")],
                    )
                        .into_response();
                }
                let observed = json!({
                    "key": headers.get("api-key").and_then(|v| v.to_str().ok()),
                    "authorization": headers.get("authorization").and_then(|v| v.to_str().ok()),
                    "tools": body.get("tools").is_some(),
                });
                Json(json!({"choices": [{"message": {"content": observed.to_string()}}]}))
                    .into_response()
            }),
        );
        let server = zeroclaw_spawn::spawn!(async move { axum::serve(listener, app).await });
        let _server = scopeguard::guard(server, |server| server.abort());

        let messages = [ChatMessage::user("hello")];
        let tools = [json!({
            "type": "function",
            "function": {"name": "lookup", "description": "Look up an item", "parameters": {"type": "object"}}
        })];
        for (auth, key, bearer) in [
            (
                Auth::ApiKey(Some("synthetic-key".into())),
                Some("synthetic-key"),
                None,
            ),
            (
                Auth::Identity(identity::TokenCache::new(Box::new(TestTokenSource))),
                None,
                Some("Bearer synthetic-token"),
            ),
        ] {
            let mut provider = AzureOpenAiModelProvider::builder("test")
                .resource_name("resource")
                .deployment_name("deployment")
                .build();
            provider.auth = auth;
            provider.base_url.clone_from(&base_url);
            let plain = provider
                .chat_with_system(None, "hello", "gpt-4o", None)
                .await?;
            let tool = provider
                .chat_with_tools(&messages, &tools, "gpt-4o", None)
                .await?;
            let budget = zeroclaw_api::model_provider::GenerationAttemptBudget::new(1);
            let bounded = provider
                .chat_with_attempt_budget(
                    ProviderChatRequest::new(&messages),
                    "gpt-4o",
                    None,
                    zeroclaw_api::model_provider::ToolRoundPolicy::Single,
                    &budget,
                )
                .await?;
            assert_eq!(budget.remaining(), 0);
            for (response, has_tools) in [
                (plain.as_str(), false),
                (tool.text.as_deref().unwrap(), true),
                (bounded.text.as_deref().unwrap(), false),
            ] {
                assert_eq!(
                    serde_json::from_str::<Value>(response)?,
                    json!({"key": key, "authorization": bearer, "tools": has_tools}),
                );
            }
            if bearer.is_some() {
                let error = provider
                    .chat_with_system(None, "reject", "gpt-4o", None)
                    .await
                    .unwrap_err();
                assert_eq!(
                    error
                        .downcast_ref::<reqwest::Error>()
                        .and_then(reqwest::Error::status),
                    Some(StatusCode::TOO_MANY_REQUESTS)
                );
                assert!(!format!("{error:#}").contains("synthetic-private-error"));

                let messages = [ChatMessage::user("redirect")];
                let budget = zeroclaw_api::model_provider::GenerationAttemptBudget::new(2);
                let bounded_error = provider
                    .chat_with_attempt_budget(
                        ProviderChatRequest::new(&messages),
                        "gpt-4o",
                        None,
                        zeroclaw_api::model_provider::ToolRoundPolicy::Single,
                        &budget,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(budget.remaining(), 1);
                let plain_error = provider
                    .chat_with_system(None, "redirect", "gpt-4o", None)
                    .await
                    .unwrap_err();
                for error in [plain_error, bounded_error] {
                    assert_eq!(
                        error
                            .downcast_ref::<crate::reliable::ProviderHttpError>()
                            .map(crate::reliable::ProviderHttpError::status),
                        Some(StatusCode::TEMPORARY_REDIRECT.as_u16())
                    );
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_rejected_identity_token_is_refreshed_and_retried_once() -> anyhow::Result<()> {
        use axum::{
            Json, Router,
            extract::State,
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::post,
        };
        use serde_json::{Value, json};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use zeroclaw_api::model_provider::{
            GenerationAttemptBudget, GenerationAttemptBudgetExhausted, ToolRoundPolicy,
        };

        struct CountingSource(Arc<AtomicUsize>);

        #[async_trait]
        impl identity::TokenSource for CountingSource {
            async fn fetch(&self) -> anyhow::Result<identity::AccessToken> {
                let number = self.0.fetch_add(1, Ordering::Relaxed) + 1;
                identity::AccessToken::new(
                    &format!("synthetic-token-{number}"),
                    chrono::Utc::now().timestamp() + 3600,
                )
            }
        }

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(AtomicUsize::new(0));
        // Odd-numbered tokens are revoked; "always" rejects every token.
        let app = Router::new()
            .route(
                "/chat/completions",
                post(
                    |State(requests): State<Arc<AtomicUsize>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        requests.fetch_add(1, Ordering::Relaxed);
                        let bearer = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        let revoked = bearer
                            .trim_start_matches("Bearer synthetic-token-")
                            .parse::<u32>()
                            .is_ok_and(|n| n % 2 == 1);
                        if revoked || body["messages"][0]["content"] == "always" {
                            return (StatusCode::UNAUTHORIZED, "synthetic-private-error")
                                .into_response();
                        }
                        Json(json!({"choices": [{"message": {"content": bearer}}]})).into_response()
                    },
                ),
            )
            .with_state(Arc::clone(&requests));
        let server = zeroclaw_spawn::spawn!(async move { axum::serve(listener, app).await });
        let _server = scopeguard::guard(server, |server| server.abort());

        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .build();
        let token_fetches = Arc::new(AtomicUsize::new(0));
        provider.auth = Auth::Identity(identity::TokenCache::new(Box::new(CountingSource(
            Arc::clone(&token_fetches),
        ))));
        provider.base_url.clone_from(&base_url);

        let plain = provider
            .chat_with_system(None, "hello", "gpt-4o", None)
            .await?;
        assert_eq!(plain, "Bearer synthetic-token-2");
        assert_eq!(requests.swap(0, Ordering::Relaxed), 2);

        // The next token (3) is revoked too; the tool path retries with token 4.
        if let Auth::Identity(cache) = &provider.auth {
            cache.invalidate(&HeaderValue::from_static("Bearer synthetic-token-2"));
        }
        let tool = provider
            .chat_with_tools(&[ChatMessage::user("hello")], &[], "gpt-4o", None)
            .await?;
        assert_eq!(tool.text.as_deref(), Some("Bearer synthetic-token-4"));
        assert_eq!(requests.swap(0, Ordering::Relaxed), 2);

        if let Auth::Identity(cache) = &provider.auth {
            cache.invalidate(&HeaderValue::from_static("Bearer synthetic-token-4"));
        }
        let messages = [ChatMessage::user("hello")];
        let request = ProviderChatRequest::new(&messages);
        let exhausted = GenerationAttemptBudget::new(1);
        let error = provider
            .chat_with_attempt_budget(request, "gpt-4o", None, ToolRoundPolicy::Single, &exhausted)
            .await
            .unwrap_err();
        assert!(error.is::<GenerationAttemptBudgetExhausted>());
        assert!(error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                == Some(StatusCode::UNAUTHORIZED)
        }));
        assert!(!format!("{error:#}").contains("synthetic-private-error"));
        assert_eq!(exhausted.remaining(), 0);
        assert_eq!(requests.swap(0, Ordering::Relaxed), 1);
        assert_eq!(token_fetches.load(Ordering::Relaxed), 5);

        // The rejected token was invalidated even when the budget could not fund a retry.
        let budget = GenerationAttemptBudget::new(1);
        let next = provider
            .chat_with_attempt_budget(request, "gpt-4o", None, ToolRoundPolicy::Single, &budget)
            .await?;
        assert_eq!(next.text.as_deref(), Some("Bearer synthetic-token-6"));
        assert_eq!(requests.swap(0, Ordering::Relaxed), 1);
        assert_eq!(budget.remaining(), 0);

        if let Auth::Identity(cache) = &provider.auth {
            cache.invalidate(&HeaderValue::from_static("Bearer synthetic-token-6"));
        }
        let budget = GenerationAttemptBudget::new(2);
        let bounded = provider
            .chat_with_attempt_budget(request, "gpt-4o", None, ToolRoundPolicy::Single, &budget)
            .await?;
        assert_eq!(bounded.text.as_deref(), Some("Bearer synthetic-token-8"));
        assert_eq!(requests.swap(0, Ordering::Relaxed), 2);
        assert_eq!(budget.remaining(), 0);

        let error = provider
            .chat_with_system(None, "always", "gpt-4o", None)
            .await
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(requests.load(Ordering::Relaxed), 2, "one retry, no loop");
        Ok(())
    }

    #[test]
    fn identity_error_preserves_context_window_recovery_without_the_body() {
        let error = AzureOpenAiModelProvider::identity_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            None,
            r#"{"error":{"code":"context_length_exceeded","message":"synthetic private input"}}"#,
        );
        assert!(crate::reliable::is_context_window_exceeded(&error));
        assert!(!crate::reliable::is_non_retryable(&error));
        assert!(!format!("{error:#}").contains("synthetic private input"));
    }

    #[test]
    fn blank_credential_is_treated_as_missing() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("   \t  "))
            .build();
        assert!(matches!(p.auth, Auth::ApiKey(None)));
    }

    #[test]
    fn credential_is_trimmed_before_storage() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("  azure-test-credential \n"))
            .build();
        assert!(matches!(
            p.auth,
            Auth::ApiKey(Some(key)) if key == "azure-test-credential"
        ));
    }

    #[tokio::test]
    async fn chat_fails_without_key() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .build();
        let result = p.chat_with_system(None, "hello", "gpt-4o", Some(0.7)).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("API key not set"));
    }

    #[tokio::test]
    async fn chat_with_system_fails_without_key() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .build();
        let result = p
            .chat_with_system(Some("You are ZeroClaw"), "test", "gpt-4o", Some(0.5))
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn request_serializes_with_system_message() {
        let req = ChatRequest {
            messages: vec![
                Message {
                    role: "system".to_string(),
                    content: MessageContent::Text("You are ZeroClaw".to_string()),
                },
                Message {
                    role: "user".to_string(),
                    content: MessageContent::user("hello"),
                },
            ],
            temperature: Some(0.7),
            reasoning_effort: None,
            completion_limit: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"role\":\"system\""));
        assert!(json.contains("\"role\":\"user\""));
        // Azure requests should NOT contain a model field (deployment is in the URL)
        assert!(!json.contains("\"model\""));
    }

    #[test]
    fn request_serializes_without_system() {
        let req = ChatRequest {
            messages: vec![Message {
                role: "user".to_string(),
                content: MessageContent::user("hello"),
            }],
            temperature: Some(0.0),
            reasoning_effort: None,
            completion_limit: None,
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
    fn tool_call_response_parsing() {
        let json = r#"{"choices":[{"message":{
            "content":"Let me check",
            "tool_calls":[{
                "id":"call_abc123",
                "type":"function",
                "function":{"name":"shell","arguments":"{\"command\":\"ls\"}"}
            }]
        }}],"usage":{"prompt_tokens":50,"completion_tokens":25}}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let message = resp.choices.into_iter().next().unwrap().message;
        let parsed = AzureOpenAiModelProvider::parse_native_response(message);
        assert_eq!(parsed.text.as_deref(), Some("Let me check"));
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].id, "call_abc123");
        assert_eq!(parsed.tool_calls[0].name, "shell");
        assert!(parsed.tool_calls[0].arguments.contains("ls"));
    }

    #[test]
    fn tool_call_response_without_id_generates_uuid() {
        let json = r#"{"choices":[{"message":{
            "content":null,
            "tool_calls":[{
                "function":{"name":"test","arguments":"{}"}
            }]
        }}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let message = resp.choices.into_iter().next().unwrap().message;
        let parsed = AzureOpenAiModelProvider::parse_native_response(message);
        assert_eq!(parsed.tool_calls.len(), 1);
        assert!(!parsed.tool_calls[0].id.is_empty());
    }

    #[test]
    fn reasoning_only_response_remains_semantically_empty() {
        let json = r#"{"choices":[{"message":{
            "content":"",
            "reasoning_content":"internal reasoning"
        }}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let message = resp.choices.into_iter().next().unwrap().message;
        let parsed = AzureOpenAiModelProvider::parse_native_response(message);
        assert_eq!(
            parsed.reasoning_content.as_deref(),
            Some("internal reasoning")
        );
        assert!(parsed.is_semantically_empty_terminal());
    }

    #[tokio::test]
    async fn chat_with_tools_fails_without_key() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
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
    async fn chat_usage_keeps_cached_and_reasoning_tokens() {
        use axum::{Json, Router, routing::post};

        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                Json(serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {
                        "prompt_tokens": 1500,
                        "completion_tokens": 400,
                        "total_tokens": 1900,
                        "prompt_tokens_details": {"cached_tokens": 1280},
                        "completion_tokens_details": {"reasoning_tokens": 320}
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut provider = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .build();
        provider.base_url = format!("http://{addr}");
        let messages = vec![ChatMessage::user("hello")];

        let chat_usage = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-4o",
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
            .chat_with_tools(&messages, &tools, "gpt-4o", None)
            .await
            .expect("chat_with_tools should succeed")
            .usage
            .expect("usage should propagate");
        server.abort();

        for usage in [chat_usage, tools_usage] {
            assert_eq!(usage.input_tokens, Some(1500));
            assert_eq!(usage.output_tokens, Some(400));
            assert_eq!(usage.cached_input_tokens, Some(1280));
            assert_eq!(usage.reasoning_tokens, Some(320));
        }
    }

    #[test]
    fn native_response_usage_tolerates_missing_or_malformed_details() {
        for usage in [
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7}),
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7, "prompt_tokens_details": null, "completion_tokens_details": null}),
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7, "prompt_tokens_details": "n/a", "completion_tokens_details": "n/a"}),
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 7, "prompt_tokens_details": {}, "completion_tokens_details": {}}),
        ] {
            let resp: NativeChatResponse = serde_json::from_value(serde_json::json!({
                "choices": [{"message": {"content": "Hello"}}],
                "usage": usage
            }))
            .unwrap();
            let usage = resp.usage.unwrap().into_token_usage();
            assert_eq!(usage.input_tokens, Some(5));
            assert_eq!(usage.output_tokens, Some(7));
            assert_eq!(usage.cached_input_tokens, None);
            assert_eq!(usage.reasoning_tokens, None);
        }
    }

    #[test]
    fn capabilities_reports_native_tools_and_vision() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .build();
        let caps = <AzureOpenAiModelProvider as ModelProvider>::capabilities(&p);
        assert!(caps.native_tool_calling);
        assert!(caps.vision);
    }

    #[test]
    fn supports_native_tools_returns_true() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .build();
        assert!(p.supports_native_tools());
    }

    #[test]
    fn supports_vision_returns_true() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .build();
        assert!(p.supports_vision());
    }

    #[tokio::test]
    async fn warmup_is_noop() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .build();
        let result = p.warmup().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn sends_configured_token_cap_using_the_api_versions_wire_field() -> anyhow::Result<()> {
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

        let messages = [ChatMessage::user("hello")];
        for (api_version, wire_field) in [
            (None, "max_tokens"),
            (Some("2024-09-01-preview"), "max_completion_tokens"),
            (Some("2024-10-21"), "max_completion_tokens"),
        ] {
            for cap in [Some(1536), None] {
                let mut provider = AzureOpenAiModelProvider::builder("test")
                    .resource_name("resource")
                    .deployment_name("deployment")
                    .credential(Some("test-key"))
                    .api_version(api_version)
                    .max_tokens(cap)
                    .build();
                provider.base_url.clone_from(&base_url);

                let direct = provider
                    .chat_with_system(None, "hello", "gpt-4o", None)
                    .await?;
                let chat = provider
                    .chat(
                        ProviderChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "gpt-4o",
                        None,
                    )
                    .await?;
                let tools = provider
                    .chat_with_tools(&messages, &[], "gpt-4o", None)
                    .await?;
                for text in [
                    direct.as_str(),
                    chat.text.as_deref().expect("chat echo"),
                    tools.text.as_deref().expect("tools echo"),
                ] {
                    let body: Value = serde_json::from_str(text)?;
                    for field in ["max_tokens", "max_completion_tokens"] {
                        let expected = cap.filter(|_| field == wire_field).map(Value::from);
                        assert_eq!(
                            body.get(field),
                            expected.as_ref(),
                            "{api_version:?} {field}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn custom_api_version_stored() {
        let p = AzureOpenAiModelProvider::builder("test")
            .resource_name("resource")
            .deployment_name("deployment")
            .credential(Some("key"))
            .api_version(Some("2025-01-01"))
            .build();
        assert_eq!(p.api_version, "2025-01-01");
    }

    #[test]
    fn convert_messages_sanitizes_invalid_tool_arguments_to_empty_object() {
        // Pins that the azure_openai `convert_messages` call site of
        // `sanitize_tool_arguments` is wired in. The helper contract itself is
        // covered in `compatible::tests::sanitize_tool_arguments_*`.
        use zeroclaw_api::model_provider::ChatMessage;

        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: r#"{"content":"trying","tool_calls":[{"id":"call_bad","name":"shell","arguments":"{\"command\":\"rm -rf"}]}"#
                .into(),
        }];

        let native = AzureOpenAiModelProvider::convert_messages(&messages);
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

        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: r#"{"content":"using","tool_calls":[{"id":"call_ok","name":"shell","arguments":"{\"command\":\"pwd\"}"}]}"#
                .into(),
        }];

        let native = AzureOpenAiModelProvider::convert_messages(&messages);
        let tool_calls = native[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls[0].function.arguments, r#"{"command":"pwd"}"#);
    }

    #[test]
    fn builder_defaults_to_baseline_timeout_and_ignores_zero() {
        let builder = || {
            AzureOpenAiModelProvider::builder("test")
                .resource_name("resource")
                .deployment_name("deployment")
        };
        assert_eq!(builder().build().timeout_secs, BASELINE_TIMEOUT_SECS);
        assert_eq!(
            builder().timeout_secs(0).build().timeout_secs,
            BASELINE_TIMEOUT_SECS
        );
        assert_eq!(builder().timeout_secs(300).build().timeout_secs, 300);
        assert_eq!(
            builder()
                .timeout_secs(300)
                .timeout_secs(0)
                .build()
                .timeout_secs,
            300
        );
    }

    #[tokio::test]
    async fn chat_obeys_configured_timeout() {
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"choices": [{"message": {"content": "ok"}}]}))
                    .set_delay(Duration::from_secs(3)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = TEST_BASE_URL.sync_scope(server.uri(), || {
            AzureOpenAiModelProvider::builder("test")
                .resource_name("resource")
                .deployment_name("deployment")
                .credential(Some("test-key"))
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
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;
    use crate::bounded::tests as fixture;

    #[tokio::test]
    async fn azure_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::CHAT_OK),
            fixture::Reply::json(200, fixture::CHAT_OK),
        ])
        .await;
        let provider = AzureOpenAiModelProvider::builder("fixture")
            .resource_name("fixture")
            .deployment_name("fixture")
            .credential(Some("fixture-key"))
            .build();
        fixture::assert_two_requests(&provider, &server).await;
    }

    #[tokio::test]
    async fn denied_identity_reasoning_retry_retains_status_without_private_response_body() {
        struct TestTokenSource;

        #[async_trait]
        impl identity::TokenSource for TestTokenSource {
            async fn fetch(&self) -> anyhow::Result<identity::AccessToken> {
                identity::AccessToken::new("synthetic-token", chrono::Utc::now().timestamp() + 3600)
            }
        }

        let server = fixture::server(vec![fixture::Reply::json(
            400,
            r#"{"error":{"message":"Function tools with reasoning effort are not supported: synthetic-private-error"}}"#,
        )])
        .await;
        let mut provider = AzureOpenAiModelProvider::builder("fixture")
            .resource_name("fixture")
            .deployment_name("fixture")
            .reasoning_effort(Some("high".into()))
            .build();
        provider.auth = Auth::Identity(identity::TokenCache::new(Box::new(TestTokenSource)));
        let tools = [ToolSpec::new(
            "lookup",
            "Look up a value",
            serde_json::json!({"type": "object"}),
        )];
        let budget = zeroclaw_api::model_provider::GenerationAttemptBudget::new(1);
        let error =
            fixture::at_endpoint(&server.url, fixture::call(&provider, &budget, Some(&tools)))
                .await
                .unwrap_err();
        assert!(error.is::<crate::traits::GenerationAttemptBudgetExhausted>());
        assert!(error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                == Some(reqwest::StatusCode::BAD_REQUEST)
        }));
        assert!(!format!("{error:#}").contains("synthetic-private-error"));
        assert_eq!(server.requests.lock().len(), 1);
        assert_eq!(budget.remaining(), 0);
    }

    #[tokio::test]
    async fn denied_internal_retry_preserves_the_provider_cause() {
        let server = fixture::server(vec![fixture::Reply::json(
            400,
            r#"{"error":{"message":"Function tools with reasoning effort are not supported"}}"#,
        )])
        .await;
        let provider = AzureOpenAiModelProvider::builder("fixture")
            .resource_name("fixture")
            .deployment_name("fixture")
            .credential(Some("fixture-key"))
            .build();
        let budget = crate::traits::GenerationAttemptBudget::new(1);
        let tools = [zeroclaw_api::tool::ToolSpec::new(
            "fixture",
            "fixture",
            serde_json::json!({"type":"object"}),
        )];
        let error =
            fixture::at_endpoint(&server.url, fixture::call(&provider, &budget, Some(&tools)))
                .await
                .unwrap_err();
        assert!(
            error.is::<crate::traits::GenerationAttemptBudgetExhausted>(),
            "{error:#}"
        );
        assert!(format!("{error:#}").contains("reasoning effort"));
        assert_eq!(server.requests.lock().len(), 1);
    }
}

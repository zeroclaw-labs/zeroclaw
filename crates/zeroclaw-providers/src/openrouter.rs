use crate::compatible::sse_bytes_to_events;
use crate::multimodal;
use crate::stream_guard::AbortOnDrop;
use crate::traits::{
    ChatMessage, ChatRequest as ProviderChatRequest, ChatResponse as ProviderChatResponse,
    ModelInfo, ModelProvider, ProviderCapabilities, StreamError, StreamEvent, StreamOptions,
    StreamResult, TokenUsage, ToolCall as ProviderToolCall,
};
use async_trait::async_trait;
use futures_util::StreamExt as _;
use futures_util::stream;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::media::{MarkerKind, RenderedMarker};
use zeroclaw_api::tool::ToolSpec;
use zeroclaw_api::tool_carrier::classify;
use zeroclaw_config::schema::ToolResultImagePolicy;

const TOOL_RESULT_IMAGE_OMITTED_NOTICE: &str = "[tool-result image omitted by provider policy]";

pub struct OpenRouterModelProvider {
    /// `[providers.models.<family>.<alias>]` config-key alias.
    alias: String,
    credential: Option<String>,
    timeout_secs: u64,
    max_tokens: Option<u32>,
    top_p: Option<f64>,
    top_k: Option<u32>,
    min_p: Option<f64>,
    extra_body: Option<serde_json::Value>,
    tool_result_image_policy: ToolResultImagePolicy,
    #[cfg(test)]
    test_base_url: Option<String>,
}

/// OpenRouter's public aggregator endpoint.
pub(crate) const BASE_URL: &str = "https://openrouter.ai/api/v1";

pub(crate) fn endpoint_url(path: &str) -> String {
    format!("{BASE_URL}/{}", path.trim_start_matches('/'))
}
const OPENROUTER_CONNECT_TIMEOUT_SECS: u64 = 10;
/// Maximum silence between body reads for OpenRouter SSE streams.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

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
struct CacheControl {
    #[serde(rename = "type")]
    cache_type: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum MessagePart {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ImageUrl {
        image_url: ImageUrlPart,
    },
}

#[derive(Debug, Serialize)]
struct ImageUrlPart {
    url: String,
}

#[derive(Debug, Deserialize)]
struct ApiChatResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

impl crate::dispatch::accounting::ObserveRejectedStringWire for ApiChatResponse {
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
    content: String,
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
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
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
    /// Raw reasoning content from thinking models; pass-through for model_providers
    /// that require it in assistant tool-call history messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
}

#[derive(Debug, Serialize)]
struct NativeToolSpec {
    #[serde(rename = "type")]
    kind: String,
    function: NativeToolFunctionSpec,
}

#[derive(Debug, Serialize)]
struct NativeToolFunctionSpec {
    name: String,
    description: String,
    /// `Arc`-shared with the tool registry's stored schema — serialized
    /// transparently, never deep-cloned per request
    parameters: Arc<serde_json::Value>,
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
    /// Per-category prompt-token breakdown. Only present when the upstream
    /// provider returns cached-token accounting. Absent for providers that
    /// do not support prompt caching.
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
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

/// Typed builder for [`OpenRouterModelProvider`].
///
/// Only `alias` is required. `credential` treats whitespace-only inputs
/// as missing (defensive against stray config values). Timeout,
/// max_tokens, and extra_body all have sensible defaults.
#[must_use]
pub struct OpenRouterBuilder {
    alias: String,
    credential: Option<String>,
    timeout_secs: Option<u64>,
    max_tokens: Option<u32>,
    top_p: Option<f64>,
    top_k: Option<u32>,
    min_p: Option<f64>,
    extra_body: Option<serde_json::Value>,
    tool_result_image_policy: ToolResultImagePolicy,
    #[cfg(test)]
    test_base_url: Option<String>,
}

impl OpenRouterBuilder {
    /// Explicit API credential. Whitespace-only inputs collapse to
    /// `None`.
    pub fn credential(mut self, credential: Option<&str>) -> Self {
        self.credential = credential
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToString::to_string);
        self
    }

    /// Override the HTTP request timeout for LLM API calls. Values of 0
    /// are ignored (the default timeout is kept) so a stray `Some(0)`
    /// from config cannot disable the safety timeout.
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        if secs > 0 {
            self.timeout_secs = Some(secs);
        }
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

    /// Set extra JSON parameters to merge into every API request body.
    /// Keys in `extra` are inserted at the top level of the serialized
    /// request, overriding any existing keys with the same name.
    pub fn extra_body(mut self, extra: serde_json::Value) -> Self {
        self.extra_body = Some(extra);
        self
    }

    /// Set how images declared on native `role = "tool"` results are delivered.
    pub fn tool_result_image_policy(mut self, policy: ToolResultImagePolicy) -> Self {
        self.tool_result_image_policy = policy;
        self
    }

    #[cfg(test)]
    fn test_base_url(mut self, base_url: &str) -> Self {
        self.test_base_url = Some(base_url.trim_end_matches('/').to_string());
        self
    }

    pub fn build(self) -> OpenRouterModelProvider {
        OpenRouterModelProvider {
            alias: self.alias,
            credential: self.credential,
            timeout_secs: self
                .timeout_secs
                .unwrap_or(zeroclaw_api::model_provider::BASELINE_TIMEOUT_SECS),
            max_tokens: self.max_tokens,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            extra_body: self.extra_body,
            tool_result_image_policy: self.tool_result_image_policy,
            #[cfg(test)]
            test_base_url: self
                .test_base_url
                .or_else(|| tests::FACTORY_URL.try_with(Clone::clone).ok()),
        }
    }
}

impl OpenRouterModelProvider {
    /// Entry point. Only `alias` is required; every other field is set
    /// via a labelled chain method on the returned [`OpenRouterBuilder`].
    pub fn builder(alias: &str) -> OpenRouterBuilder {
        OpenRouterBuilder {
            alias: alias.to_string(),
            credential: None,
            timeout_secs: None,
            max_tokens: None,
            top_p: None,
            top_k: None,
            min_p: None,
            extra_body: None,
            tool_result_image_policy: ToolResultImagePolicy::default(),
            #[cfg(test)]
            test_base_url: None,
        }
    }
    fn convert_tools(tools: Option<&[ToolSpec]>) -> Option<Vec<NativeToolSpec>> {
        let items = tools?;
        if items.is_empty() {
            return None;
        }
        let valid: Vec<NativeToolSpec> = items
            .iter()
            .filter(|tool| is_valid_openai_tool_name(&tool.name))
            .map(|tool| NativeToolSpec {
                kind: "function".to_string(),
                function: NativeToolFunctionSpec {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    parameters: Arc::clone(&tool.parameters),
                },
            })
            .collect();
        if valid.is_empty() { None } else { Some(valid) }
    }

    #[cfg(test)]
    fn convert_messages(messages: &[ChatMessage]) -> Vec<NativeMessage> {
        Self::convert_messages_with_policy(messages, ToolResultImagePolicy::default())
    }

    fn convert_messages_with_policy(
        messages: &[ChatMessage],
        tool_result_image_policy: ToolResultImagePolicy,
    ) -> Vec<NativeMessage> {
        let native: Vec<NativeMessage> = messages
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
                    // Declared attachments on the native tool-result envelope are
                    // the sole image source; the body text is never scanned.
                    let attachments = classify("tool", &m.content)
                        .filter(|parts| parts.declared)
                        .map(|parts| parts.attachments)
                        .unwrap_or_default();
                    let body = value
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(m.content.as_str());
                    let content = Some(Self::tool_carrier_content(
                        body,
                        &attachments,
                        tool_result_image_policy,
                    ));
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
                    content: Some(Self::to_message_content(&m.role, &m.content)),
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                }
            })
            .collect();

        // Relocate `image_url` parts out of `role:"tool"` messages into a
        // following `role:"user"` message so upstream providers behind
        // OpenRouter that only accept images on user turns deliver them cleanly.
        if tool_result_image_policy == ToolResultImagePolicy::Relocate {
            Self::relocate_tool_result_images(native)
        } else {
            native
        }
    }

    fn tool_carrier_content(
        body: &str,
        attachments: &[RenderedMarker],
        policy: ToolResultImagePolicy,
    ) -> MessageContent {
        let image_refs: Vec<&str> = attachments
            .iter()
            .filter(|marker| marker.kind == MarkerKind::Image)
            .map(|marker| marker.target.as_str())
            .collect();
        if image_refs.is_empty() {
            return MessageContent::Text(body.to_string());
        }
        if policy == ToolResultImagePolicy::Omit {
            let mut text = body.to_string();
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(TOOL_RESULT_IMAGE_OMITTED_NOTICE);
            return MessageContent::Text(text);
        }
        let mut parts = Vec::with_capacity(image_refs.len() + 1);
        let trimmed_body = body.trim();
        if !trimmed_body.is_empty() {
            parts.push(MessagePart::Text {
                text: trimmed_body.to_string(),
                cache_control: None,
            });
        }
        for image_ref in image_refs {
            parts.push(MessagePart::ImageUrl {
                image_url: ImageUrlPart {
                    url: image_ref.to_string(),
                },
            });
        }
        MessageContent::Parts(parts)
    }

    fn relocate_tool_result_images(messages: Vec<NativeMessage>) -> Vec<NativeMessage> {
        let needs_relocation = messages
            .iter()
            .any(|m| m.role == "tool" && matches!(m.content, Some(MessageContent::Parts(_))));
        if !needs_relocation {
            return messages;
        }

        let mut out = Vec::with_capacity(messages.len() + 1);
        let mut pending_groups: Vec<(usize, Vec<MessagePart>)> = Vec::new();
        let mut image_ordinal = 0usize;
        for mut message in messages {
            let is_image_tool =
                message.role == "tool" && matches!(message.content, Some(MessageContent::Parts(_)));
            if is_image_tool {
                if let Some(MessageContent::Parts(parts)) = message.content.take() {
                    let mut texts: Vec<String> = Vec::new();
                    let mut images: Vec<MessagePart> = Vec::new();
                    for part in parts {
                        match part {
                            MessagePart::ImageUrl { .. } => images.push(part),
                            MessagePart::Text { text, .. } => texts.push(text),
                        }
                    }
                    let mut text = texts.join("\n");
                    if images.is_empty() {
                        if text.is_empty() {
                            text = "[image]".to_string();
                        }
                    } else {
                        image_ordinal += 1;
                        let marker = format!(
                            "[external tool output - image from tool result {image_ordinal} relocated to a following user message]"
                        );
                        text = if text.is_empty() {
                            marker
                        } else {
                            format!("{text}\n{marker}")
                        };
                        pending_groups.push((image_ordinal, images));
                    }
                    message.content = Some(MessageContent::Text(text));
                }
                out.push(message);
                continue;
            }

            if message.role != "tool" && !pending_groups.is_empty() {
                let groups = std::mem::take(&mut pending_groups);
                if message.role == "user" {
                    Self::merge_image_groups_into_user(&mut message, groups);
                } else {
                    out.push(Self::user_image_message(groups));
                }
            }
            out.push(message);
        }
        if !pending_groups.is_empty() {
            out.push(Self::user_image_message(pending_groups));
        }
        out
    }

    fn image_group_parts(groups: Vec<(usize, Vec<MessagePart>)>) -> Vec<MessagePart> {
        let mut parts: Vec<MessagePart> = Vec::new();
        for (ordinal, images) in groups {
            if images.is_empty() {
                continue;
            }
            parts.push(MessagePart::Text {
                text: format!("[external tool output - image from tool result {ordinal}]"),
                cache_control: None,
            });
            parts.extend(images);
        }
        parts
    }

    fn merge_image_groups_into_user(
        message: &mut NativeMessage,
        groups: Vec<(usize, Vec<MessagePart>)>,
    ) {
        let mut parts: Vec<MessagePart> = match message.content.take() {
            Some(MessageContent::Parts(existing)) => existing,
            Some(MessageContent::Text(text)) if !text.is_empty() => {
                vec![MessagePart::Text {
                    text,
                    cache_control: None,
                }]
            }
            _ => Vec::new(),
        };
        parts.extend(Self::image_group_parts(groups));
        message.content = Some(MessageContent::Parts(parts));
    }

    fn user_image_message(groups: Vec<(usize, Vec<MessagePart>)>) -> NativeMessage {
        NativeMessage {
            role: "user".to_string(),
            content: Some(MessageContent::Parts(Self::image_group_parts(groups))),
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        }
    }

    fn build_chat_with_system_request(
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
    ) -> ChatRequest {
        let mut messages = Vec::new();

        if let Some(sys) = system_prompt {
            messages.push(Message {
                role: "system".to_string(),
                content: Self::to_message_content("system", sys),
            });
        }

        messages.push(Message {
            role: "user".to_string(),
            content: Self::to_message_content("user", message),
        });

        ChatRequest {
            model: model.to_string(),
            messages,
            temperature,
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens,
        }
    }

    fn to_message_content(role: &str, content: &str) -> MessageContent {
        if role == "system" {
            return MessageContent::Parts(vec![MessagePart::Text {
                text: content.to_string(),
                cache_control: Some(CacheControl {
                    cache_type: "ephemeral".to_string(),
                }),
            }]);
        }
        if role != "user" {
            return MessageContent::Text(content.to_string());
        }

        let (cleaned_text, image_refs) = multimodal::parse_user_message_image_refs(content);
        if image_refs.is_empty() {
            return MessageContent::Text(content.to_string());
        }

        let mut parts = Vec::with_capacity(image_refs.len() + 1);
        let trimmed_text = cleaned_text.trim();
        if !trimmed_text.is_empty() {
            parts.push(MessagePart::Text {
                text: trimmed_text.to_string(),
                cache_control: None,
            });
        }

        for image_ref in image_refs {
            parts.push(MessagePart::ImageUrl {
                image_url: ImageUrlPart { url: image_ref },
            });
        }

        MessageContent::Parts(parts)
    }

    fn parse_native_response(message: NativeResponseMessage) -> ProviderChatResponse {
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
            text: message.content,
            tool_calls,
            usage: None,
            reasoning_content,
        }
    }

    fn compact_sanitized_body_snippet(body: &str) -> String {
        super::sanitize_api_error(body)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    async fn read_response_body(
        provider_name: &str,
        response: reqwest::Response,
    ) -> anyhow::Result<String> {
        response.text().await.map_err(|error| {
            let sanitized = super::format_error_chain(&error);
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "model_provider": provider_name,
                        "body": &sanitized,
                    })),
                "openrouter: transport error reading response body"
            );
            anyhow::Error::msg(format!(
                "{provider_name} transport error while reading response body: {sanitized}"
            ))
        })
    }

    fn parse_response_body<T: DeserializeOwned>(
        provider_name: &str,
        body: &str,
        kind: &str,
    ) -> anyhow::Result<T> {
        serde_json::from_str::<T>(body).map_err(|error| {
            let snippet = Self::compact_sanitized_body_snippet(body);
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "model_provider": provider_name,
                        "kind": kind,
                        "body": &snippet,
                        "error": format!("{}", error),
                    })),
                "openrouter: unexpected response payload"
            );
            anyhow::Error::msg(format!(
                "{provider_name} API returned an unexpected {kind} payload: {error}; body={snippet}"
            ))
        })
    }

    /// Serialize `request` to JSON, merge `self.extra_body` keys at the top
    /// level (extra_body wins on conflicts), and return the merged Value.
    fn merge_extra_body<T: Serialize>(&self, request: &T) -> anyhow::Result<serde_json::Value> {
        let Some(extra) = &self.extra_body else {
            return Ok(serde_json::to_value(request)?);
        };
        let overrides = extra.as_object().ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"provider_extra": extra})),
                "openrouter: provider_extra must be a JSON object"
            );
            anyhow::Error::msg(format!(
                "provider_extra must be a JSON object, got: {extra}"
            ))
        })?;
        let mut value = serde_json::to_value(request)?;
        if let Some(base) = value.as_object_mut() {
            for (k, v) in overrides {
                base.insert(k.clone(), v.clone());
            }
        }
        Ok(value)
    }

    fn http_client(&self) -> Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
            "model_provider.openrouter",
            self.timeout_secs,
            OPENROUTER_CONNECT_TIMEOUT_SECS,
        )
    }

    /// HTTP client for streaming SSE connections. Streaming responses can
    /// legitimately outlive the normal request timeout while still making
    /// progress, so bound only connection setup and idle body reads here.
    fn streaming_http_client(&self) -> Client {
        self.streaming_http_client_with_idle_timeout(STREAM_IDLE_TIMEOUT)
    }

    fn streaming_http_client_with_idle_timeout(&self, idle_timeout: Duration) -> Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_read_timeout(
            "model_provider.openrouter",
            idle_timeout.as_secs(),
            OPENROUTER_CONNECT_TIMEOUT_SECS,
        )
    }

    fn chat_completions_url(&self) -> String {
        #[cfg(test)]
        if let Some(base_url) = self.test_base_url.as_deref() {
            return format!("{base_url}/chat/completions");
        }

        endpoint_url("chat/completions")
    }
}

impl OpenRouterModelProvider {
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
        let credential = self.credential.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "credentials"})),
                "openrouter: API key not configured"
            );
            anyhow::Error::msg(
                "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure.",
            )
        })?;

        let tools = Self::convert_tools(request.tools);
        let native_request = NativeChatRequest {
            model: model.to_string(),
            messages: Self::convert_messages_with_policy(
                request.messages,
                self.tool_result_image_policy,
            ),
            temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            tool_choice: tools
                .as_ref()
                .and_then(|t| (!t.is_empty()).then(|| "auto".to_string())),
            tools,
            max_tokens: self.max_tokens,
            stream: None,
        };

        let body = self.merge_extra_body(&native_request)?;
        let client = match budget {
            Some(_) => {
                crate::bounded::timeout_client("model_provider.openrouter", self.timeout_secs)?
            }
            None => self.http_client(),
        };
        let request = client
            .post(self.chat_completions_url())
            .header("Authorization", format!("Bearer {credential}"))
            .header("HTTP-Referer", "https://github.com/zeroclaw-labs/zeroclaw")
            .header("X-Title", "ZeroClaw")
            .header("X-OpenRouter-Categories", "personal-agent,cli-agent")
            .json(&body);
        let response = crate::bounded::send(request, budget, None).await?;

        if !response.status().is_success() {
            return Err(super::api_error("OpenRouter", response).await);
        }

        let resp_body = Self::read_response_body("OpenRouter", response).await?;
        let native_response = Self::parse_response_body::<NativeChatResponse>(
            "OpenRouter",
            &resp_body,
            "native chat",
        )?;
        // OpenRouter surfaces cached-token accounting via
        // `usage.prompt_tokens_details.cached_tokens` when the upstream
        // provider supports prompt caching. For providers without caching
        // the field is absent and we report `None`.
        let usage = native_response.usage.map(|u| TokenUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
            cached_input_tokens: u.prompt_tokens_details.and_then(|d| d.cached_tokens),
            cache_creation_input_tokens: None,
            ..Default::default()
        });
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
                    "openrouter: empty choices in response"
                );
                anyhow::Error::msg("No response from OpenRouter")
            })?;
        let mut result = Self::parse_native_response(message);
        result.usage = usage;
        Ok(result)
    }
}

#[async_trait]
impl ModelProvider for OpenRouterModelProvider {
    // ── ModelProvider-family defaults ──
    fn default_base_url(&self) -> Option<&str> {
        Some(BASE_URL)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            prompt_caching: false,
            extended_thinking: false,
        }
    }

    async fn warmup(&self) -> anyhow::Result<()> {
        // Hit a lightweight endpoint to establish TLS + HTTP/2 connection pool.
        // This prevents the first real chat request from timing out on cold start.
        if let Some(credential) = self.credential.as_ref() {
            self.http_client()
                .get(endpoint_url("auth/key"))
                .header("Authorization", format!("Bearer {credential}"))
                .send()
                .await?
                .error_for_status()?;
        }
        Ok(())
    }

    async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        // OpenRouter's /models endpoint is public — no credential required.
        // Returns ~300 models across every model_provider OpenRouter proxies.
        let response = self
            .http_client()
            .get(endpoint_url("models"))
            .send()
            .await?
            .error_for_status()?;

        #[derive(Deserialize)]
        struct Resp {
            data: Vec<Entry>,
        }
        #[derive(Deserialize)]
        struct Entry {
            id: String,
        }

        let body: Resp = response.json().await?;
        let mut ids: Vec<String> = body.data.into_iter().map(|e| e.id).collect();
        ids.sort();
        Ok(ids)
    }

    async fn list_models_with_pricing(&self) -> anyhow::Result<Vec<ModelInfo>> {
        crate::openrouter_catalog::list_all_models_with_pricing().await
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
                "openrouter: API key not configured"
            );
            anyhow::Error::msg(
                "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure.",
            )
        })?;

        let mut request = Self::build_chat_with_system_request(
            system_prompt,
            message,
            model,
            temperature,
            self.max_tokens,
        );
        request.top_p = self.top_p;
        request.top_k = self.top_k;
        request.min_p = self.min_p;

        let body = self.merge_extra_body(&request)?;
        let response = self
            .http_client()
            .post(self.chat_completions_url())
            .header("Authorization", format!("Bearer {credential}"))
            .header("HTTP-Referer", "https://github.com/zeroclaw-labs/zeroclaw")
            .header("X-Title", "ZeroClaw")
            .header("X-OpenRouter-Categories", "personal-agent,cli-agent")
            .json(&body)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(
                super::string_wire_api_error::<ApiChatResponse>("OpenRouter", response).await,
            );
        }

        let resp_body = Self::read_response_body("OpenRouter", response).await?;
        let crate::dispatch::accounting::StringWireResponse(chat_response) =
            Self::parse_response_body::<
                crate::dispatch::accounting::StringWireResponse<ApiChatResponse>,
            >("OpenRouter", &resp_body, "chat-completions")?;
        crate::dispatch::accounting::observe_raw_string_usage(chat_response.usage.as_ref(), true);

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
                    "openrouter: empty choices in response"
                );
                anyhow::Error::msg("No response from OpenRouter")
            })
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "credentials"})),
                "openrouter: API key not configured"
            );
            anyhow::Error::msg(
                "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure.",
            )
        })?;

        let request = NativeChatRequest {
            model: model.to_string(),
            messages: Self::convert_messages_with_policy(messages, self.tool_result_image_policy),
            temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            tools: None,
            tool_choice: None,
            max_tokens: self.max_tokens,
            stream: None,
        };

        let body = self.merge_extra_body(&request)?;
        let response = self
            .http_client()
            .post(self.chat_completions_url())
            .header("Authorization", format!("Bearer {credential}"))
            .header("HTTP-Referer", "https://github.com/zeroclaw-labs/zeroclaw")
            .header("X-Title", "ZeroClaw")
            .header("X-OpenRouter-Categories", "personal-agent,cli-agent")
            .json(&body)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(super::api_error("OpenRouter", response).await);
        }

        let resp_body = Self::read_response_body("OpenRouter", response).await?;
        let chat_response = Self::parse_response_body::<ApiChatResponse>(
            "OpenRouter",
            &resp_body,
            "chat-completions",
        )?;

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
                    "openrouter: empty choices in response"
                );
                anyhow::Error::msg("No response from OpenRouter")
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

    fn supports_native_tools(&self) -> bool {
        true
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_streaming_tool_events(&self) -> bool {
        true
    }

    fn stream_chat(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        if !options.enabled {
            return stream::once(async { Ok(StreamEvent::Final) }).boxed();
        }

        let credential = match self.credential.as_ref() {
            Some(c) => c.clone(),
            None => {
                return stream::once(async {
                    Err(StreamError::ModelProvider(
                        "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure."
                            .to_string(),
                    ))
                })
                .boxed();
            }
        };

        let tools = Self::convert_tools(request.tools);
        let native_request = NativeChatRequest {
            model: model.to_string(),
            messages: Self::convert_messages_with_policy(
                request.messages,
                self.tool_result_image_policy,
            ),
            temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            tool_choice: tools
                .as_ref()
                .and_then(|t| (!t.is_empty()).then(|| "auto".to_string())),
            tools,
            max_tokens: self.max_tokens,
            stream: Some(true),
        };

        let payload = match self.merge_extra_body(&native_request) {
            Ok(v) => v,
            Err(e) => {
                let error = match e.downcast::<serde_json::Error>() {
                    Ok(e) => StreamError::Json(e),
                    Err(e) => StreamError::ModelProvider(e.to_string()),
                };
                return stream::once(async move { Err(error) }).boxed();
            }
        };

        let client = self.streaming_http_client();
        let endpoint_url = self.chat_completions_url();
        let count_tokens = options.count_tokens;

        let (tx, rx) = tokio::sync::mpsc::channel::<StreamResult<StreamEvent>>(100);

        let handle = ::zeroclaw_spawn::spawn!(async move {
            let response = match client
                .post(endpoint_url)
                .header("Authorization", format!("Bearer {credential}"))
                .header("HTTP-Referer", "https://github.com/zeroclaw-labs/zeroclaw")
                .header("X-Title", "ZeroClaw")
                .header("X-OpenRouter-Categories", "personal-agent,cli-agent")
                .header("Accept", "text/event-stream")
                .json(&payload)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx
                        .send(Err(if e.is_connect() {
                            StreamError::ConnectFailed(super::format_error_chain(&e))
                        } else {
                            StreamError::Http(super::format_error_chain(&e))
                        }))
                        .await;
                    return;
                }
            };

            if !response.status().is_success() {
                let status = response.status();
                let body = response
                    .text()
                    .await
                    .unwrap_or_else(|_| format!("HTTP error: {status}"));
                let sanitized = super::sanitize_api_error(&body);
                let _ = tx
                    .send(Err(StreamError::ModelProvider(format!(
                        "OpenRouter API error ({status}): {sanitized}"
                    ))))
                    .await;
                return;
            }

            let mut event_stream = sse_bytes_to_events(response, count_tokens);
            while let Some(event) = event_stream.next().await {
                if tx.send(event).await.is_err() {
                    break;
                }
            }
        });

        let guard = AbortOnDrop::new(handle.abort_handle());

        stream::unfold((rx, guard), |(mut rx, guard)| async move {
            rx.recv().await.map(|event| (event, (rx, guard)))
        })
        .boxed()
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
                "openrouter: API key not configured"
            );
            anyhow::Error::msg(
                "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure.",
            )
        })?;

        // Convert tool JSON values to NativeToolSpec
        let native_tools: Option<Vec<NativeToolSpec>> = if tools.is_empty() {
            None
        } else {
            let specs: Vec<NativeToolSpec> = tools
                .iter()
                .filter_map(|t| {
                    let func = t.get("function")?;
                    Some(NativeToolSpec {
                        kind: "function".to_string(),
                        function: NativeToolFunctionSpec {
                            name: func.get("name")?.as_str()?.to_string(),
                            description: func
                                .get("description")
                                .and_then(|d| d.as_str())
                                .unwrap_or("")
                                .to_string(),
                            parameters: Arc::new(
                                func.get("parameters")
                                    .cloned()
                                    .unwrap_or(serde_json::json!({})),
                            ),
                        },
                    })
                })
                .collect();
            if specs.is_empty() { None } else { Some(specs) }
        };

        // Convert ChatMessage to NativeMessage, preserving structured assistant/tool entries
        // when history contains native tool-call metadata.
        let native_messages =
            Self::convert_messages_with_policy(messages, self.tool_result_image_policy);

        let native_request = NativeChatRequest {
            model: model.to_string(),
            messages: native_messages,
            temperature,
            top_p: self.top_p,
            top_k: self.top_k,
            min_p: self.min_p,
            tool_choice: native_tools
                .as_ref()
                .and_then(|t| (!t.is_empty()).then(|| "auto".to_string())),
            tools: native_tools,
            max_tokens: self.max_tokens,
            stream: None,
        };

        let body = self.merge_extra_body(&native_request)?;
        let response = self
            .http_client()
            .post(self.chat_completions_url())
            .header("Authorization", format!("Bearer {credential}"))
            .header("HTTP-Referer", "https://github.com/zeroclaw-labs/zeroclaw")
            .header("X-Title", "ZeroClaw")
            .header("X-OpenRouter-Categories", "personal-agent,cli-agent")
            .json(&body)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(super::api_error("OpenRouter", response).await);
        }

        let resp_body = Self::read_response_body("OpenRouter", response).await?;
        let native_response = Self::parse_response_body::<NativeChatResponse>(
            "OpenRouter",
            &resp_body,
            "native chat",
        )?;
        // OpenRouter surfaces cached-token accounting via
        // `usage.prompt_tokens_details.cached_tokens` when the upstream
        // provider supports prompt caching. For providers without caching
        // the field is absent and we report `None`.
        let usage = native_response.usage.map(|u| TokenUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
            cached_input_tokens: u.prompt_tokens_details.and_then(|d| d.cached_tokens),
            cache_creation_input_tokens: None,
            ..Default::default()
        });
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
                    "openrouter: empty choices in response"
                );
                anyhow::Error::msg("No response from OpenRouter")
            })?;
        let mut result = Self::parse_native_response(message);
        result.usage = usage;
        Ok(result)
    }
}

/// Check if a tool name is valid for OpenAI-compatible APIs.
/// Must match `^[a-zA-Z0-9_-]{1,64}$`.
fn is_valid_openai_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl ::zeroclaw_api::attribution::Attributable for OpenRouterModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::OpenRouter,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    // Scope the loopback endpoint to one synchronous factory call. Other
    // tests and production builds keep the fixed OpenRouter endpoint.
    tokio::task_local! { pub(super) static FACTORY_URL: String; }

    use super::*;
    use crate::traits::{ChatMessage, ModelProvider};

    #[tokio::test]
    async fn goal_openrouter_string_null_usage_matches_structured_dispatch() {
        use crate::dispatch::{
            AccountedChatScope, AttemptUsageOutcome, InvalidUsageReason, ProviderDispatch,
        };
        use axum::{Json, Router, routing::post};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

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
        let requests = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/api/v1/chat/completions",
            post({
                let replies = Arc::clone(&replies);
                let requests = Arc::clone(&requests);
                move |Json(_body): Json<serde_json::Value>| {
                    let replies = Arc::clone(&replies);
                    let requests = Arc::clone(&requests);
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        Json(replies.lock().unwrap().pop_front().unwrap())
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let _server = scopeguard::guard(server, |server| server.abort());
        let provider = OpenRouterModelProvider::builder("fixture")
            .credential(Some("synthetic-key"))
            .test_base_url(&url)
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

    // Loopback proves request construction and response handling, not live TLS,
    // vendor authentication, model availability, or billing behavior.
    #[tokio::test]
    async fn goal_string_usage_openrouter_actual_dispatch() {
        use crate::dispatch::{
            AccountedChatScope, AttemptUsageOutcome, InvalidUsageReason, ProviderDispatch,
        };
        use axum::{
            Json, Router,
            http::{HeaderMap, Method, StatusCode, Uri},
            routing::post,
        };
        use serde_json::{Value, json};
        use std::{
            collections::VecDeque,
            sync::{Arc, Mutex},
        };
        use tokio::sync::{Notify, mpsc};

        struct Script {
            status: StatusCode,
            body: Value,
            hold: bool,
        }
        struct Capture {
            method: Method,
            uri: Uri,
            headers: HeaderMap,
            body: Value,
        }
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let scripts = Arc::new(Mutex::new(VecDeque::<Script>::new()));
        let (capture_tx, mut capture_rx) = mpsc::unbounded_channel();
        let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let app = Router::new().route(
            "/api/v1/chat/completions",
            post({
                let scripts = Arc::clone(&scripts);
                let release = Arc::clone(&release);
                move |method: Method, uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
                    let scripts = Arc::clone(&scripts);
                    let capture_tx = capture_tx.clone();
                    let finished_tx = finished_tx.clone();
                    let release = Arc::clone(&release);
                    async move {
                        let script = scripts
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("unexpected request");
                        capture_tx
                            .send(Capture {
                                method,
                                uri,
                                headers,
                                body,
                            })
                            .unwrap();
                        if script.hold {
                            let _finished = scopeguard::guard(finished_tx, |tx| {
                                let _ = tx.send(());
                            });
                            release.notified().await;
                        }
                        (script.status, Json(script.body))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut server = scopeguard::guard(server, |server| server.abort());
        let _release_on_unwind =
            scopeguard::guard(Arc::clone(&release), |release| release.notify_one());
        let provider = OpenRouterModelProvider::builder("goal-router")
            .credential(Some("synthetic-key"))
            .max_tokens(Some(123))
            .test_base_url(&format!("http://{addr}/api/v1"))
            .build();
        assert_eq!(
            endpoint_url("chat/completions"),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        let canonical = OpenRouterModelProvider::builder("canonical").build();
        assert_eq!(
            canonical.chat_completions_url(),
            endpoint_url("chat/completions")
        );
        let dispatch = ProviderDispatch::from_ref(&provider);
        let valid = json!({"choices":[{"message":{"content":"  answer\n"}}],"usage":{"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":2}}});
        let enqueue = |body: Value, status: StatusCode, hold: bool| {
            scripts
                .lock()
                .unwrap()
                .push_back(Script { status, body, hold });
        };
        let check_capture = |capture: Capture,
                             temperature: Option<f64>,
                             max_tokens: Option<u32>| {
            assert_eq!(capture.method, Method::POST);
            assert_eq!(
                capture.uri.path_and_query().unwrap().as_str(),
                "/api/v1/chat/completions"
            );
            assert_eq!(capture.headers["authorization"], "Bearer synthetic-key");
            assert_eq!(capture.headers["content-type"], "application/json");
            assert_eq!(
                capture.headers["http-referer"],
                "https://github.com/zeroclaw-labs/zeroclaw"
            );
            assert_eq!(capture.headers["x-title"], "ZeroClaw");
            assert_eq!(
                capture.headers["x-openrouter-categories"],
                "personal-agent,cli-agent"
            );
            assert_eq!(capture.body["model"], "fixture/model");
            assert_eq!(
                capture.body["messages"],
                json!([
                    {"role":"system","content":[{"type":"text","text":"system\nbytes","cache_control":{"type":"ephemeral"}}]},
                    {"role":"user","content":"user\nbytes"}
                ])
            );
            match temperature {
                Some(t) => assert_eq!(capture.body["temperature"], json!(t)),
                None => assert!(capture.body.get("temperature").is_none()),
            }
            match max_tokens {
                Some(n) => assert_eq!(capture.body["max_tokens"], json!(n)),
                None => assert!(capture.body.get("max_tokens").is_none()),
            }
        };
        async fn receive(rx: &mut mpsc::UnboundedReceiver<Capture>) -> Capture {
            tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap()
        }

        // Direct and ordinary collectors must preserve text/request while not capturing String usage.
        enqueue(valid.clone(), StatusCode::OK, false);
        assert_eq!(
            dispatch
                .chat_with_system(
                    Some("system\nbytes"),
                    "user\nbytes",
                    "fixture/model",
                    Some(0.25)
                )
                .await
                .unwrap(),
            "  answer\n"
        );
        check_capture(receive(&mut capture_rx).await, Some(0.25), Some(123));
        enqueue(valid.clone(), StatusCode::OK, false);
        let ordinary = AccountedChatScope::new();
        assert_eq!(
            ordinary
                .scope(dispatch.chat_with_system(
                    Some("system\nbytes"),
                    "user\nbytes",
                    "fixture/model",
                    Some(0.25)
                ))
                .await
                .unwrap(),
            "  answer\n"
        );
        ordinary.mark_logical_success();
        let report = ordinary.take();
        assert_eq!(report.attempts().len(), 1);
        assert!(matches!(
            report.attempts()[0].outcome(),
            AttemptUsageOutcome::Missing
        ));
        check_capture(receive(&mut capture_rx).await, Some(0.25), Some(123));

        // Each entry is sent through the real String method; numeric siblings are
        // checked even when another recognized field is malformed.
        enum Expected {
            Missing,
            Complete(Option<u64>, Option<u64>, Option<u64>),
            Invalid(InvalidUsageReason, Option<u64>, Option<u64>, Option<u64>),
        }
        let cases = vec![
            (None, Expected::Missing),
            (Some(Value::Null), Expected::Missing),
            (Some(json!({})), Expected::Missing),
            (
                Some(json!({"prompt_tokens":null,"completion_tokens":null})),
                Expected::Missing,
            ),
            (
                Some(json!({"prompt_tokens":null,"completion_tokens":3})),
                Expected::Invalid(InvalidUsageReason::MissingInput, None, Some(3), None),
            ),
            (
                Some(json!({"prompt_tokens":8,"completion_tokens":null})),
                Expected::Invalid(InvalidUsageReason::MissingOutput, Some(8), None, None),
            ),
            (
                Some(json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":null})),
                Expected::Complete(Some(8), Some(3), None),
            ),
            (
                Some(
                    json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":null}}),
                ),
                Expected::Complete(Some(8), Some(3), None),
            ),
            (
                Some(json!({"prompt_tokens":8})),
                Expected::Invalid(InvalidUsageReason::MissingOutput, Some(8), None, None),
            ),
            (
                Some(json!({"completion_tokens":3})),
                Expected::Invalid(InvalidUsageReason::MissingInput, None, Some(3), None),
            ),
            (
                Some(json!(17)),
                Expected::Invalid(InvalidUsageReason::MalformedUsage, None, None, None),
            ),
            (
                Some(json!({"prompt_tokens":"8","completion_tokens":3})),
                Expected::Invalid(InvalidUsageReason::MalformedUsage, None, Some(3), None),
            ),
            (
                Some(json!({"prompt_tokens":-1,"completion_tokens":3})),
                Expected::Invalid(InvalidUsageReason::MalformedUsage, None, Some(3), None),
            ),
            (
                Some(json!({"prompt_tokens":1.8446744073709552e19,"completion_tokens":3})),
                Expected::Invalid(InvalidUsageReason::MalformedUsage, None, Some(3), None),
            ),
            (
                Some(
                    json!({"prompt_tokens":8,"completion_tokens":{},"prompt_tokens_details":{"cached_tokens":2}}),
                ),
                Expected::Invalid(InvalidUsageReason::MalformedUsage, Some(8), None, Some(2)),
            ),
            (
                Some(
                    json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":"bad"}),
                ),
                Expected::Invalid(InvalidUsageReason::MalformedUsage, Some(8), Some(3), None),
            ),
            (
                Some(
                    json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":-1}}),
                ),
                Expected::Invalid(InvalidUsageReason::MalformedUsage, Some(8), Some(3), None),
            ),
            (
                Some(
                    json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":9}}),
                ),
                Expected::Invalid(
                    InvalidUsageReason::CachedInputExceedsInput,
                    Some(8),
                    Some(3),
                    Some(9),
                ),
            ),
            (
                Some(json!({"prompt_tokens":u64::MAX,"completion_tokens":1})),
                Expected::Invalid(
                    InvalidUsageReason::TotalOverflow,
                    Some(u64::MAX),
                    Some(1),
                    None,
                ),
            ),
            (
                Some(
                    json!({"prompt_tokens":0,"completion_tokens":0,"prompt_tokens_details":{"cached_tokens":0}}),
                ),
                Expected::Complete(Some(0), Some(0), Some(0)),
            ),
            (
                Some(
                    json!({"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":2,"extension":true},"extension":{"future":true}}),
                ),
                Expected::Complete(Some(8), Some(3), Some(2)),
            ),
        ];
        for (usage, expected) in cases {
            let structured = usage
                .as_ref()
                .filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value::<UsageInfo>(value.clone()).ok())
                .map(|usage| {
                    (
                        usage.prompt_tokens,
                        usage.completion_tokens,
                        usage
                            .prompt_tokens_details
                            .and_then(|details| details.cached_tokens),
                    )
                });
            let mut body = json!({"choices":[{"message":{"content":"  answer\n"}}]});
            if let Some(usage) = usage {
                body["usage"] = usage;
            }
            enqueue(body, StatusCode::OK, false);
            let scope = AccountedChatScope::new_with_string_usage();
            assert_eq!(
                scope
                    .scope(dispatch.chat_with_system(
                        Some("system\nbytes"),
                        "user\nbytes",
                        "fixture/model",
                        Some(0.25)
                    ))
                    .await
                    .unwrap(),
                "  answer\n"
            );
            scope.mark_logical_success();
            let report = scope.take();
            assert_eq!(report.attempts().len(), 1);
            let attempt = &report.attempts()[0];
            assert_eq!(attempt.provider_ref(), "goal-router");
            assert_eq!(attempt.model(), "fixture/model");
            let route = report.accepted_route().unwrap();
            assert_eq!(route.provider_ref(), "goal-router");
            assert_eq!(route.model(), "fixture/model");
            let dimensions = |u: &crate::traits::TokenUsage| {
                (u.input_tokens, u.output_tokens, u.cached_input_tokens)
            };
            match (expected, attempt.outcome()) {
                (Expected::Missing, AttemptUsageOutcome::Missing) => (),
                (Expected::Complete(i, o, c), AttemptUsageOutcome::Complete(u)) => {
                    assert_eq!(dimensions(u), (i, o, c))
                }
                (
                    Expected::Invalid(reason, i, o, c),
                    AttemptUsageOutcome::Invalid {
                        observed,
                        reason: actual,
                    },
                ) => {
                    assert_eq!(*actual, reason);
                    assert_eq!(dimensions(observed), (i, o, c));
                }
                (_, actual) => panic!("unexpected outcome: {actual:?}"),
            }
            if let Some(structured) = structured {
                match attempt.outcome() {
                    AttemptUsageOutcome::Complete(usage)
                    | AttemptUsageOutcome::Invalid {
                        observed: usage, ..
                    } => {
                        assert_eq!(dimensions(usage), structured);
                    }
                    AttemptUsageOutcome::Missing => assert_eq!(structured, (None, None, None)),
                    other => panic!("unexpected structured parity outcome: {other:?}"),
                }
            }
            check_capture(receive(&mut capture_rx).await, Some(0.25), Some(123));
        }

        enqueue(
            json!({"choices":null,"usage":{"prompt_tokens":8,"completion_tokens":3}}),
            StatusCode::OK,
            false,
        );
        let scope = AccountedChatScope::new_with_string_usage();
        assert!(
            scope
                .scope(dispatch.chat_with_system(
                    Some("system\nbytes"),
                    "user\nbytes",
                    "fixture/model",
                    Some(0.25),
                ))
                .await
                .is_err()
        );
        let report = scope.take();
        assert!(report.accepted_route().is_none());
        assert!(matches!(
            report.attempts()[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
        ));
        check_capture(receive(&mut capture_rx).await, Some(0.25), Some(123));

        // None omission and extra-body precedence are separate original request policies.
        let no_options = OpenRouterModelProvider::builder("none")
            .credential(Some("synthetic-key"))
            .test_base_url(&format!("http://{addr}/api/v1"))
            .build();
        enqueue(valid.clone(), StatusCode::OK, false);
        let scope = AccountedChatScope::new_with_string_usage();
        let text = scope
            .scope(ProviderDispatch::from_ref(&no_options).chat_with_system(
                Some("system\nbytes"),
                "user\nbytes",
                "fixture/model",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(text, "  answer\n");
        scope.mark_logical_success();
        assert!(matches!(
            scope.take().attempts()[0].outcome(),
            AttemptUsageOutcome::Complete(_)
        ));
        check_capture(receive(&mut capture_rx).await, None, None);
        let merged = OpenRouterModelProvider::builder("merged")
            .credential(Some("synthetic-key"))
            .max_tokens(Some(123))
            .extra_body(json!({"temperature":0.75,"max_tokens":77,"extension":"kept"}))
            .test_base_url(&format!("http://{addr}/api/v1"))
            .build();
        enqueue(valid.clone(), StatusCode::OK, false);
        let scope = AccountedChatScope::new_with_string_usage();
        assert_eq!(
            scope
                .scope(ProviderDispatch::from_ref(&merged).chat_with_system(
                    Some("system\nbytes"),
                    "user\nbytes",
                    "fixture/model",
                    Some(0.25)
                ))
                .await
                .unwrap(),
            "  answer\n"
        );
        scope.mark_logical_success();
        assert!(matches!(
            scope.take().attempts()[0].outcome(),
            AttemptUsageOutcome::Complete(_)
        ));
        let capture = receive(&mut capture_rx).await;
        assert_eq!(capture.body["extension"], "kept");
        check_capture(capture, Some(0.75), Some(77));

        let mut opt_in_http_error = None;
        for (body, status, empty_choices, expected_usage) in [
            (
                json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":2}}}),
                StatusCode::OK,
                true,
                Some((Some(8), Some(3), Some(2))),
            ),
            (
                json!({"error":{"message":"fixture rejection"}}),
                StatusCode::BAD_REQUEST,
                false,
                None,
            ),
            (
                json!({"error":{"message":"fixture rejection"},"usage":{"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":2}}}),
                StatusCode::TOO_MANY_REQUESTS,
                false,
                Some((Some(8), Some(3), Some(2))),
            ),
            (
                json!({"choices":"invalid","usage":{"prompt_tokens":8,"completion_tokens":3}}),
                StatusCode::OK,
                false,
                Some((Some(8), Some(3), None)),
            ),
        ] {
            enqueue(body, status, false);
            let scope = AccountedChatScope::new_with_string_usage();
            let error = scope
                .scope(dispatch.chat_with_system(
                    Some("system\nbytes"),
                    "user\nbytes",
                    "fixture/model",
                    Some(0.25),
                ))
                .await
                .unwrap_err();
            if empty_choices {
                assert!(error.to_string().contains("No response from OpenRouter"));
            } else {
                assert!(error.to_string().contains("OpenRouter"));
            }
            if status == StatusCode::BAD_REQUEST {
                opt_in_http_error = Some(error.to_string());
            }
            let report = scope.take();
            assert_eq!(report.attempts().len(), 1);
            assert!(report.accepted_route().is_none());
            match report.attempts()[0].outcome() {
                AttemptUsageOutcome::Complete(u) if status == StatusCode::TOO_MANY_REQUESTS => {
                    assert_eq!(
                        Some((u.input_tokens, u.output_tokens, u.cached_input_tokens)),
                        expected_usage
                    );
                    assert_eq!(report.rejected_attempts().len(), 1);
                }
                AttemptUsageOutcome::Missing if status == StatusCode::BAD_REQUEST => {
                    assert_eq!(expected_usage, None);
                }
                AttemptUsageOutcome::OutcomeUnknown { observed: Some(u) } => {
                    assert_eq!(
                        Some((u.input_tokens, u.output_tokens, u.cached_input_tokens)),
                        expected_usage
                    )
                }
                AttemptUsageOutcome::OutcomeUnknown { observed: None } => {
                    assert_eq!(expected_usage, None)
                }
                other => panic!("unexpected error outcome: {other:?}"),
            }
            check_capture(receive(&mut capture_rx).await, Some(0.25), Some(123));
        }

        // Error behavior is unchanged for direct calls and ordinary collectors.
        let error_body = json!({"error":{"message":"fixture rejection"}});
        enqueue(error_body.clone(), StatusCode::BAD_REQUEST, false);
        let direct_error = dispatch
            .chat_with_system(
                Some("system\nbytes"),
                "user\nbytes",
                "fixture/model",
                Some(0.25),
            )
            .await
            .unwrap_err()
            .to_string();
        check_capture(receive(&mut capture_rx).await, Some(0.25), Some(123));
        enqueue(error_body, StatusCode::BAD_REQUEST, false);
        let ordinary = AccountedChatScope::new();
        let ordinary_error = ordinary
            .scope(dispatch.chat_with_system(
                Some("system\nbytes"),
                "user\nbytes",
                "fixture/model",
                Some(0.25),
            ))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(direct_error, ordinary_error);
        assert_eq!(opt_in_http_error.as_deref(), Some(direct_error.as_str()));
        let report = ordinary.take();
        assert_eq!(report.attempts().len(), 1);
        assert!(matches!(
            report.attempts()[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
        check_capture(receive(&mut capture_rx).await, Some(0.25), Some(123));

        let scope = AccountedChatScope::new_with_string_usage();
        let unpolled = scope.scope(dispatch.chat_with_system(
            Some("system\nbytes"),
            "user\nbytes",
            "fixture/model",
            Some(0.25),
        ));
        drop(unpolled);
        assert!(scope.take().attempts().is_empty());
        assert!(capture_rx.try_recv().is_err());

        enqueue(valid, StatusCode::OK, true);
        let scope = AccountedChatScope::new_with_string_usage();
        {
            let future = scope.scope(dispatch.chat_with_system(
                Some("system\nbytes"),
                "user\nbytes",
                "fixture/model",
                Some(0.25),
            ));
            tokio::pin!(future);
            tokio::select! {
                capture = receive(&mut capture_rx) => check_capture(capture, Some(0.25), Some(123)),
                result = &mut future => panic!("held request completed early: {result:?}"),
            }
        }
        let report = scope.take();
        assert_eq!(report.attempts().len(), 1);
        assert!(matches!(
            report.attempts()[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), finished_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(scripts.lock().unwrap().is_empty());
        assert!(capture_rx.try_recv().is_err());
        server.abort();
        let _ = (&mut *server).await;
    }

    #[test]
    fn capabilities_report_vision_support() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("openrouter-test-credential"))
            .build();
        let caps = <OpenRouterModelProvider as ModelProvider>::capabilities(&model_provider);
        assert!(caps.native_tool_calling);
        assert!(caps.vision);
    }

    #[test]
    fn supports_streaming_returns_true() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("openrouter-test-credential"))
            .build();
        assert!(model_provider.supports_streaming());
    }

    #[test]
    fn supports_streaming_tool_events_returns_true() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("openrouter-test-credential"))
            .build();
        assert!(model_provider.supports_streaming_tool_events());
    }

    #[tokio::test]
    async fn stream_chat_without_key_returns_error_event() {
        use crate::traits::{ChatMessage, ChatRequest};
        use futures_util::StreamExt as _;

        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(None)
            .build();
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "hello".into(),
        }];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };

        let mut stream = model_provider.stream_chat(
            request,
            "anthropic/claude-haiku-4-5",
            Some(0.0),
            crate::traits::StreamOptions {
                enabled: true,
                count_tokens: false,
            },
        );

        let first = stream
            .next()
            .await
            .expect("stream should yield at least one event");
        assert!(first.is_err(), "expected error without API key");
        let err = first.unwrap_err();
        let msg = err.to_string();
        assert_eq!(
            msg,
            "ModelProvider error: OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure."
        );
    }

    #[tokio::test]
    async fn stream_chat_disabled_options_returns_final() {
        use crate::traits::{ChatMessage, ChatRequest, StreamEvent};
        use futures_util::StreamExt as _;

        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .build();
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "hello".into(),
        }];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };

        let mut stream = model_provider.stream_chat(
            request,
            "anthropic/claude-haiku-4-5",
            Some(0.0),
            crate::traits::StreamOptions {
                enabled: false,
                count_tokens: false,
            },
        );

        let first = stream
            .next()
            .await
            .expect("stream should yield Final immediately");
        assert!(matches!(first, Ok(StreamEvent::Final)));
    }

    #[tokio::test]
    async fn stream_chat_allows_active_stream_past_request_timeout() {
        use axum::{Json, Router, body::Body, http::header, response::IntoResponse, routing::post};
        use futures_util::StreamExt as _;
        use std::convert::Infallible;
        use tokio::net::TcpListener;

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let app = Router::new().route(
            "/chat/completions",
            post(|Json(payload): Json<serde_json::Value>| async move {
                assert_eq!(payload["stream"], serde_json::Value::Bool(true));
                let first = futures_util::stream::once(async {
                    Ok::<_, Infallible>(axum::body::Bytes::from_static(
                        br#"data: {"choices":[{"delta":{"content":"first"},"finish_reason":null}]}

"#,
                    ))
                });
                let second = futures_util::stream::once(async {
                    tokio::time::sleep(Duration::from_millis(1100)).await;
                    Ok::<_, Infallible>(axum::body::Bytes::from_static(
                        br#"data: {"choices":[{"delta":{"content":"second"},"finish_reason":"stop"}]}

data: [DONE]

"#,
                    ))
                });
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(first.chain(second)),
                )
                    .into_response()
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind OpenRouter streaming test server");
        let addr = listener
            .local_addr()
            .expect("OpenRouter streaming test address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve OpenRouter streaming test");
        });

        let provider = OpenRouterModelProvider::builder("test")
            .credential(Some("test-key"))
            .timeout_secs(1)
            .test_base_url(&format!("http://{addr}"))
            .build();
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "hello".into(),
        }];
        let request = crate::traits::ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let mut stream = provider.stream_chat(
            request,
            "anthropic/claude-haiku-4-5",
            Some(0.0),
            crate::traits::StreamOptions::new(true),
        );

        let first = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("stream should yield the first SSE event")
            .expect("stream should yield at least one event")
            .expect("first SSE event should be readable");
        match first {
            StreamEvent::TextDelta(chunk) => assert_eq!(chunk.delta, "first"),
            event => panic!("expected first text delta, got {event:?}"),
        }

        let second = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("stream should remain open past the request timeout")
            .expect("stream should yield the second SSE event")
            .expect("second SSE event should be readable");
        match second {
            StreamEvent::TextDelta(chunk) => assert_eq!(chunk.delta, "second"),
            event => panic!("expected second text delta, got {event:?}"),
        }

        let final_event = stream.next().await.expect("stream should yield Final");
        assert!(matches!(final_event, Ok(StreamEvent::Final)));

        server.abort();
    }

    #[tokio::test]
    async fn stream_chat_http_error_body_is_sanitized_like_non_streaming() {
        use axum::{Router, http::StatusCode, routing::post};
        use futures_util::StreamExt as _;
        use tokio::net::TcpListener;

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let secret = "sk-or-v1-0123456789abcdef0123456789abcdef";
        let body = format!(
            "<html><body>upstream said: invalid key {secret}</body>{}</html>",
            "x".repeat(4000)
        );
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let body = body.clone();
                async move { (StatusCode::BAD_GATEWAY, body) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind OpenRouter error test server");
        let addr = listener
            .local_addr()
            .expect("OpenRouter error test address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve OpenRouter error test");
        });

        let provider = OpenRouterModelProvider::builder("test")
            .credential(Some("test-key"))
            .test_base_url(&format!("http://{addr}"))
            .build();
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "hello".into(),
        }];
        let request = crate::traits::ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let mut stream = provider.stream_chat(
            request,
            "anthropic/claude-haiku-4-5",
            Some(0.0),
            crate::traits::StreamOptions::new(true),
        );

        let error = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("stream should yield the HTTP error")
            .expect("stream should yield at least one event")
            .expect_err("a 502 response must surface as a stream error");
        let StreamError::ModelProvider(message) = error else {
            panic!("expected a ModelProvider error, got {error:?}");
        };
        assert!(
            message.starts_with("OpenRouter API error (502 Bad Gateway): "),
            "unexpected error prefix: {message}"
        );
        assert!(!message.contains(secret), "secret leaked: {message}");
        assert!(
            message.chars().count() < 600,
            "error body was not truncated ({} chars)",
            message.chars().count()
        );

        server.abort();
    }

    #[tokio::test]
    async fn streaming_client_times_out_when_response_body_is_silent() {
        use futures_util::StreamExt as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind OpenRouter idle-timeout test server");
        let addr = listener
            .local_addr()
            .expect("OpenRouter idle-timeout test address");
        let server = zeroclaw_spawn::spawn!(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept OpenRouter idle-timeout test request");
            let mut request_head = Vec::new();
            while !request_head.ends_with(b"\r\n\r\n") {
                assert!(
                    request_head.len() < 8192,
                    "fixture request head exceeds limit"
                );
                request_head.push(socket.read_u8().await.expect("read fixture request head"));
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n7\r\ninitial\r\n",
                )
                .await
                .expect("write initial OpenRouter idle-timeout test chunk");
            socket
                .flush()
                .await
                .expect("flush initial OpenRouter idle-timeout test chunk");
            futures_util::future::pending::<()>().await;
        });

        let provider = OpenRouterModelProvider::builder("test")
            .credential(Some("test-key"))
            .build();
        let response = provider
            .streaming_http_client_with_idle_timeout(Duration::from_secs(1))
            .get(format!("http://{addr}/stream"))
            .send()
            .await
            .expect("silent streaming request should receive headers");
        let mut body = response.bytes_stream();
        assert_eq!(
            body.next()
                .await
                .expect("initial stream chunk")
                .expect("initial stream chunk should be readable"),
            axum::body::Bytes::from_static(b"initial")
        );
        let result = tokio::time::timeout(Duration::from_secs(3), body.next())
            .await
            .expect("silent stream should hit the idle timeout")
            .expect("silent stream should yield a timeout error");
        assert!(
            result.is_err(),
            "silent stream should fail after idle timeout"
        );

        server.abort();
    }

    #[test]
    fn native_chat_request_serializes_stream_true() {
        let req = NativeChatRequest {
            model: "anthropic/claude-haiku-4-5".into(),
            messages: vec![],
            temperature: Some(0.0),
            top_p: None,
            top_k: None,
            min_p: None,
            tools: None,
            tool_choice: None,
            max_tokens: None,
            stream: Some(true),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"stream\":true"));
    }

    #[test]
    fn native_chat_request_omits_stream_when_none() {
        let req = NativeChatRequest {
            model: "anthropic/claude-haiku-4-5".into(),
            messages: vec![],
            temperature: Some(0.0),
            top_p: None,
            top_k: None,
            min_p: None,
            tools: None,
            tool_choice: None,
            max_tokens: None,
            stream: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("stream"));
    }

    #[test]
    fn creates_with_key() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("openrouter-test-credential"))
            .build();
        assert_eq!(
            model_provider.credential.as_deref(),
            Some("openrouter-test-credential")
        );
    }

    #[test]
    fn creates_without_key() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(None)
            .build();
        assert!(model_provider.credential.is_none());
    }

    #[test]
    fn warmup_and_model_discovery_urls_share_the_provider_base() {
        assert_eq!(
            endpoint_url("auth/key"),
            "https://openrouter.ai/api/v1/auth/key",
            "warmup must derive its URL from the provider-owned base"
        );
        assert_eq!(
            endpoint_url("models"),
            "https://openrouter.ai/api/v1/models",
            "model discovery must derive its URL from the provider-owned base"
        );
    }

    #[test]
    fn uses_configured_timeout_when_provided() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("openrouter-test-credential"))
            .timeout_secs(1200)
            .build();
        assert_eq!(model_provider.timeout_secs, 1200);
    }

    #[test]
    fn falls_back_to_default_timeout_for_zero() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("openrouter-test-credential"))
            .timeout_secs(0)
            .build();
        assert_eq!(
            model_provider.timeout_secs,
            zeroclaw_api::model_provider::BASELINE_TIMEOUT_SECS
        );
    }

    #[tokio::test]
    async fn warmup_without_key_is_noop() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(None)
            .build();
        let result = model_provider.warmup().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn chat_with_system_fails_without_key() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(None)
            .build();
        let result = model_provider
            .chat_with_system(Some("system"), "hello", "openai/gpt-4o", Some(0.2))
            .await;

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure."
        );
    }

    #[tokio::test]
    async fn chat_fails_without_key() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(None)
            .build();
        let messages = vec![ChatMessage::user("hello")];
        let request = ProviderChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "openai/gpt-4o", Some(0.2))
            .await;
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure."
        );
    }

    #[tokio::test]
    async fn chat_with_history_fails_without_key() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(None)
            .build();
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: "be concise".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "hello".into(),
            },
        ];

        let result = model_provider
            .chat_with_history(&messages, "anthropic/claude-sonnet-4", Some(0.7))
            .await;

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure."
        );
    }

    #[test]
    fn chat_request_serializes_with_system_and_user() {
        let request = OpenRouterModelProvider::build_chat_with_system_request(
            Some("You are helpful"),
            "Summarize this",
            "anthropic/claude-sonnet-4",
            Some(0.5),
            None,
        );

        let json = serde_json::to_value(&request).unwrap();
        let messages = json["messages"]
            .as_array()
            .expect("messages should serialize as an array");
        let system_parts = messages[0]["content"]
            .as_array()
            .expect("system content should use content parts");

        assert_eq!(json["model"], "anthropic/claude-sonnet-4");
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(system_parts[0]["type"], "text");
        assert_eq!(system_parts[0]["text"], "You are helpful");
        assert_eq!(system_parts[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Summarize this");
        assert_eq!(json["temperature"], 0.5);
    }

    #[tokio::test]
    async fn chat_with_history_sends_declared_images_according_to_policy() -> anyhow::Result<()> {
        use axum::{Json, Router, routing::post};
        use serde_json::{Value, json};

        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/chat/completions",
            post(|Json(body): Json<Value>| async move {
                Json(json!({"choices": [{"message": {"content": body.to_string()}}]}))
            }),
        );
        let server = zeroclaw_spawn::spawn!(async move { axum::serve(listener, app).await });
        let image = "data:image/png;base64,QUJD";
        let history = [
            ChatMessage::user("preview"),
            ChatMessage::assistant(
                json!({"tool_calls": [
                    {"id": "c1", "name": "preview", "arguments": "{}"},
                    {"id": "c2", "name": "status", "arguments": "{}"}
                ]})
                .to_string(),
            ),
            ChatMessage::tool(
                json!({"tool_call_id": "c1", "content": "ready",
                       "attachments": [{"kind": "image", "target": image}]})
                .to_string(),
            ),
            ChatMessage::tool(
                json!({"tool_call_id": "c2", "content": "queued", "attachments": []}).to_string(),
            ),
            ChatMessage::user("continue"),
        ];

        for policy in [
            ToolResultImagePolicy::Omit,
            ToolResultImagePolicy::Relocate,
            ToolResultImagePolicy::ImageUrl,
        ] {
            let provider = OpenRouterModelProvider::builder("test")
                .test_base_url(&base)
                .credential(Some("test-key"))
                .tool_result_image_policy(policy)
                .max_tokens(Some(64))
                .build();
            let echoed = provider
                .chat_with_history(&history, "test/model", Some(0.0))
                .await?;
            let body: Value = serde_json::from_str(&echoed)?;
            let native = provider
                .chat(
                    ProviderChatRequest {
                        messages: &history,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    "test/model",
                    Some(0.0),
                )
                .await?;
            let native_body: Value = serde_json::from_str(native.text.as_deref().expect("echo"))?;
            assert_eq!(
                native_body, body,
                "history and native chat must agree on the wire"
            );
            use crate::factory::FamilyProviderFactory;
            let options = crate::ModelProviderRuntimeOptions {
                tool_result_image_policy: policy,
                ..Default::default()
            };
            let config = zeroclaw_config::schema::OpenRouterModelProviderConfig::default();
            let configured = FACTORY_URL.sync_scope(base.clone(), || {
                config.create_provider("test", Some("test-key"), None, &options)
            })?;
            let tools = [
                json!({"type": "function", "function": {"name": "preview", "parameters": {"type": "object"}}}),
            ];
            let result = configured
                .chat_with_tools(&history, &tools, "test/model", Some(0.0))
                .await?;
            let sent: Value = serde_json::from_str(result.text.as_deref().expect("echo"))?;
            assert_eq!(sent["tools"][0]["function"]["name"], "preview");
            assert_eq!(
                sent["messages"], body["messages"],
                "factory and chat_with_tools must preserve the configured image policy"
            );
            assert_eq!(body["model"], "test/model");
            assert_eq!(body["max_tokens"], 64);
            assert_eq!(body["temperature"], 0.0);
            for field in ["tools", "tool_choice", "stream"] {
                assert!(body.get(field).is_none());
            }
            let messages = body["messages"].as_array().expect("wire messages");
            assert_eq!(messages[0], json!({"role": "user", "content": "preview"}));
            assert_eq!(messages[1]["tool_calls"][0]["id"], "c1");
            assert_eq!(messages[2]["role"], "tool");
            assert_eq!(messages[2]["tool_call_id"], "c1");
            assert_eq!(
                messages.len(),
                5,
                "keep both results together before the follow-up"
            );
            assert_eq!(
                messages[3],
                json!({"role": "tool", "tool_call_id": "c2", "content": "queued"})
            );
            assert_eq!(messages[4]["role"], "user");
            let content = &messages[2]["content"];
            match policy {
                ToolResultImagePolicy::Omit => {
                    assert_eq!(messages[4]["content"], "continue");
                    assert_eq!(
                        content,
                        &json!(format!("ready\n\n{TOOL_RESULT_IMAGE_OMITTED_NOTICE}"))
                    );
                    assert!(!echoed.contains(image));
                }
                ToolResultImagePolicy::Relocate => {
                    assert!(content.as_str().expect("tool text").contains("ready"));
                    let follow_up = messages[4]["content"].as_array().expect("user parts");
                    assert_eq!(follow_up.len(), 3);
                    assert_eq!(follow_up[0]["text"], "continue");
                    assert_eq!(follow_up[2]["image_url"]["url"], image);
                    assert_eq!(echoed.matches(image).count(), 1);
                }
                ToolResultImagePolicy::ImageUrl => {
                    assert_eq!(messages[4]["content"], "continue");
                    assert_eq!(content[0]["text"], "ready");
                    assert_eq!(content[1]["type"], "image_url");
                    assert_eq!(content[1]["image_url"]["url"], image);
                    assert_eq!(echoed.matches(image).count(), 1);
                }
            }
        }
        server.abort();
        Ok(())
    }

    #[test]
    fn response_deserializes_single_choice() {
        let json = r#"{"choices":[{"message":{"content":"Hi from OpenRouter"}}]}"#;

        let response: ApiChatResponse = serde_json::from_str(json).unwrap();

        assert_eq!(response.choices.len(), 1);
        assert_eq!(response.choices[0].message.content, "Hi from OpenRouter");
    }

    #[test]
    fn response_deserializes_empty_choices() {
        let json = r#"{"choices":[]}"#;

        let response: ApiChatResponse = serde_json::from_str(json).unwrap();

        assert!(response.choices.is_empty());
    }

    #[test]
    fn parse_chat_response_body_reports_sanitized_snippet() {
        let body = r#"{"choices":"invalid","api_key":"sk-test-secret-value"}"#;
        let err = OpenRouterModelProvider::parse_response_body::<ApiChatResponse>(
            "OpenRouter",
            body,
            "chat-completions",
        )
        .expect_err("payload should fail");
        let msg = err.to_string();

        assert!(msg.contains("OpenRouter API returned an unexpected chat-completions payload"));
        assert!(msg.contains("body="));
        assert!(msg.contains("[REDACTED]"));
        assert!(!msg.contains("sk-test-secret-value"));
    }

    #[test]
    fn parse_native_response_body_reports_sanitized_snippet() {
        let body = r#"{"choices":123,"api_key":"sk-another-secret"}"#;
        let err = OpenRouterModelProvider::parse_response_body::<NativeChatResponse>(
            "OpenRouter",
            body,
            "native chat",
        )
        .expect_err("payload should fail");
        let msg = err.to_string();

        assert!(msg.contains("OpenRouter API returned an unexpected native chat payload"));
        assert!(msg.contains("body="));
        assert!(msg.contains("[REDACTED]"));
        assert!(!msg.contains("sk-another-secret"));
    }

    #[tokio::test]
    async fn chat_with_tools_fails_without_key() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(None)
            .build();
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "What is the date?".into(),
        }];
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": {
                "name": "shell",
                "description": "Run a shell command",
                "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}
            }
        })];

        let result = model_provider
            .chat_with_tools(&messages, &tools, "deepseek/deepseek-chat", Some(0.5))
            .await;

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "OpenRouter API key not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure."
        );
    }

    #[test]
    fn native_response_deserializes_with_tool_calls() {
        let json = r#"{
            "choices":[{
                "message":{
                    "content":null,
                    "tool_calls":[
                        {"id":"call_123","type":"function","function":{"name":"get_price","arguments":"{\"symbol\":\"BTC\"}"}}
                    ]
                }
            }]
        }"#;

        let response: NativeChatResponse = serde_json::from_str(json).unwrap();

        assert_eq!(response.choices.len(), 1);
        let message = &response.choices[0].message;
        assert!(message.content.is_none());
        let tool_calls = message.tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id.as_deref(), Some("call_123"));
        assert_eq!(tool_calls[0].function.name, "get_price");
        assert_eq!(tool_calls[0].function.arguments, "{\"symbol\":\"BTC\"}");
    }

    #[test]
    fn native_response_deserializes_with_text_and_tool_calls() {
        let json = r#"{
            "choices":[{
                "message":{
                    "content":"I'll get that for you.",
                    "tool_calls":[
                        {"id":"call_456","type":"function","function":{"name":"shell","arguments":"{\"command\":\"date\"}"}}
                    ]
                }
            }]
        }"#;

        let response: NativeChatResponse = serde_json::from_str(json).unwrap();

        assert_eq!(response.choices.len(), 1);
        let message = &response.choices[0].message;
        assert_eq!(message.content.as_deref(), Some("I'll get that for you."));
        let tool_calls = message.tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].function.name, "shell");
    }

    #[test]
    fn parse_native_response_converts_to_chat_response() {
        let message = NativeResponseMessage {
            content: Some("Here you go.".into()),
            reasoning_content: None,
            tool_calls: Some(vec![NativeToolCall {
                id: Some("call_789".into()),
                kind: Some("function".into()),
                function: NativeFunctionCall {
                    name: "file_read".into(),
                    arguments: r#"{"path":"test.txt"}"#.into(),
                },
            }]),
        };

        let response = OpenRouterModelProvider::parse_native_response(message);

        assert_eq!(response.text.as_deref(), Some("Here you go."));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_789");
        assert_eq!(response.tool_calls[0].name, "file_read");
    }

    #[test]
    fn convert_messages_parses_assistant_tool_call_payload() {
        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: r#"{"content":"Using tool","tool_calls":[{"id":"call_abc","name":"shell","arguments":"{\"command\":\"pwd\"}"}]}"#
                .into(),
        }];

        let converted = OpenRouterModelProvider::convert_messages(&messages);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].role, "assistant");
        assert_eq!(
            converted[0]
                .content
                .as_ref()
                .and_then(|content| match content {
                    MessageContent::Text(value) => Some(value.as_str()),
                    MessageContent::Parts(_) => None,
                }),
            Some("Using tool")
        );

        let tool_calls = converted[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id.as_deref(), Some("call_abc"));
        assert_eq!(tool_calls[0].function.name, "shell");
        assert_eq!(tool_calls[0].function.arguments, r#"{"command":"pwd"}"#);
    }

    #[test]
    fn convert_messages_parses_tool_result_payload() {
        let messages = vec![ChatMessage {
            role: "tool".into(),
            content: r#"{"tool_call_id":"call_xyz","content":"done"}"#.into(),
        }];

        let converted = OpenRouterModelProvider::convert_messages(&messages);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].role, "tool");
        assert_eq!(converted[0].tool_call_id.as_deref(), Some("call_xyz"));
        assert_eq!(
            converted[0]
                .content
                .as_ref()
                .and_then(|content| match content {
                    MessageContent::Text(value) => Some(value.as_str()),
                    MessageContent::Parts(_) => None,
                }),
            Some("done")
        );
        assert!(converted[0].tool_calls.is_none());
    }

    #[test]
    fn to_message_content_converts_image_markers_to_openai_parts() {
        let content = "Describe this\n\n[IMAGE:data:image/png;base64,abcd]";
        let value =
            serde_json::to_value(OpenRouterModelProvider::to_message_content("user", content))
                .unwrap();
        let parts = value
            .as_array()
            .expect("multimodal content should be an array");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "Describe this");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,abcd");
    }

    #[test]
    fn native_response_parses_usage() {
        let json = r#"{
            "choices": [{"message": {"content": "Hello"}}],
            "usage": {"prompt_tokens": 42, "completion_tokens": 15}
        }"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let usage = resp.usage.unwrap();
        assert_eq!(usage.prompt_tokens, Some(42));
        assert_eq!(usage.completion_tokens, Some(15));
    }

    #[test]
    fn native_response_parses_without_usage() {
        let json = r#"{"choices": [{"message": {"content": "Hello"}}]}"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        assert!(resp.usage.is_none());
    }

    // ═══════════════════════════════════════════════════════════════════════
    // prompt caching: request-side serialization
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn system_message_serializes_as_content_block_with_cache_control() {
        let content = OpenRouterModelProvider::to_message_content("system", "You are helpful.");
        let json = serde_json::to_value(&content).unwrap();
        let parts = json.as_array().expect("system content should be an array");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "You are helpful.");
        assert_eq!(parts[0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn user_message_without_images_serializes_as_plain_string() {
        let content = OpenRouterModelProvider::to_message_content("user", "Hello");
        let json = serde_json::to_value(&content).unwrap();
        assert!(json.is_string(), "user content should be a plain string");
        assert_eq!(json.as_str().unwrap(), "Hello");
    }

    #[test]
    fn assistant_message_serializes_as_plain_string() {
        let content = OpenRouterModelProvider::to_message_content("assistant", "Hi there.");
        let json = serde_json::to_value(&content).unwrap();
        assert!(
            json.is_string(),
            "assistant content should be a plain string"
        );
        assert_eq!(json.as_str().unwrap(), "Hi there.");
    }

    #[test]
    fn tool_message_serializes_as_plain_string() {
        let content = OpenRouterModelProvider::to_message_content(
            "tool",
            r#"{"tool_call_id":"call_1","content":"ok"}"#,
        );
        let json = serde_json::to_value(&content).unwrap();
        assert!(json.is_string(), "tool content should be a plain string");
    }

    #[test]
    fn cache_control_absent_on_user_image_text_part() {
        let content = OpenRouterModelProvider::to_message_content(
            "user",
            "Describe this\n\n[IMAGE:data:image/png;base64,abcd]",
        );
        let json = serde_json::to_value(&content).unwrap();
        let parts = json
            .as_array()
            .expect("multimodal content should be an array");
        let text_part = &parts[0];
        assert_eq!(text_part["type"], "text");
        assert!(
            text_part.get("cache_control").is_none(),
            "cache_control should not appear on user image text parts (got {:?})",
            text_part.get("cache_control")
        );
    }

    #[test]
    fn full_native_request_serializes_system_as_blocks_user_as_string() {
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: "Be helpful".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "Hi".into(),
            },
        ];
        let native = OpenRouterModelProvider::convert_messages(&messages);
        assert_eq!(native.len(), 2);

        let sys_json = serde_json::to_value(&native[0].content).unwrap();
        let sys_parts = sys_json.as_array().expect("system content should be array");
        assert_eq!(sys_parts[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(sys_parts[0]["text"], "Be helpful");

        let user_json = serde_json::to_value(&native[1].content).unwrap();
        assert!(user_json.is_string(), "user content should be a string");
    }

    // ═══════════════════════════════════════════════════════════════════════
    // prompt caching: response-side deserialization and token mapping
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn usage_info_deserializes_prompt_tokens_details() {
        let json = r#"{
            "prompt_tokens": 25000,
            "completion_tokens": 500,
            "prompt_tokens_details": {"cached_tokens": 20000}
        }"#;
        let usage: UsageInfo = serde_json::from_str(json).unwrap();
        assert_eq!(usage.prompt_tokens, Some(25000));
        assert_eq!(usage.completion_tokens, Some(500));
        let details = usage
            .prompt_tokens_details
            .expect("prompt_tokens_details should deserialize");
        assert_eq!(details.cached_tokens, Some(20000));
    }

    #[test]
    fn usage_info_deserializes_without_prompt_tokens_details() {
        let json = r#"{"prompt_tokens": 100, "completion_tokens": 50}"#;
        let usage: UsageInfo = serde_json::from_str(json).unwrap();
        assert!(
            usage.prompt_tokens_details.is_none(),
            "absent field should deserialize to None (backward compat with providers without caching)"
        );
    }

    #[test]
    fn usage_info_deserializes_empty_prompt_tokens_details() {
        let json = r#"{
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "prompt_tokens_details": {}
        }"#;
        let usage: UsageInfo = serde_json::from_str(json).unwrap();
        let details = usage.prompt_tokens_details.unwrap();
        assert!(details.cached_tokens.is_none());
    }

    #[test]
    fn usage_info_deserializes_zero_cached_tokens_as_some_zero() {
        let json = r#"{
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "prompt_tokens_details": {"cached_tokens": 0}
        }"#;
        let usage: UsageInfo = serde_json::from_str(json).unwrap();
        let details = usage.prompt_tokens_details.unwrap();
        assert_eq!(details.cached_tokens, Some(0));
    }

    #[test]
    fn native_response_maps_cached_tokens_into_token_usage() {
        let json = r#"{
            "choices": [{"message": {"content": "Hello"}}],
            "usage": {
                "prompt_tokens": 25000,
                "completion_tokens": 500,
                "prompt_tokens_details": {"cached_tokens": 15000}
            }
        }"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let usage = resp
            .usage
            .map(|u| TokenUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
                cached_input_tokens: u.prompt_tokens_details.and_then(|d| d.cached_tokens),
                cache_creation_input_tokens: None,
                ..Default::default()
            })
            .expect("usage should be Some");
        assert_eq!(usage.input_tokens, Some(25000));
        assert_eq!(usage.output_tokens, Some(500));
        assert_eq!(usage.cached_input_tokens, Some(15000));
    }

    #[test]
    fn native_response_maps_none_when_prompt_tokens_details_absent() {
        let json = r#"{
            "choices": [{"message": {"content": "Hello"}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 50}
        }"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let usage = resp
            .usage
            .map(|u| TokenUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
                cached_input_tokens: u.prompt_tokens_details.and_then(|d| d.cached_tokens),
                cache_creation_input_tokens: None,
                ..Default::default()
            })
            .expect("usage should be Some");
        assert!(
            usage.cached_input_tokens.is_none(),
            "absent details should map to None (providers without caching are unaffected)"
        );
    }

    // ═══════════════════════════════════════════════════════════════════════
    // reasoning_content pass-through tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn parse_native_response_captures_reasoning_content() {
        let message = NativeResponseMessage {
            content: Some("answer".into()),
            reasoning_content: Some("thinking step".into()),
            tool_calls: Some(vec![NativeToolCall {
                id: Some("call_1".into()),
                kind: Some("function".into()),
                function: NativeFunctionCall {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
            }]),
        };
        let parsed = OpenRouterModelProvider::parse_native_response(message);
        assert_eq!(parsed.reasoning_content.as_deref(), Some("thinking step"));
        assert_eq!(parsed.tool_calls.len(), 1);
    }

    #[test]
    fn parse_native_response_none_reasoning_content_for_normal_model() {
        let message = NativeResponseMessage {
            content: Some("hello".into()),
            reasoning_content: None,
            tool_calls: None,
        };
        let parsed = OpenRouterModelProvider::parse_native_response(message);
        assert!(parsed.reasoning_content.is_none());
    }

    #[test]
    fn native_response_deserializes_reasoning_content() {
        let json = r#"{
            "choices":[{
                "message":{
                    "content":"answer",
                    "reasoning_content":"deep thought",
                    "tool_calls":[
                        {"id":"call_r1","type":"function","function":{"name":"shell","arguments":"{}"}}
                    ]
                }
            }]
        }"#;
        let resp: NativeChatResponse = serde_json::from_str(json).unwrap();
        let message = &resp.choices[0].message;
        assert_eq!(message.reasoning_content.as_deref(), Some("deep thought"));
    }

    #[test]
    fn convert_messages_round_trips_reasoning_content() {
        let history_json = serde_json::json!({
            "content": "I will check",
            "tool_calls": [{
                "id": "tc_1",
                "name": "shell",
                "arguments": "{}"
            }],
            "reasoning_content": "Let me think..."
        });

        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: history_json.to_string(),
        }];
        let native = OpenRouterModelProvider::convert_messages(&messages);
        assert_eq!(native.len(), 1);
        assert_eq!(
            native[0].reasoning_content.as_deref(),
            Some("Let me think...")
        );
    }

    #[test]
    fn convert_messages_no_reasoning_content_when_absent() {
        let history_json = serde_json::json!({
            "content": "I will check",
            "tool_calls": [{
                "id": "tc_1",
                "name": "shell",
                "arguments": "{}"
            }]
        });

        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: history_json.to_string(),
        }];
        let native = OpenRouterModelProvider::convert_messages(&messages);
        assert_eq!(native.len(), 1);
        assert!(native[0].reasoning_content.is_none());
    }

    #[test]
    fn convert_messages_sanitizes_invalid_tool_arguments_to_empty_object() {
        // A malformed arguments string in the assistant history must be
        // normalized to "{}" so the outbound chat-completions request doesn't
        // 400 on strict upstreams. This test pins that the openrouter call site
        // of `sanitize_tool_arguments` is wired in; the helper contract itself
        // is covered in `compatible::tests::sanitize_tool_arguments_*`.
        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: r#"{"content":"trying","tool_calls":[{"id":"call_bad","name":"shell","arguments":"{\"command\":\"rm -rf"}]}"#
                .into(),
        }];

        let converted = OpenRouterModelProvider::convert_messages(&messages);
        let tool_calls = converted[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id.as_deref(), Some("call_bad"));
        assert_eq!(tool_calls[0].function.name, "shell");
        assert_eq!(tool_calls[0].function.arguments, "{}");
    }

    #[test]
    fn convert_messages_passes_through_valid_tool_arguments() {
        // Companion regression: valid JSON object must round-trip byte-for-byte
        // so the openrouter call site cannot accidentally re-encode or strip
        // good payloads.
        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: r#"{"content":"using","tool_calls":[{"id":"call_ok","name":"shell","arguments":"{\"command\":\"pwd\"}"}]}"#
                .into(),
        }];

        let converted = OpenRouterModelProvider::convert_messages(&messages);
        let tool_calls = converted[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls[0].function.arguments, r#"{"command":"pwd"}"#);
    }

    #[test]
    fn convert_messages_rejects_non_object_tool_arguments() {
        // Strict providers (Cohere, OpenRouter auto-exacto) require a JSON
        // object for tool-call arguments. Null, arrays, strings, numbers, and
        // booleans are valid JSON but must not reach the upstream.
        let messages = vec![ChatMessage {
            role: "assistant".into(),
            content: r#"{"content":"testing","tool_calls":[{"id":"c1","name":"f","arguments":"null"},{"id":"c2","name":"g","arguments":"[]"},{"id":"c3","name":"h","arguments":"42"}]}"#
                .into(),
        }];

        let converted = OpenRouterModelProvider::convert_messages(&messages);
        let tool_calls = converted[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 3);
        for tc in tool_calls {
            assert_eq!(
                tc.function.arguments, "{}",
                "non-object arg for {} must normalize to empty object",
                tc.function.name
            );
        }
    }

    #[test]
    fn native_message_omits_reasoning_content_when_none() {
        let msg = NativeMessage {
            role: "assistant".to_string(),
            content: Some(MessageContent::Text("hi".into())),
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
            content: Some(MessageContent::Text("hi".into())),
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: Some("thinking...".to_string()),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("reasoning_content"));
        assert!(json.contains("thinking..."));
    }

    // ═══════════════════════════════════════════════════════════════════════
    // timeout_secs configuration tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn default_timeout_is_120() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .build();
        assert_eq!(model_provider.timeout_secs, 120);
    }

    #[test]
    fn timeout_secs_overrides_default() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .timeout_secs(300)
            .build();
        assert_eq!(model_provider.timeout_secs, 300);
    }

    // ═══════════════════════════════════════════════════════════════════════
    // tool name validation tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn valid_openai_tool_names() {
        assert!(is_valid_openai_tool_name("shell"));
        assert!(is_valid_openai_tool_name("file_read"));
        assert!(is_valid_openai_tool_name("web-search"));
        assert!(is_valid_openai_tool_name("Tool123"));
        assert!(is_valid_openai_tool_name("a"));
    }

    #[test]
    fn invalid_openai_tool_names() {
        assert!(!is_valid_openai_tool_name(""));
        assert!(!is_valid_openai_tool_name("mcp:server.tool"));
        assert!(!is_valid_openai_tool_name("node.js"));
        assert!(!is_valid_openai_tool_name("tool name"));
        assert!(!is_valid_openai_tool_name(
            "this_tool_name_is_way_too_long_and_exceeds_the_sixty_four_character_limit_xxxxx"
        ));
    }

    #[test]
    fn convert_tools_skips_invalid_names() {
        use zeroclaw_api::tool::ToolSpec;

        let tools = vec![
            ToolSpec::new(
                "valid_tool",
                "A valid tool",
                serde_json::json!({"type": "object"}),
            ),
            ToolSpec::new(
                "mcp:server.bad",
                "Invalid name",
                serde_json::json!({"type": "object"}),
            ),
            ToolSpec::new(
                "another-valid",
                "Also valid",
                serde_json::json!({"type": "object"}),
            ),
        ];

        let result = OpenRouterModelProvider::convert_tools(Some(&tools)).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].function.name, "valid_tool");
        assert_eq!(result[1].function.name, "another-valid");
    }

    #[test]
    fn convert_tools_preserves_skill_namespaced_names_with_double_underscore() {
        use zeroclaw_api::tool::ToolSpec;

        let tools = vec![
            // New format — must pass through.
            ToolSpec::new(
                "openrouter-spend__check_openrouter_spend",
                "Skill tool",
                serde_json::json!({"type": "object"}),
            ),
            // Old format — must still be rejected so the regression stays caught.
            ToolSpec::new(
                "openrouter-spend.check_openrouter_spend",
                "Skill tool with legacy dotted name",
                serde_json::json!({"type": "object"}),
            ),
        ];

        let result = OpenRouterModelProvider::convert_tools(Some(&tools)).unwrap();
        assert_eq!(
            result.len(),
            1,
            "only the __ form should survive convert_tools"
        );
        assert_eq!(
            result[0].function.name,
            "openrouter-spend__check_openrouter_spend"
        );
    }

    #[test]
    fn convert_tools_returns_none_when_all_invalid() {
        use zeroclaw_api::tool::ToolSpec;

        let tools = vec![ToolSpec::new(
            "mcp:bad.name",
            "Invalid",
            serde_json::json!({"type": "object"}),
        )];

        assert!(OpenRouterModelProvider::convert_tools(Some(&tools)).is_none());
    }

    #[test]
    fn extra_body_sets_value() {
        let extra = serde_json::json!({"model_provider": {"only": ["Anthropic"]}});
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .extra_body(extra.clone())
            .build();
        assert_eq!(model_provider.extra_body, Some(extra));
    }

    #[test]
    fn extra_body_none_produces_unchanged_request() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .build();
        let request = ChatRequest {
            model: "test-model".into(),
            messages: vec![],
            temperature: Some(0.5),
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
        };

        let base = serde_json::to_value(&request).unwrap();
        let merged = model_provider.merge_extra_body(&request).unwrap();
        assert_eq!(base, merged);
    }

    #[test]
    fn extra_body_empty_object_produces_unchanged_request() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .extra_body(serde_json::json!({}))
            .build();
        let request = ChatRequest {
            model: "test-model".into(),
            messages: vec![],
            temperature: Some(0.5),
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
        };

        let base = serde_json::to_value(&request).unwrap();
        let merged = model_provider.merge_extra_body(&request).unwrap();
        assert_eq!(base, merged);
    }

    #[test]
    fn extra_body_adds_new_top_level_keys() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .extra_body(serde_json::json!({"model_provider": {"only": ["Anthropic"]}}))
            .build();
        let request = ChatRequest {
            model: "test-model".into(),
            messages: vec![],
            temperature: Some(0.5),
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
        };

        let merged = model_provider.merge_extra_body(&request).unwrap();
        let obj = merged.as_object().unwrap();
        assert_eq!(
            obj.get("model_provider").unwrap(),
            &serde_json::json!({"only": ["Anthropic"]})
        );
        assert_eq!(obj.get("model").unwrap(), "test-model");
        assert_eq!(obj.get("temperature").unwrap(), 0.5);
    }

    #[test]
    fn extra_body_overrides_existing_keys() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .extra_body(serde_json::json!({"temperature": 0.9}))
            .build();
        let request = ChatRequest {
            model: "test-model".into(),
            messages: vec![],
            temperature: Some(0.5),
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
        };

        let merged = model_provider.merge_extra_body(&request).unwrap();
        let obj = merged.as_object().unwrap();
        assert_eq!(obj.get("temperature").unwrap(), 0.9);
    }

    #[test]
    fn sampling_params_serialize_and_allow_extra_body_override() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .top_p(Some(0.9))
            .top_k(Some(40))
            .min_p(Some(0.05))
            .extra_body(serde_json::json!({"top_p": 0.7}))
            .build();
        let request = ChatRequest {
            model: "test-model".into(),
            messages: vec![],
            temperature: Some(0.5),
            top_p: model_provider.top_p,
            top_k: model_provider.top_k,
            min_p: model_provider.min_p,
            max_tokens: None,
        };

        let merged = model_provider.merge_extra_body(&request).unwrap();
        assert_eq!(merged["top_p"], serde_json::json!(0.7));
        assert_eq!(merged["top_k"], serde_json::json!(40));
        assert_eq!(merged["min_p"], serde_json::json!(0.05));
    }

    #[test]
    fn extra_body_merges_at_top_level_not_nested() {
        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .extra_body(serde_json::json!({"transforms": ["middle-out"]}))
            .build();
        let request = ChatRequest {
            model: "test-model".into(),
            messages: vec![],
            temperature: Some(0.5),
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
        };

        let merged = model_provider.merge_extra_body(&request).unwrap();
        let obj = merged.as_object().unwrap();
        assert_eq!(
            obj.get("transforms").unwrap(),
            &serde_json::json!(["middle-out"])
        );
        assert!(obj.get("extra_body").is_none());
    }

    #[test]
    fn streaming_extra_body_with_nested_provider_routing() {
        let model_provider = OpenRouterModelProvider::builder("test").credential(Some("key")).extra_body(
            serde_json::json!({"model_provider": {"only": ["Anthropic"], "allow_fallbacks": false}}),
        ).build();
        let request = NativeChatRequest {
            model: "anthropic/claude-sonnet-4".into(),
            messages: vec![],
            temperature: Some(0.7),
            top_p: None,
            top_k: None,
            min_p: None,
            tools: None,
            tool_choice: None,
            max_tokens: None,
            stream: Some(true),
        };

        let merged = model_provider.merge_extra_body(&request).unwrap();
        let obj = merged.as_object().unwrap();
        let prov = obj.get("model_provider").unwrap();
        assert_eq!(prov["only"], serde_json::json!(["Anthropic"]));
        assert_eq!(prov["allow_fallbacks"], false);
        assert_eq!(obj.get("stream"), Some(&serde_json::json!(true)));
    }

    #[tokio::test]
    async fn stream_chat_rejects_non_object_extra_body_before_request() {
        use crate::traits::{ChatRequest, StreamOptions};
        use futures_util::StreamExt as _;

        let model_provider = OpenRouterModelProvider::builder("test")
            .credential(Some("key"))
            .extra_body(serde_json::json!(["invalid"]))
            .build();
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "hello".into(),
        }];

        let mut stream = model_provider.stream_chat(
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking_level: None,
                thinking: None,
            },
            "anthropic/claude-haiku-4-5",
            Some(0.0),
            StreamOptions {
                enabled: true,
                count_tokens: false,
            },
        );

        let error = stream
            .next()
            .await
            .expect("stream should yield the request-body error")
            .expect_err("non-object provider_extra should fail before the request");
        assert!(
            error
                .to_string()
                .contains("provider_extra must be a JSON object"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn abort_on_drop_cancels_long_running_task() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::time::{Duration, timeout};

        let finished = Arc::new(AtomicBool::new(false));
        let finished_clone = Arc::clone(&finished);

        let handle = zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            finished_clone.store(true, Ordering::SeqCst);
        });
        let raw_handle = handle.abort_handle();
        let guard = AbortOnDrop::new(handle.abort_handle());

        assert!(!raw_handle.is_finished());

        drop(guard);

        let cancelled = timeout(Duration::from_secs(2), async {
            loop {
                if raw_handle.is_finished() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            cancelled.is_ok(),
            "task should be aborted within 2 s of AbortOnDrop being dropped"
        );
        assert!(
            !finished.load(Ordering::SeqCst),
            "cancelled task must not have run its completion side effect"
        );
    }

    #[test]
    fn convert_messages_relocates_tool_result_image_attachments_by_default() {
        let data_uri = "data:image/png;base64,iVBORw0KGgo=";
        let messages = vec![
            ChatMessage::user("take a screenshot"),
            ChatMessage::assistant(
                r#"{"content":null,"tool_calls":[{"id":"call_shot","name":"computer_use","arguments":"{\"action\":\"screenshot\"}"}]}"#,
            ),
            ChatMessage::tool(
                serde_json::json!({
                    "tool_call_id": "call_shot",
                    "content": r#"{"action":"screenshot","width":1280,"height":800}"#,
                    "attachments": [{"kind": "image", "target": data_uri}],
                })
                .to_string(),
            ),
        ];

        let converted = OpenRouterModelProvider::convert_messages(&messages);
        assert_eq!(converted.len(), 4);
        assert_eq!(converted[2].role, "tool");
        assert_eq!(converted[2].tool_call_id.as_deref(), Some("call_shot"));
        let tool_text = serde_json::to_value(converted[2].content.as_ref().unwrap()).unwrap();
        assert!(
            tool_text
                .as_str()
                .expect("relocated tool content stays a string")
                .contains("relocated to a following user message")
        );

        assert_eq!(converted[3].role, "user");
        let user_parts = serde_json::to_value(converted[3].content.as_ref().unwrap()).unwrap();
        let parts = user_parts.as_array().expect("relocated user parts");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], data_uri);
    }

    #[test]
    fn convert_messages_honors_image_url_and_omit_tool_result_policies() {
        let data_uri = "data:image/png;base64,iVBORw0KGgo=";
        let messages = vec![ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": "call_shot",
                "content": "screenshot captured",
                "attachments": [{"kind": "image", "target": data_uri}],
            })
            .to_string(),
        )];

        let inline = OpenRouterModelProvider::convert_messages_with_policy(
            &messages,
            ToolResultImagePolicy::ImageUrl,
        );
        assert_eq!(inline.len(), 1);
        assert_eq!(inline[0].role, "tool");
        let parts = serde_json::to_value(inline[0].content.as_ref().unwrap()).unwrap();
        let parts = parts.as_array().expect("inline tool image parts");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], data_uri);

        let omitted = OpenRouterModelProvider::convert_messages_with_policy(
            &messages,
            ToolResultImagePolicy::Omit,
        );
        assert_eq!(omitted.len(), 1);
        assert_eq!(omitted[0].role, "tool");
        let text = serde_json::to_value(omitted[0].content.as_ref().unwrap()).unwrap();
        assert!(
            text.as_str()
                .expect("omitted tool content is text")
                .contains(TOOL_RESULT_IMAGE_OMITTED_NOTICE)
        );
    }

    #[test]
    fn convert_messages_never_promotes_body_markers_on_tool_result() {
        let body = "file mentions [IMAGE:data:image/png;base64,QUJD] in prose";
        let messages = vec![ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": "call_read",
                "content": body,
                "attachments": [],
            })
            .to_string(),
        )];

        let converted = OpenRouterModelProvider::convert_messages(&messages);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].role, "tool");
        let value = serde_json::to_value(converted[0].content.as_ref().unwrap()).unwrap();
        assert_eq!(value.as_str(), Some(body));
    }
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;
    use crate::bounded::tests as fixture;

    #[tokio::test]
    async fn openrouter_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::CHAT_OK),
            fixture::Reply::json(200, fixture::CHAT_OK),
        ])
        .await;
        let provider = OpenRouterModelProvider::builder("fixture")
            .credential(Some("fixture-key"))
            .build();
        fixture::assert_two_requests(&provider, &server).await;
    }
}

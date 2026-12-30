use crate::ModelProviderRuntimeOptions;
use crate::auth::AuthService;
use crate::auth::openai_oauth::extract_account_id_from_jwt;
use crate::dispatch::{AttemptUsageOutcome, InvalidUsageReason, accounting};
use crate::multimodal;
use crate::stream_guard::AbortOnDrop;
use crate::traits::{
    ChatMessage, ChatRequest as ProviderChatRequest, ChatResponse as ProviderChatResponse,
    ModelProvider, ProviderCapabilities, StreamChunk, StreamError, StreamEvent, StreamOptions,
    StreamResult, TokenUsage, ToolCall as ProviderToolCall,
};
use anyhow::Context;
use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use zeroclaw_api::tool::ToolSpec;

mod catalog;
pub mod search;
pub mod usage;

const DEFAULT_CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const DEFAULT_CODEX_INSTRUCTIONS: &str =
    "You are ZeroClaw, a concise and helpful coding assistant.";
/// OpenAI Codex speaks the "responses" wire protocol, not chat_completions.
const WIRE_API: &str = "responses";
const RESPONSES_HISTORY_PROVIDER: &str = "openai_codex";
const RESPONSES_HISTORY_KIND: &str = "responses_output_items";
/// Domain-separation tag for the keyed conversation digest sent as the prompt
/// cache key.
const PROMPT_CACHE_KEY_DOMAIN: &str = "zeroclaw.openai_codex.prompt_cache_key.v1";
const CRON_CACHE_KEY_DOMAIN: &str = "zeroclaw.openai_codex.cron_turn.v1";

#[derive(Clone)]
pub struct OpenAiCodexModelProvider {
    /// `[providers.models.<family>.<alias>]` config-key alias.
    alias: String,
    auth: AuthService,
    auth_profile_override: Option<String>,
    responses_url: String,
    custom_endpoint: bool,
    gateway_api_key: Option<String>,
    reasoning_effort: Option<String>,
    reasoning_surface: Option<super::openai_reasoning::ReasoningSurface>,
    reasoning_catalog: catalog::ReasoningCatalog,
    /// The configured `[multimodal]` policy.
    ///
    /// This provider normalizes image markers on its own boundary, and that
    /// normalization decodes pixels and applies `max_images` /
    /// `max_image_size_mb`. Holding the configured policy keeps the boundary
    /// pass on the same rules the runtime already applied instead of silently
    /// reverting to defaults and re-trimming an accepted history.
    multimodal: zeroclaw_config::schema::MultimodalConfig,
    nat64_prefixes: Vec<String>,
    /// Configured `timeout_secs`. Codex requests always stream, so it only
    /// raises the read-idle bound above the 300 s floor; see
    /// [`crate::stream_idle_timeout`].
    timeout_secs: u64,
}

impl OpenAiCodexModelProvider {
    async fn request_reasoning_effort(
        &self,
        model: &str,
        level: Option<zeroclaw_api::model_provider::ThinkingLevel>,
        has_tools: bool,
        call: super::openai_reasoning::ReasoningCall,
        creds: &ResolvedCodexCredentials,
        turn_effort: Option<&'static str>,
    ) -> String {
        let catalog_efforts = if level.is_some()
            && !self.custom_endpoint
            && self.reasoning_surface
                == Some(super::openai_reasoning::ReasoningSurface::Subscription)
            && let Some(account_id) = creds.account_id.as_deref()
        {
            self.reasoning_catalog
                .efforts(model, account_id, &creds.bearer_token)
                .await
        } else {
            None
        };
        let fallback =
            resolve_reasoning_effort(model, turn_effort.or(self.reasoning_effort.as_deref()));
        super::openai_reasoning::ReasoningContext {
            surface: self.reasoning_surface,
            api: super::openai_reasoning::ReasoningApi::Responses,
            alias: &self.alias,
            model,
            has_tools,
            custom_endpoint: self.custom_endpoint,
            call,
        }
        .resolve_with_catalog(
            level,
            self.reasoning_effort.as_deref(),
            Some(&fallback),
            catalog_efforts.as_deref(),
        )
        .map(|effort| effort.as_str().to_owned())
        .unwrap_or(fallback)
    }
}

#[derive(Debug, Serialize)]
struct ResponsesRequest {
    model: String,
    input: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    store: bool,
    stream: bool,
    text: ResponsesTextOptions,
    reasoning: ResponsesReasoningOptions,
    include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ResponsesToolSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesToolSpec {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) description: String,
    /// `Arc`-shared with the tool registry's stored schema — serialized
    /// transparently, never deep-cloned per request
    pub(crate) parameters: std::sync::Arc<Value>,
    pub(crate) strict: bool,
}

#[derive(Debug, Serialize)]
struct ResponsesTextOptions {
    verbosity: String,
}

#[derive(Debug, Serialize)]
struct ResponsesReasoningOptions {
    effort: String,
    summary: String,
}

#[derive(Debug, Deserialize)]
struct ResponsesResponse {
    #[serde(default)]
    output: Vec<Value>,
    #[serde(default)]
    output_text: Option<String>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present_responses_status")]
    status: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    incomplete_details: Option<Value>,
}

pub(super) fn deserialize_present_responses_status<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

pub(super) fn responses_status_error(
    status: Option<&Value>,
    error: Option<&Value>,
    incomplete_details: Option<&Value>,
) -> Option<ResponsesStreamApiError> {
    let status = status?;
    if status.as_str() == Some("completed") {
        return None;
    }
    Some(ResponsesStreamApiError(responses_failure_message(
        error,
        incomplete_details,
    )))
}

fn responses_failure_message(error: Option<&Value>, incomplete_details: Option<&Value>) -> String {
    first_nonempty(
        error
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str),
    )
    .or_else(|| {
        first_nonempty(
            incomplete_details
                .and_then(|value| value.get("reason"))
                .and_then(Value::as_str),
        )
    })
    .map_or_else(
        || "response did not complete".into(),
        |reason| super::sanitize_api_error(&reason),
    )
}

/// Recover independent billing and terminal status when strict decoding fails.
/// Both callers invoke this only in a scoped String attempt.
pub(super) fn observe_rejected_responses_json(body: &str) -> Option<ResponsesStreamApiError> {
    let wire: Value = serde_json::from_str(body).ok()?;
    crate::dispatch::accounting::observe_responses_string_usage(wire.get("usage"));
    responses_status_error(
        wire.get("status"),
        wire.get("error"),
        wire.get("incomplete_details"),
    )
}

pub(super) async fn responses_api_error(
    provider: &str,
    response: reqwest::Response,
) -> anyhow::Error {
    if !crate::dispatch::accounting::string_usage_observation_enabled() {
        return super::api_error(provider, response).await;
    }
    let status = response.status();
    let body = match response.text().await {
        Ok(body) => {
            let _ = observe_rejected_responses_json(&body);
            crate::dispatch::accounting::finish_current_string_attempt_after_completed_response();
            body
        }
        Err(_) => "<failed to read model_provider error body>".to_string(),
    };
    super::api_error_from_parts(provider, status, &body)
}

#[derive(Debug, Default)]
pub(crate) struct ResponsesStreamState {
    capture_failure: bool,
    saw_output: bool,
    response_id: Option<String>,
    ambiguous_identity: bool,
    awaiting_terminal: bool,
    failure_usage: Option<FailureBill>,
    pub(crate) saw_text_delta: bool,
    pub(crate) saw_completion: bool,
    pub(crate) text_accumulator: String,
    pub(crate) fallback_text: Option<String>,
    pub(crate) tool_calls: HashMap<String, PendingToolCall>,
    pub(crate) emitted_tool_call_ids: HashSet<String>,
    pub(crate) collected_tool_calls: Vec<ProviderToolCall>,
    pub(crate) output_items: Vec<Value>,
    pub(crate) usage: Option<TokenUsage>,
}

type FailureBill = Result<AttemptUsageOutcome, &'static str>;

fn failure_warning(result: Option<&FailureBill>) -> Option<Value> {
    let reason = recovery_issue(result?)?;
    Some(::serde_json::json!({"phase":"failure_usage","reason":reason}))
}

fn recovery_issue(result: &FailureBill) -> Option<&'static str> {
    match result {
        Err(reason) => Some(reason),
        Ok(AttemptUsageOutcome::Missing) => Some("empty_counters"),
        Ok(AttemptUsageOutcome::Invalid {
            reason: InvalidUsageReason::MissingInput | InvalidUsageReason::MissingOutput,
            ..
        }) => Some("partial_counters"),
        Ok(AttemptUsageOutcome::Invalid { .. }) => Some("invalid_usage"),
        Ok(AttemptUsageOutcome::OutcomeUnknown { .. }) => Some("unknown_usage"),
        Ok(AttemptUsageOutcome::Complete(_) | AttemptUsageOutcome::RejectedBeforeGeneration) => {
            None
        }
    }
}

impl ResponsesStreamState {
    pub(super) fn with_failure_capture() -> Self {
        Self {
            capture_failure: true,
            ..Self::default()
        }
    }

    // Observe billing evidence only. Recovery must not publish post-error output.
    fn observe_evidence(&mut self, event: &Value, wire: &str, kind: &str) {
        // Progress cannot supersede a bill or describe a terminal response.
        let contradictory = !matches!(
            kind,
            "response.failed" | "response.incomplete" | "response.completed" | "response.done"
        ) && (event
            .pointer("/response/status")
            .is_some_and(|s| !matches!(s.as_str(), Some("queued" | "in_progress")))
            || event
                .pointer("/response/usage")
                .is_some_and(|v| !v.is_null()));
        if kind.trim().is_empty()
            || kind.trim() != kind
            || event.get("response").is_some_and(|r| !r.is_object())
            || contradictory
            || !unambiguous_response_fields(wire)
        {
            self.ambiguous_identity = true;
        }
        for value in [event.pointer("/response/id"), event.get("response_id")]
            .into_iter()
            .flatten()
        {
            if let Some(id) = value.as_str().filter(|s| !s.trim().is_empty()) {
                let first = self.response_id.get_or_insert_with(|| id.to_owned());
                self.ambiguous_identity |= first != id;
            } else {
                self.ambiguous_identity = true;
            }
        }
        if kind.starts_with("response.")
            && !matches!(
                kind,
                "response.created"
                    | "response.in_progress"
                    | "response.queued"
                    | "response.failed"
                    | "response.incomplete"
            )
        {
            self.saw_output = true;
        }
        self.saw_output |= event.pointer("/response/output").is_some_and(|v| {
            !v.is_null() && !matches!(v.as_array(), Some(items) if items.is_empty())
        }) || event
            .pointer("/response/output_text")
            .is_some_and(|v| !v.is_null() && v != "");
    }

    fn terminal_usage(&self, event: &Value, kind: &str) -> FailureBill {
        if self.saw_completion {
            return Err("unexpected_completion");
        }
        if self.ambiguous_identity {
            return Err("ambiguous_envelope");
        }
        let response = event
            .get("response")
            .filter(|r| r.is_object())
            .ok_or("malformed_event")?;
        if response
            .get("status")
            .is_some_and(|s| s.as_str() != kind.strip_prefix("response."))
        {
            return Err("invalid_status");
        }
        let raw = response.get("usage").ok_or("absent_counters")?;
        let outcome = accounting::project_string_usage_fields(
            Some(raw),
            "input_tokens",
            "output_tokens",
            Some("input_tokens_details"),
        )
        .ok_or("absent_counters")?;
        let AttemptUsageOutcome::Complete(ref usage) = outcome else {
            return Ok(outcome);
        };
        let input = usage.input_tokens.ok_or("partial_counters")?;
        let output = usage.output_tokens.ok_or("partial_counters")?;
        let invalid_total = raw
            .get("total_tokens")
            .is_some_and(|total| total.as_u64() != input.checked_add(output));
        let invalid_details = raw.get("output_tokens_details").is_some_and(|details| {
            !details.is_null()
                && (!details.is_object()
                    || details
                        .get("reasoning_tokens")
                        .is_some_and(|n| !matches!(n.as_u64(), Some(count) if count <= output)))
        });
        if invalid_total || invalid_details || (output == 0 && self.saw_output) {
            return Ok(AttemptUsageOutcome::Invalid {
                observed: usage.clone(),
                reason: InvalidUsageReason::MalformedUsage,
            });
        }
        // Only explicit counters on an unsuccessful terminal event can
        // establish zero here. An overload or an empty body cannot.
        if input == 0 && output == 0 {
            return Ok(AttemptUsageOutcome::RejectedBeforeGeneration);
        }
        Ok(outcome)
    }

    pub(super) async fn failure_outcome<B: AsRef<[u8]>, E>(
        &mut self,
        remaining: &str,
        pending_utf8: &[u8],
        stream: &mut (impl futures_util::Stream<Item = Result<B, E>> + Unpin),
    ) -> Option<AttemptUsageOutcome> {
        let result = self.failure_bill(remaining, pending_utf8, stream).await;
        if let Some(attrs) = failure_warning(result.as_ref()) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Provider)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(attrs),
                "OpenAI Responses failure usage unavailable or invalid"
            );
        }
        result?.ok()
    }

    async fn failure_bill<B: AsRef<[u8]>, E>(
        &mut self,
        remaining: &str,
        pending_utf8: &[u8],
        stream: &mut (impl futures_util::Stream<Item = Result<B, E>> + Unpin),
    ) -> Option<FailureBill> {
        // Decode errors on completed responses use ordinary usage observation.
        if !self.awaiting_terminal {
            return self.failure_usage.take();
        }
        Some(if self.saw_completion {
            Err("unexpected_completion")
        } else if self.ambiguous_identity {
            Err("ambiguous_envelope")
        } else {
            self.scan_failure_tail(remaining, pending_utf8, stream)
                .await
        })
    }

    /// Inspect only bounded failure evidence after an error, never replay the call.
    async fn scan_failure_tail<B: AsRef<[u8]>, E>(
        &mut self,
        remaining: &str,
        pending_utf8: &[u8],
        stream: &mut (impl futures_util::Stream<Item = Result<B, E>> + Unpin),
    ) -> FailureBill {
        const LIMIT: usize = 1024 * 1024;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut tail = remaining
            .get(..remaining.floor_char_boundary(LIMIT))
            .ok_or("invalid_frame_offset")?
            .to_owned();
        let mut bytes = Vec::new();
        let mut exhausted = remaining.len() >= LIMIT;
        if !exhausted {
            bytes.extend_from_slice(&pending_utf8[..pending_utf8.len().min(LIMIT - tail.len())]);
        }
        let mut frames = ResponsesSseFrames::default();
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err("timeout");
            }
            let (valid, invalid) = match std::str::from_utf8(&bytes) {
                Ok(s) => (s, false),
                Err(err) => (
                    std::str::from_utf8(&bytes[..err.valid_up_to()]).map_err(|_| "invalid_utf8")?,
                    err.error_len().is_some(),
                ),
            };
            tail.push_str(valid);
            bytes.drain(..valid.len());
            while let Some(frame) = frames.next(&tail).map_err(|_| "invalid_frame_offset")? {
                if tokio::time::Instant::now() >= deadline {
                    return Err("timeout");
                }
                if !has_sse_data_field(frame) {
                    continue;
                }
                let data = frame
                    .split(['\n', '\r'])
                    .filter_map(|s| s.strip_prefix("data:"))
                    .collect::<Vec<_>>()
                    .join("\n");
                if data.trim() == "[DONE]" {
                    return Err("done_without_usage");
                }
                let event: Value = serde_json::from_str(&data).map_err(|_| "malformed_event")?;
                let kind = event
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("malformed_event")?;
                self.observe_evidence(&event, &data, kind);
                if self.ambiguous_identity {
                    return Err("ambiguous_envelope");
                }
                match kind {
                    "response.failed" | "response.incomplete" => {
                        return self.terminal_usage(&event, kind);
                    }
                    "response.completed" | "response.done" => return Err("unexpected_completion"),
                    _ => {}
                }
            }
            if invalid {
                return Err("invalid_utf8");
            }
            if exhausted || tail.len() + bytes.len() == LIMIT {
                return Err("byte_limit");
            }
            match tokio::time::timeout_at(deadline, stream.next())
                .await
                .map_err(|_| "timeout")?
            {
                None if !bytes.is_empty() => return Err("invalid_utf8"),
                None => {
                    let rest = frames
                        .remaining(&tail)
                        .map_err(|_| "invalid_frame_offset")?;
                    return Err(if rest.is_empty() {
                        "stream_closed"
                    } else {
                        "incomplete_frame"
                    });
                }
                Some(Err(_)) => return Err("read_error"),
                Some(Ok(chunk)) => {
                    let chunk = chunk.as_ref();
                    let room = LIMIT - tail.len() - bytes.len();
                    exhausted = chunk.len() > room;
                    bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct PendingToolCall {
    pub(crate) item_id: Option<String>,
    pub(crate) call_id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) arguments: String,
}

#[derive(Debug, Default)]
pub(crate) struct ResponsesTurnResult {
    pub(crate) text: Option<String>,
    pub(crate) tool_calls: Vec<ProviderToolCall>,
    pub(crate) reasoning_content: Option<String>,
    pub(crate) usage: Option<TokenUsage>,
}

impl OpenAiCodexModelProvider {
    pub fn new(
        alias: &str,
        options: &ModelProviderRuntimeOptions,
        gateway_api_key: Option<&str>,
    ) -> anyhow::Result<Self> {
        let state_dir = options
            .zeroclaw_dir
            .clone()
            .unwrap_or_else(default_zeroclaw_dir);
        let auth = AuthService::new(&state_dir, options.secrets_encrypt);
        let responses_url = resolve_responses_url(options)?;

        Ok(Self {
            alias: alias.to_string(),
            auth,
            auth_profile_override: options.auth_profile_override.clone(),
            custom_endpoint: !is_default_responses_url(&responses_url),
            responses_url,
            gateway_api_key: gateway_api_key.map(ToString::to_string),
            reasoning_effort: options.reasoning_effort.clone(),
            reasoning_surface: None,
            reasoning_catalog: catalog::ReasoningCatalog::default(),
            multimodal: options.multimodal.clone(),
            nat64_prefixes: options.nat64_prefixes.clone(),
            timeout_secs: options.provider_timeout_secs.unwrap_or(0),
        })
    }

    pub(crate) fn with_reasoning_surface(
        mut self,
        surface: super::openai_reasoning::ReasoningSurface,
    ) -> Self {
        self.reasoning_surface = Some(surface);
        self
    }

    /// Read-idle bound for this provider's requests:
    /// `max(STREAM_IDLE_TIMEOUT, timeout_secs)`.
    fn stream_idle_bound(&self) -> crate::StreamIdleBound {
        crate::stream_idle_timeout(self.timeout_secs)
    }

    /// Cache-affinity key for one cron turn or the calling conversation.
    /// Absent outside either scope, on a custom endpoint, or without an install key.
    ///
    /// The Codex backend picks a prompt cache per request unless the request
    /// says which conversation it belongs to. A tool loop re-sends the same
    /// prefix every few seconds, so without that identity a large share of
    /// those calls land on a cache that has never seen the prefix and are
    /// billed as uncached input. The key is sent the way the Codex CLI sends
    /// its session identity: as `prompt_cache_key` in the body and as the
    /// `session-id` header.
    ///
    /// The value is derived from the conversation scope with the install
    /// secret, so it is neither the scope nor something the backend can test a
    /// guessed scope against; see [`crate::conversation_affinity`]. It is sent
    /// only to the ChatGPT Codex backend: an operator-configured endpoint has
    /// not been shown to accept the extra field, and has no claim on a
    /// per-conversation identifier.
    ///
    /// The scope is a task-local that does not cross a spawn, so the streaming
    /// path must call this before entering `zeroclaw_spawn::spawn!`.
    fn prompt_cache_key(&self) -> Option<String> {
        if self.custom_endpoint {
            return None;
        }
        if let Some(turn) = crate::dispatch::cron_turn() {
            if turn.trim().is_empty() {
                return None;
            }
            return crate::conversation_affinity::keyed_token(
                self.auth.install_secrets(),
                CRON_CACHE_KEY_DOMAIN,
                &turn,
            );
        }
        let scope = crate::conversation_affinity::scope()?;
        crate::conversation_affinity::keyed_token(
            self.auth.install_secrets(),
            PROMPT_CACHE_KEY_DOMAIN,
            &scope,
        )
    }

    fn http_client(&self) -> Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_read_timeout(
            "model_provider.openai",
            self.stream_idle_bound().duration().as_secs(),
            10,
        )
    }
}

fn default_zeroclaw_dir() -> PathBuf {
    directories::UserDirs::new().map_or_else(
        || PathBuf::from(".zeroclaw"),
        |dirs| dirs.home_dir().join(".zeroclaw"),
    )
}

/// Why an endpoint override was rejected. Carries no part of the input, so it
/// is safe to surface from paths that must not echo configured URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponsesUrlError {
    Empty,
    InvalidUrl,
    UnsupportedScheme,
}

/// Normalize an endpoint override into a responses URL without logging or
/// echoing the input.
pub(crate) fn normalize_responses_url(base_or_endpoint: &str) -> Result<String, ResponsesUrlError> {
    let candidate = base_or_endpoint.trim();
    if candidate.is_empty() {
        return Err(ResponsesUrlError::Empty);
    }

    let mut parsed = reqwest::Url::parse(candidate).map_err(|_| ResponsesUrlError::InvalidUrl)?;

    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err(ResponsesUrlError::UnsupportedScheme),
    }

    let path = parsed.path().trim_end_matches('/');
    if !path.ends_with("/responses") {
        let with_suffix = if path.is_empty() || path == "/" {
            "/responses".to_string()
        } else {
            format!("{path}/responses")
        };
        parsed.set_path(&with_suffix);
    }

    parsed.set_query(None);
    parsed.set_fragment(None);

    Ok(parsed.to_string())
}

fn build_responses_url(base_or_endpoint: &str) -> anyhow::Result<String> {
    normalize_responses_url(base_or_endpoint).map_err(|err| match err {
        ResponsesUrlError::Empty => {
            anyhow::Error::msg("OpenAI Codex endpoint override cannot be empty")
        }
        ResponsesUrlError::InvalidUrl => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"candidate": base_or_endpoint.trim()})),
                "openai_codex: endpoint override is not a valid URL"
            );
            anyhow::Error::msg("OpenAI Codex endpoint override must be a valid URL")
        }
        ResponsesUrlError::UnsupportedScheme => {
            anyhow::Error::msg("OpenAI Codex endpoint override must use http:// or https://")
        }
    })
}

fn resolve_responses_url(options: &ModelProviderRuntimeOptions) -> anyhow::Result<String> {
    if let Some(api_url) = options
        .provider_api_url
        .as_deref()
        .and_then(|value| first_nonempty(Some(value)))
    {
        return build_responses_url(&api_url);
    }

    Ok(DEFAULT_CODEX_RESPONSES_URL.to_string())
}

fn canonical_endpoint(url: &str) -> Option<(String, String, u16, String)> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    let path = parsed.path().trim_end_matches('/').to_string();
    Some((parsed.scheme().to_ascii_lowercase(), host, port, path))
}

pub(crate) fn is_default_responses_url(url: &str) -> bool {
    canonical_endpoint(url) == canonical_endpoint(DEFAULT_CODEX_RESPONSES_URL)
}

pub(crate) fn first_nonempty(text: Option<&str>) -> Option<String> {
    text.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn normalize_model_id(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

pub(crate) fn has_turn_tools(tools: Option<&Vec<ResponsesToolSpec>>) -> bool {
    tools.as_ref().is_some_and(|t| !t.is_empty())
}

pub(crate) fn convert_tools(tools: Option<&[ToolSpec]>) -> Option<Vec<ResponsesToolSpec>> {
    let items = tools?;
    if items.is_empty() {
        return None;
    }

    Some(
        items
            .iter()
            .map(|tool| ResponsesToolSpec {
                kind: "function".to_string(),
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: std::sync::Arc::clone(&tool.parameters),
                strict: false,
            })
            .collect(),
    )
}

fn response_message_item(role: &str, content: Vec<Value>) -> Value {
    serde_json::json!({
        "type": "message",
        "role": role,
        "content": content,
    })
}

fn legacy_tool_output_message(content: &str) -> Value {
    response_message_item(
        "user",
        vec![serde_json::json!({
            "type": "input_text",
            "text": format!("Legacy tool output without call_id:\n{content}"),
        })],
    )
}

fn response_item_type(item: &Value) -> Option<&str> {
    item.get("type").and_then(Value::as_str)
}

fn is_replayable_responses_output_item(item: &Value) -> bool {
    matches!(
        response_item_type(item),
        Some("message" | "reasoning" | "function_call")
    )
}

fn encode_responses_history_items(output_items: &[Value], has_tool_calls: bool) -> Option<String> {
    if !has_tool_calls {
        return None;
    }

    let replay_items = output_items
        .iter()
        .filter(|item| is_replayable_responses_output_item(item))
        .cloned()
        .collect::<Vec<_>>();

    if !replay_items
        .iter()
        .any(|item| response_item_type(item) == Some("function_call"))
    {
        return None;
    }

    serde_json::to_string(&serde_json::json!({
        "provider": RESPONSES_HISTORY_PROVIDER,
        "kind": RESPONSES_HISTORY_KIND,
        "items": replay_items,
    }))
    .ok()
}

fn decode_responses_history_items(reasoning_content: &str) -> Option<Vec<Value>> {
    let value = serde_json::from_str::<Value>(reasoning_content).ok()?;
    if value.get("provider").and_then(Value::as_str) != Some(RESPONSES_HISTORY_PROVIDER)
        || value.get("kind").and_then(Value::as_str) != Some(RESPONSES_HISTORY_KIND)
    {
        return None;
    }

    let items = value
        .get("items")
        .and_then(Value::as_array)?
        .iter()
        .filter(|item| is_replayable_responses_output_item(item))
        .cloned()
        .collect::<Vec<_>>();

    (!items.is_empty()).then_some(items)
}

/// Build a single Responses-API `function_call` input item from a parsed
/// `ProviderToolCall`. The `arguments` field is routed through the shared
/// `sanitize_tool_arguments` helper so the openai_codex call site inherits
/// the same malformed-JSON → `"{}"` contract as the other four typed
/// providers. Factored out so the call-site behavior is testable without
/// running the full input builder.
pub(crate) fn build_function_call_item(call: ProviderToolCall) -> Value {
    let name = call.name;
    serde_json::json!({
        "type": "function_call",
        "call_id": call.id,
        "name": name,
        "arguments": crate::compatible::sanitize_tool_arguments(&name, &call.arguments),
    })
}

fn responses_tool_output(value: &Value) -> Value {
    let Some(text) = value.get("content").and_then(Value::as_str) else {
        return Value::String(String::new());
    };
    let mut images: Vec<Value> =
        zeroclaw_api::tool_carrier::native_attachments(value.get("attachments"))
            .into_iter()
            .flatten()
            .filter(|marker| marker.kind == zeroclaw_api::media::MarkerKind::Image)
            .map(|marker| {
                serde_json::json!({
                    "type": "input_image",
                    "image_url": marker.target,
                })
            })
            .collect();
    if images.is_empty() {
        return Value::String(text.to_string());
    }
    if !text.is_empty() {
        images.insert(0, serde_json::json!({"type": "input_text", "text": text}));
    }
    Value::Array(images)
}

/// True for OpenAI `gpt-6.2` and newer, bare or with an exact `openai/`,
/// `openai.` or `<region>.openai.` qualifier. Anything else, including
/// unknown or stacked qualifiers, keeps the legacy `instructions` shape.
fn uses_developer_prompt_input(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    let id = if let Some(rest) = lower.strip_prefix("openai/") {
        rest
    } else if let Some(rest) = lower.strip_prefix("openai.") {
        rest
    } else if let Some((region, rest)) = lower.split_once(".openai.")
        && !region.is_empty()
        && region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        rest
    } else {
        lower.as_str()
    };
    let Some(version) = id.strip_prefix("gpt-") else {
        return false;
    };
    let (Some(major), rest) = split_leading_number(version) else {
        return false;
    };
    let (minor, rest) = match rest.strip_prefix('.') {
        Some(after) => match split_leading_number(after) {
            (Some(minor), rest) => (Some(minor), rest),
            (None, _) => return false,
        },
        None => (None, rest),
    };
    if !(rest.is_empty() || rest.starts_with('-')) {
        return false;
    }
    match major {
        0..=5 => false,
        6 => minor.is_some_and(|minor| minor >= 2),
        _ => true,
    }
}

fn split_leading_number(text: &str) -> (Option<u32>, &str) {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    match text.split_at_checked(end) {
        Some((digits, rest)) => (digits.parse().ok(), rest),
        None => (None, text),
    }
}

/// Convert chat history to Responses `(instructions, input)`.
///
/// For GPT-6.2+ the joined system prompt becomes a leading developer message
/// in `input` (cacheable prefix) and `instructions` is `None`; an empty prompt
/// emits neither. Other models keep top-level `instructions`.
pub(crate) fn build_responses_input(
    messages: &[ChatMessage],
    model: &str,
) -> (Option<String>, Vec<Value>) {
    let mut system_parts: Vec<&str> = Vec::new();
    let mut input: Vec<Value> = Vec::new();

    for msg in messages {
        match msg.role.as_str() {
            "system" => system_parts.push(&msg.content),
            "user" => {
                let (cleaned_text, image_refs) =
                    multimodal::parse_user_message_image_refs(&msg.content);

                let mut content_items = Vec::new();

                if !cleaned_text.trim().is_empty() {
                    content_items.push(serde_json::json!({
                        "type": "input_text",
                        "text": cleaned_text,
                    }));
                }

                for image_ref in image_refs {
                    content_items.push(serde_json::json!({
                        "type": "input_image",
                        "image_url": image_ref,
                    }));
                }

                if content_items.is_empty() {
                    content_items.push(serde_json::json!({
                        "type": "input_text",
                        "text": "",
                    }));
                }

                input.push(response_message_item("user", content_items));
            }
            "assistant" => {
                if let Ok(value) = serde_json::from_str::<Value>(&msg.content)
                    && let Some(tool_calls_value) = value.get("tool_calls")
                    && let Ok(parsed_calls) =
                        serde_json::from_value::<Vec<ProviderToolCall>>(tool_calls_value.clone())
                {
                    let content = value
                        .get("content")
                        .and_then(Value::as_str)
                        .filter(|content| !content.trim().is_empty());
                    let responses_history_items = value
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .and_then(decode_responses_history_items);

                    if let Some(items) = responses_history_items {
                        if let Some(content) = content
                            && !items
                                .iter()
                                .any(|item| response_item_type(item) == Some("message"))
                        {
                            input.push(response_message_item(
                                "assistant",
                                vec![serde_json::json!({
                                    "type": "output_text",
                                    "text": content,
                                })],
                            ));
                        }

                        input.extend(items);
                        continue;
                    }

                    if let Some(content) = value
                        .get("content")
                        .and_then(Value::as_str)
                        .filter(|content| !content.trim().is_empty())
                    {
                        input.push(response_message_item(
                            "assistant",
                            vec![serde_json::json!({
                                "type": "output_text",
                                "text": content,
                            })],
                        ));
                    }

                    for call in parsed_calls {
                        input.push(build_function_call_item(call));
                    }
                } else if !msg.content.trim().is_empty() {
                    input.push(response_message_item(
                        "assistant",
                        vec![serde_json::json!({
                            "type": "output_text",
                            "text": msg.content,
                        })],
                    ));
                }
            }
            "tool" => {
                if let Ok(value) = serde_json::from_str::<Value>(&msg.content) {
                    if let Some(call_id) = value
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .and_then(|id| first_nonempty(Some(id)))
                    {
                        input.push(serde_json::json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": responses_tool_output(&value),
                        }));
                    } else if !msg.content.trim().is_empty() {
                        input.push(legacy_tool_output_message(&msg.content));
                    }
                } else if !msg.content.trim().is_empty() {
                    input.push(legacy_tool_output_message(&msg.content));
                }
            }
            _ => {}
        }
    }

    let instructions = if system_parts.is_empty() {
        DEFAULT_CODEX_INSTRUCTIONS.to_string()
    } else {
        system_parts.join("\n\n")
    };

    if uses_developer_prompt_input(model) {
        if !instructions.is_empty() {
            input.insert(
                0,
                response_message_item(
                    "developer",
                    vec![serde_json::json!({
                        "type": "input_text",
                        "text": instructions,
                    })],
                ),
            );
        }
        return (None, input);
    }

    (Some(instructions), input)
}

fn clamp_reasoning_effort(model: &str, effort: &str) -> String {
    let id = normalize_model_id(model);
    // gpt-5-codex currently supports only low|medium|high.
    if id == "gpt-5-codex" {
        return match effort {
            "low" | "medium" | "high" => effort.to_string(),
            "minimal" => "low".to_string(),
            _ => "high".to_string(),
        };
    }
    if id == "gpt-5.1-codex-mini" {
        return if effort == "high" || effort == "xhigh" {
            "high".to_string()
        } else {
            "medium".to_string()
        };
    }
    // Only GPT-5 base models keep `minimal`; other models require at least `low`.
    if effort == "minimal"
        && !((id == "gpt-5" || id.starts_with("gpt-5-")) && !id.contains("codex"))
    {
        return "low".to_string();
    }
    if id.starts_with("gpt-5-codex") && effort == "xhigh" {
        return "high".to_string();
    }
    if (id == "gpt-5.1" || (id.starts_with("gpt-5.1-codex") && !id.contains("codex-max")))
        && effort == "xhigh"
    {
        return "high".to_string();
    }
    effort.to_string()
}

fn resolve_reasoning_effort(model_id: &str, configured: Option<&str>) -> String {
    let raw = configured
        .and_then(|value| first_nonempty(Some(value)))
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "xhigh".to_string());
    clamp_reasoning_effort(model_id, &raw)
}

pub(crate) fn nonempty_preserve(text: Option<&str>) -> Option<String> {
    text.and_then(|value| {
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    })
}

fn extract_responses_text(response: &ResponsesResponse) -> Option<String> {
    if let Some(text) = first_nonempty(response.output_text.as_deref()) {
        return Some(text);
    }

    for item in &response.output {
        if response_item_type(item) != Some("message") {
            continue;
        }

        if let Some(parts) = item.get("content").and_then(Value::as_array) {
            for content in parts {
                if response_item_type(content) == Some("output_text")
                    && let Some(text) = first_nonempty(content.get("text").and_then(Value::as_str))
                {
                    return Some(text);
                }
            }
        }
    }

    for item in &response.output {
        if let Some(parts) = item.get("content").and_then(Value::as_array) {
            for content in parts {
                if let Some(text) = first_nonempty(content.get("text").and_then(Value::as_str)) {
                    return Some(text);
                }
            }
        }
    }

    None
}

fn extract_responses_tool_calls(response: &ResponsesResponse) -> Vec<ProviderToolCall> {
    response
        .output
        .iter()
        .filter(|item| response_item_type(item) == Some("function_call"))
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.to_string();
            let arguments = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Some(ProviderToolCall {
                id: item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .map(ToString::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                name,
                arguments,
                extra_content: None,
            })
        })
        .collect()
}

fn responses_turn_from_response(response: &ResponsesResponse) -> ResponsesTurnResult {
    let tool_calls = extract_responses_tool_calls(response);
    let reasoning_content =
        encode_responses_history_items(&response.output, !tool_calls.is_empty());

    ResponsesTurnResult {
        text: extract_responses_text(response),
        tool_calls,
        reasoning_content,
        usage: parse_responses_usage(response.usage.as_ref()),
    }
}

/// Parses usage from a Responses response without rejecting an otherwise valid
/// response when optional usage fields are absent or malformed.
pub(crate) fn parse_responses_usage(usage: Option<&Value>) -> Option<TokenUsage> {
    let usage = usage?.as_object()?;
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
    let cached_input_tokens = usage
        .get("input_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    let reasoning_tokens = usage
        .get("output_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64);

    (input_tokens.is_some()
        || output_tokens.is_some()
        || cached_input_tokens.is_some()
        || reasoning_tokens.is_some())
    .then_some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        cache_creation_input_tokens: None,
        reasoning_tokens,
        ..Default::default()
    })
}

fn record_responses_output_item(state: &mut ResponsesStreamState, item: Value) {
    if !is_replayable_responses_output_item(&item) {
        return;
    }

    let item_id = item
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| item.get("call_id").and_then(Value::as_str));
    if let Some(item_id) = item_id
        && state.output_items.iter().any(|existing| {
            existing
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| existing.get("call_id").and_then(Value::as_str))
                == Some(item_id)
        })
    {
        return;
    }

    state.output_items.push(item);
}

fn replace_responses_output_items(state: &mut ResponsesStreamState, items: &[Value]) {
    let replay_items = items
        .iter()
        .filter(|item| is_replayable_responses_output_item(item))
        .cloned()
        .collect::<Vec<_>>();

    if !replay_items.is_empty() {
        state.output_items = replay_items;
    }
}

fn response_output_text_from_event_item(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }

    item.get("content")
        .and_then(Value::as_array)
        .and_then(|parts| {
            parts.iter().find_map(|part| {
                if part.get("type").and_then(Value::as_str) == Some("output_text") {
                    first_nonempty(part.get("text").and_then(Value::as_str))
                } else {
                    None
                }
            })
        })
}

fn pending_tool_call_key(item_id: Option<&str>, output_index: Option<u64>) -> Option<String> {
    item_id
        .map(ToString::to_string)
        .or_else(|| output_index.map(|index| format!("output:{index}")))
}

fn emit_tool_call(
    state: &mut ResponsesStreamState,
    tool_call: ProviderToolCall,
) -> Option<ProviderToolCall> {
    if state.emitted_tool_call_ids.insert(tool_call.id.clone()) {
        state.collected_tool_calls.push(tool_call.clone());
        Some(tool_call)
    } else {
        None
    }
}

#[derive(Debug)]
pub(crate) struct ResponsesStreamApiError(pub(crate) String);

impl std::fmt::Display for ResponsesStreamApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OpenAI responses stream error: {}", self.0)
    }
}

impl std::error::Error for ResponsesStreamApiError {}

#[derive(Debug, thiserror::Error)]
#[error("error reading OpenAI Codex response stream: {0}")]
struct ResponsesBodyReadError(#[source] reqwest::Error);

#[derive(Debug)]
struct ResponsesDecodeRetryError {
    stream_err: anyhow::Error,
    fallback_err: anyhow::Error,
    retry_label: &'static str,
}

impl std::fmt::Display for ResponsesDecodeRetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OpenAI Codex streaming response decode failed ({}); {} failed ({})",
            self.stream_err, self.retry_label, self.fallback_err
        )
    }
}

impl std::error::Error for ResponsesDecodeRetryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.fallback_err.as_ref())
    }
}

// Value alone keeps the last duplicate key, so a second usage object or
// counter could turn a charge into a zero. Inspect the original envelope
// and billing objects only, not provider-generated output or tool inputs.
fn unambiguous_response_fields(wire: &str) -> bool {
    use serde::de::{Deserializer, MapAccess, Visitor};
    use serde_json::value::RawValue;

    struct UniqueFields;
    impl<'de> Visitor<'de> for UniqueFields {
        type Value = bool;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a Responses object with unique fields")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<bool, M::Error> {
            let mut keys = HashSet::new();
            while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                if matches!(
                    key.as_str(),
                    "response" | "usage" | "input_tokens_details" | "output_tokens_details"
                ) && value.get().starts_with('{')
                    && !unambiguous_response_fields(value.get())
                {
                    return Ok(false);
                }
                if !keys.insert(key) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
    serde_json::Deserializer::from_str(wire)
        .deserialize_map(UniqueFields)
        .unwrap_or(false)
}

fn process_responses_stream_event(
    event: Value,
    wire: &str,
    state: &mut ResponsesStreamState,
) -> anyhow::Result<Vec<StreamEvent>> {
    let kind = event.get("type").and_then(Value::as_str);
    if state.capture_failure {
        state.observe_evidence(&event, wire, kind.unwrap_or_default());
    }
    if state.capture_failure
        && let Some(name @ ("response.failed" | "response.incomplete")) = kind
    {
        state.failure_usage = Some(state.terminal_usage(&event, name));
        // Billing evidence on an explicitly unsuccessful terminal event
        // does not make its accumulated text a successful Goal response.
        let response = event.get("response");
        let message = responses_failure_message(
            response.and_then(|value| value.get("error")),
            response.and_then(|value| value.get("incomplete_details")),
        );
        return Err(ResponsesStreamApiError(message).into());
    }
    if state.capture_failure && kind == Some("error") {
        state.awaiting_terminal = true;
        let message =
            extract_stream_error_message(&event).unwrap_or_else(|| "provider error".to_string());
        return Err(ResponsesStreamApiError(message).into());
    }
    if let Some(message) = extract_stream_error_message(&event) {
        return Err(ResponsesStreamApiError(message).into());
    }

    let mut emitted = Vec::new();
    match event.get("type").and_then(Value::as_str) {
        Some("response.output_text.delta") => {
            if let Some(text) = nonempty_preserve(event.get("delta").and_then(Value::as_str)) {
                state.saw_text_delta = true;
                state.text_accumulator.push_str(&text);
                emitted.push(StreamEvent::TextDelta(StreamChunk::delta(text)));
            }
        }
        Some("response.output_text.done") if !state.saw_text_delta => {
            state.fallback_text = nonempty_preserve(event.get("text").and_then(Value::as_str));
        }
        Some("response.output_item.added") => {
            let item = event.get("item");
            let item_type = item
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str);
            if item_type == Some("function_call") {
                let key = pending_tool_call_key(
                    item.and_then(|value| value.get("id"))
                        .and_then(Value::as_str),
                    event.get("output_index").and_then(Value::as_u64),
                );
                if let Some(key) = key {
                    let entry = state.tool_calls.entry(key).or_default();
                    entry.item_id = item
                        .and_then(|value| value.get("id"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    entry.call_id = item
                        .and_then(|value| value.get("call_id"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    entry.name = item
                        .and_then(|value| value.get("name"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    if let Some(arguments) = item
                        .and_then(|value| value.get("arguments"))
                        .and_then(Value::as_str)
                    {
                        entry.arguments = arguments.to_string();
                    }
                }
            }
        }
        Some("response.function_call_arguments.delta") => {
            if let Some(key) = pending_tool_call_key(
                event.get("item_id").and_then(Value::as_str),
                event.get("output_index").and_then(Value::as_u64),
            ) {
                let entry = state.tool_calls.entry(key).or_default();
                entry.item_id = event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                entry.arguments.push_str(
                    event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
        }
        Some("response.function_call_arguments.done") => {
            let key = pending_tool_call_key(
                event.get("item_id").and_then(Value::as_str),
                event.get("output_index").and_then(Value::as_u64),
            );
            let mut pending = key
                .as_ref()
                .and_then(|key| state.tool_calls.remove(key))
                .unwrap_or_default();
            pending.item_id = pending.item_id.or_else(|| {
                event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
            pending.call_id = pending.call_id.or_else(|| {
                event
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
            pending.name = pending.name.or_else(|| {
                event
                    .get("name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
            if let Some(arguments) = event.get("arguments").and_then(Value::as_str) {
                pending.arguments = arguments.to_string();
            }

            if let Some(name) = pending.name {
                let tool_call = ProviderToolCall {
                    id: pending
                        .call_id
                        .or(pending.item_id)
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    name,
                    arguments: pending.arguments,
                    extra_content: None,
                };
                if let Some(tool_call) = emit_tool_call(state, tool_call) {
                    emitted.push(StreamEvent::ToolCall(tool_call));
                }
            }
        }
        Some("response.output_item.done") => {
            if let Some(item) = event.get("item") {
                record_responses_output_item(state, item.clone());
                match item.get("type").and_then(Value::as_str) {
                    Some("message") if !state.saw_text_delta && state.fallback_text.is_none() => {
                        state.fallback_text = response_output_text_from_event_item(item);
                    }
                    Some("function_call") => {
                        if let Some(name) = item.get("name").and_then(Value::as_str) {
                            let tool_call = ProviderToolCall {
                                id: item
                                    .get("call_id")
                                    .and_then(Value::as_str)
                                    .or_else(|| item.get("id").and_then(Value::as_str))
                                    .unwrap_or_default()
                                    .to_string(),
                                name: name.to_string(),
                                arguments: item
                                    .get("arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                extra_content: None,
                            };
                            if let Some(tool_call) = emit_tool_call(state, tool_call) {
                                emitted.push(StreamEvent::ToolCall(tool_call));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(event_type @ ("response.completed" | "response.done")) => {
            state.saw_completion = true;
            let is_completed = event_type == "response.completed";
            let wire = event.get("response");
            let observe = crate::dispatch::accounting::string_usage_observation_enabled();
            let terminal_error = if observe {
                wire.and_then(|response| {
                    responses_status_error(
                        response.get("status"),
                        response.get("error"),
                        response.get("incomplete_details"),
                    )
                })
            } else {
                None
            };
            if is_completed || terminal_error.is_some() {
                crate::dispatch::accounting::observe_responses_string_usage(
                    wire.and_then(|response| response.get("usage")),
                );
            }
            if let Some(error) = terminal_error {
                return Err(error.into());
            }
            let decoded = wire
                .map(|value| serde_json::from_value::<ResponsesResponse>(value.clone()))
                .transpose();
            if observe && is_completed && !matches!(&decoded, Ok(Some(_))) {
                // A malformed terminal body is a decode error, not a
                // successful response assembled from preceding deltas.
                anyhow::bail!("OpenAI Codex could not decode the completed response");
            }
            if let Ok(Some(response)) = decoded {
                if !state.saw_text_delta && state.fallback_text.is_none() {
                    state.fallback_text = extract_responses_text(&response);
                }
                replace_responses_output_items(state, &response.output);
                for tool_call in extract_responses_tool_calls(&response) {
                    if let Some(tool_call) = emit_tool_call(state, tool_call) {
                        emitted.push(StreamEvent::ToolCall(tool_call));
                    }
                }
                if is_completed && let Some(usage) = parse_responses_usage(response.usage.as_ref())
                {
                    state.usage = Some(usage.clone());
                    emitted.push(StreamEvent::Usage(usage));
                }
            }
        }
        _ => {}
    }

    Ok(emitted)
}

pub(crate) fn process_sse_chunk(
    chunk: &str,
    state: &mut ResponsesStreamState,
) -> anyhow::Result<Vec<StreamEvent>> {
    let data_lines: Vec<String> = chunk
        .split(['\n', '\r'])
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|line| line.trim().to_string())
        .collect();
    if data_lines.is_empty() {
        return Ok(Vec::new());
    }

    let joined = data_lines.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        if trimmed == "[DONE]" {
            state.saw_completion = true;
        }
        return Ok(Vec::new());
    }

    if let Ok(event) = serde_json::from_str::<Value>(trimmed) {
        return process_responses_stream_event(event, trimmed, state);
    }

    // The compatibility parser can return on the first line and skip a
    // terminal marker in the same record. Never use later billing evidence
    // across a malformed record, even when the live reader keeps going.
    state.ambiguous_identity |= state.capture_failure;
    let mut emitted = Vec::new();
    for line in data_lines {
        let line = line.trim();
        if line.is_empty() || line == "[DONE]" {
            if line == "[DONE]" {
                state.saw_completion = true;
            }
            continue;
        }
        let event = serde_json::from_str::<Value>(line).map_err(|err| {
            let sanitized = super::sanitize_api_error(line);
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "sse_parse",
                        "payload": &sanitized,
                        "error": format!("{}", err),
                    })),
                "openai_codex: SSE data parse failed"
            );
            anyhow::Error::msg(format!(
                "OpenAI Codex SSE data parse failed: {err}. Payload: {sanitized}"
            ))
        })?;
        emitted.extend(process_responses_stream_event(event, line, state)?);
    }

    Ok(emitted)
}

fn parse_sse_turn(body: &str) -> anyhow::Result<ResponsesTurnResult> {
    let mut state = ResponsesStreamState::default();
    let mut remaining = body;

    while let Some((chunk, rest)) = remaining.split_once("\n\n") {
        remaining = rest;
        process_sse_chunk(chunk, &mut state)?;
    }

    if !remaining.trim().is_empty() {
        process_sse_chunk(remaining, &mut state)?;
    }

    Ok(responses_turn_from_stream(state))
}

fn responses_turn_from_stream(state: ResponsesStreamState) -> ResponsesTurnResult {
    ResponsesTurnResult {
        text: if state.saw_text_delta {
            nonempty_preserve(Some(&state.text_accumulator))
        } else {
            state.fallback_text
        },
        reasoning_content: encode_responses_history_items(
            &state.output_items,
            !state.collected_tool_calls.is_empty(),
        ),
        tool_calls: state.collected_tool_calls,
        usage: state.usage,
    }
}

fn ensure_nonempty_responses_turn(
    result: ResponsesTurnResult,
    empty_error: impl FnOnce() -> anyhow::Error,
) -> anyhow::Result<ResponsesTurnResult> {
    if result.text.as_deref().is_some_and(|text| !text.is_empty()) || !result.tool_calls.is_empty()
    {
        Ok(result)
    } else {
        Err(empty_error())
    }
}

pub(crate) fn extract_stream_error_message(event: &Value) -> Option<String> {
    let event_type = event.get("type").and_then(Value::as_str);

    if event_type == Some("error") {
        return first_nonempty(
            event
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| event.get("code").and_then(Value::as_str))
                .or_else(|| {
                    event
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                }),
        );
    }

    if event_type == Some("response.failed") {
        return first_nonempty(
            event
                .get("response")
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str),
        );
    }

    None
}

pub(crate) fn append_utf8_stream_chunk(
    body: &mut String,
    pending: &mut Vec<u8>,
    chunk: &[u8],
) -> anyhow::Result<()> {
    if pending.is_empty()
        && let Ok(text) = std::str::from_utf8(chunk)
    {
        body.push_str(text);
        return Ok(());
    }

    if !chunk.is_empty() {
        pending.extend_from_slice(chunk);
    }
    if pending.is_empty() {
        return Ok(());
    }

    match std::str::from_utf8(pending) {
        Ok(text) => {
            body.push_str(text);
            pending.clear();
            Ok(())
        }
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if valid_up_to > 0 {
                // SAFETY: `valid_up_to` always points to the end of a valid UTF-8 prefix.
                let prefix = std::str::from_utf8(&pending[..valid_up_to])
                    .expect("valid UTF-8 prefix from Utf8Error::valid_up_to");
                body.push_str(prefix);
                pending.drain(..valid_up_to);
            }

            if err.error_len().is_some() {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "phase": "utf8_decode",
                            "error": format!("{}", err),
                        })),
                    "openai_codex: response contained invalid UTF-8"
                );
                return Err(anyhow::Error::msg(format!(
                    "OpenAI Codex response contained invalid UTF-8: {err}"
                )));
            }

            // `error_len == None` means we have a valid prefix and an incomplete
            // multi-byte sequence at the end; keep it buffered until next chunk.
            Ok(())
        }
    }
}

fn parse_responses_body(body: &str) -> anyhow::Result<ResponsesTurnResult> {
    if looks_like_responses_sse(body) {
        return ensure_nonempty_sse_turn(parse_sse_turn(body)?, body);
    }

    let observe_string_usage = crate::dispatch::accounting::string_usage_observation_enabled();
    let parsed: ResponsesResponse = serde_json::from_str(body).map_err(|err| {
        if observe_string_usage && let Some(terminal) = observe_rejected_responses_json(body) {
            return terminal.into();
        }
        let sanitized = super::sanitize_api_error(body);
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "payload": &sanitized,
                    "error": format!("{}", err),
                })),
            "openai_codex: JSON parse failed"
        );
        anyhow::Error::msg(format!(
            "OpenAI Codex JSON parse failed: {err}. Payload: {sanitized}"
        ))
    })?;
    crate::dispatch::accounting::observe_responses_string_usage(parsed.usage.as_ref());
    if observe_string_usage
        && let Some(error) = responses_status_error(
            parsed.status.as_ref(),
            parsed.error.as_ref(),
            parsed.incomplete_details.as_ref(),
        )
    {
        return Err(error.into());
    }
    let result = responses_turn_from_response(&parsed);
    ensure_nonempty_responses_turn(result, || {
        let sanitized = super::sanitize_api_error(body);
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"payload": &sanitized})),
            "openai_codex: empty response"
        );
        anyhow::Error::msg(format!("No response from OpenAI Codex: {sanitized}"))
    })
}

fn looks_like_responses_sse(body: &str) -> bool {
    let body = body.trim_start();
    body.starts_with("event:") || body.starts_with("data:")
}

fn ensure_nonempty_sse_turn(
    result: ResponsesTurnResult,
    body: &str,
) -> anyhow::Result<ResponsesTurnResult> {
    ensure_nonempty_responses_turn(result, || {
        let sanitized = super::sanitize_api_error(body);
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"payload": &sanitized})),
            "openai_codex: empty SSE stream payload"
        );
        anyhow::Error::msg(format!(
            "No response from OpenAI Codex stream payload: {sanitized}"
        ))
    })
}

#[derive(Default)]
pub(super) struct ResponsesSseFrames {
    frame_start: usize,
    line_start: usize,
    scanned: usize,
}

impl ResponsesSseFrames {
    pub(super) fn next<'a>(&mut self, input: &'a str) -> anyhow::Result<Option<&'a str>> {
        loop {
            let unscanned = input
                .get(self.scanned..)
                .context("Invalid OpenAI Codex SSE scan offset")?;
            let Some(delta) = unscanned.find(['\r', '\n']) else {
                self.scanned = input.len();
                return Ok(None);
            };
            let line_end = self.scanned + delta;
            let blank = line_end == self.line_start;
            let ending = unscanned
                .get(delta..)
                .context("Invalid OpenAI Codex SSE line boundary")?;
            if !blank && ending == "\r" {
                // The next chunk may finish a CRLF, not start a blank line.
                self.scanned = line_end;
                return Ok(None);
            }
            let next_line = line_end + if ending.starts_with("\r\n") { 2 } else { 1 };
            let frame = if blank {
                Some(
                    input
                        .get(self.frame_start..line_end)
                        .context("Invalid OpenAI Codex SSE frame range")?,
                )
            } else {
                None
            };
            self.scanned = next_line;
            self.line_start = next_line;
            if frame.is_some() {
                self.frame_start = next_line;
                return Ok(frame);
            }
        }
    }

    pub(super) fn remaining<'a>(&self, input: &'a str) -> anyhow::Result<&'a str> {
        input
            .get(self.frame_start..)
            .context("Invalid OpenAI Codex SSE frame offset")
    }

    pub(super) fn compact(&mut self, input: &mut String) {
        if self.frame_start > 0 {
            input.drain(..self.frame_start);
            self.line_start -= self.frame_start;
            self.scanned -= self.frame_start;
            self.frame_start = 0;
        }
    }
}

fn has_sse_data_field(frame: &str) -> bool {
    frame
        .split(['\n', '\r'])
        .any(|line| line.starts_with("data:"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttemptCapture {
    Off,
    String,
    Structured,
}

async fn decode_responses_body(
    response: reqwest::Response,
    capture: AttemptCapture,
) -> anyhow::Result<ResponsesTurnResult> {
    let mut body = String::new();
    let mut pending_utf8 = Vec::new();
    let mut stream = response.bytes_stream();
    let observe = capture == AttemptCapture::String;
    let mut sse = None;
    let mut frames = ResponsesSseFrames::default();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|err| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "stream_read",
                        "error": format!("{}", err),
                    })),
                "openai_codex: error reading response stream"
            );
            ResponsesBodyReadError(err)
        })?;
        let decoded = append_utf8_stream_chunk(&mut body, &mut pending_utf8, &bytes);
        if capture != AttemptCapture::Off {
            let content = body.strip_prefix('\u{feff}').unwrap_or(&body);
            while let Some(frame) = frames.next(content)? {
                // Unquoted data fields distinguish SSE from JSON; ignored
                // fields before the first event need not look like SSE.
                if sse.is_some() || has_sse_data_field(frame) {
                    let state = sse.get_or_insert_with(ResponsesStreamState::with_failure_capture);
                    if let Err(error) = process_sse_chunk(frame, state) {
                        if let Ok(remaining) = frames.remaining(content)
                            && let Some(outcome) = state
                                .failure_outcome(remaining, &pending_utf8, &mut stream)
                                .await
                        {
                            accounting::finish_current_attempt_with_outcome(outcome);
                        }
                        return Err(error);
                    }
                }
            }
        }
        decoded?;
    }

    if !pending_utf8.is_empty() {
        let err = match std::str::from_utf8(&pending_utf8) {
            Err(e) => e,
            Ok(_) => {
                // Structurally unreachable: append_utf8_stream_chunk only accumulates
                // incomplete multi-byte sequences (error_len == None), so from_utf8
                // always returns Err here. Handled as an error rather than a panic so
                // the daemon survives if the invariant is somehow violated.
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "openai_codex: pending bytes were valid UTF-8 (invariant violated)"
                );
                return Err(anyhow::Error::msg(
                    "OpenAI Codex response stream ended with valid UTF-8 in pending bytes (unexpected)",
                ));
            }
        };
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"error": format!("{}", err)})),
            "openai_codex: response ended with incomplete UTF-8"
        );
        return Err(anyhow::Error::msg(format!(
            "OpenAI Codex response ended with incomplete UTF-8: {err}"
        )));
    }

    if observe || sse.as_ref().is_some_and(|state| state.saw_completion) {
        let content = body.strip_prefix('\u{feff}').unwrap_or(&body);
        if sse.as_ref().is_some_and(|state| !state.saw_completion)
            || (sse.is_none()
                && (looks_like_responses_sse(content)
                    || has_sse_data_field(frames.remaining(content)?)))
        {
            anyhow::bail!("OpenAI Codex response ended without a complete SSE terminal event");
        }
        if let Some(state) = sse {
            // Only frames dispatched by the cursor are evidence. EOF does
            // not turn a buffered partial event into a completion or bill.
            return ensure_nonempty_sse_turn(responses_turn_from_stream(state), &body);
        }
    }
    parse_responses_body(&body)
}

struct ResolvedCodexCredentials {
    bearer_token: String,
    account_id: Option<String>,
    access_token: Option<String>,
    use_gateway_api_key_auth: bool,
}

impl OpenAiCodexModelProvider {
    async fn resolve_credentials(&self) -> anyhow::Result<ResolvedCodexCredentials> {
        let use_gateway_api_key_auth = self.custom_endpoint && self.gateway_api_key.is_some();

        let profile = match self
            .auth
            .get_profile("openai-codex", self.auth_profile_override.as_deref())
            .await
        {
            Ok(profile) => profile,
            Err(err) if use_gateway_api_key_auth => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", err)})),
                    "failed to load OpenAI Codex profile; continuing with custom endpoint API key mode"
                );
                None
            }
            Err(err) => return Err(err),
        };

        let oauth_access_token = match self
            .auth
            .get_valid_openai_access_token(self.auth_profile_override.as_deref())
            .await
        {
            Ok(token) => token,
            Err(err) if use_gateway_api_key_auth => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", err)})),
                    "failed to refresh OpenAI token; continuing with custom endpoint API key mode"
                );
                None
            }
            Err(err) => return Err(err),
        };

        // Distinguish "no credentials at all" from "credentials present but
        // unusable" (expired / could not be refreshed) so the call-time error
        // stops blaming a missing profile when the real fix is re-authentication.
        let had_profile = profile.is_some();

        let account_id = profile.and_then(|p| p.account_id).or_else(|| {
            oauth_access_token
                .as_deref()
                .and_then(extract_account_id_from_jwt)
        });

        let access_token = if use_gateway_api_key_auth {
            oauth_access_token
        } else {
            Some(oauth_access_token.ok_or_else(|| {
                if had_profile {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "missing": "oauth_access_token",
                                "had_profile": true,
                            })),
                        "openai_codex: auth profile present but no usable access token"
                    );
                    anyhow::Error::msg(
                        "OpenAI Codex credentials are present but expired or could not be refreshed. Re-run `zeroclaw auth login --model-provider openai-codex` to sign in again.",
                    )
                } else {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "missing": "oauth_access_token",
                                "had_profile": false,
                            })),
                        "openai_codex: no auth profile found"
                    );
                    anyhow::Error::msg(
                        "No OpenAI Codex credentials found. Run `zeroclaw auth login --model-provider openai-codex` to sign in.",
                    )
                }
            })?)
        };

        let account_id = if use_gateway_api_key_auth {
            account_id
        } else {
            Some(account_id.ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"missing": "account_id"})),
                    "openai_codex: account_id not found in profile/token"
                );
                anyhow::Error::msg(
                    "OpenAI Codex account id not found in auth profile/token. Run `zeroclaw auth login --model-provider openai-codex` again.",
                )
            })?)
        };

        let bearer_token = if use_gateway_api_key_auth {
            self.gateway_api_key.clone().unwrap_or_default()
        } else {
            access_token.clone().unwrap_or_default()
        };

        Ok(ResolvedCodexCredentials {
            bearer_token,
            account_id,
            access_token,
            use_gateway_api_key_auth,
        })
    }

    fn http_client_for_budget(
        &self,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<Client> {
        match budget {
            Some(_) => crate::bounded::client(
                Client::builder()
                    .read_timeout(self.stream_idle_bound().duration())
                    .connect_timeout(std::time::Duration::from_secs(10)),
                Some("model_provider.openai"),
            ),
            None => Ok(self.http_client()),
        }
    }

    fn responses_request_builder(
        &self,
        bearer_token: &str,
        account_id: Option<&str>,
        access_token: Option<&str>,
        use_gateway_api_key_auth: bool,
        request: &ResponsesRequest,
    ) -> reqwest::RequestBuilder {
        self.responses_request_builder_with_client(
            bearer_token,
            account_id,
            access_token,
            use_gateway_api_key_auth,
            request,
            self.http_client(),
        )
    }

    fn responses_request_builder_with_client(
        &self,
        bearer_token: &str,
        account_id: Option<&str>,
        access_token: Option<&str>,
        use_gateway_api_key_auth: bool,
        request: &ResponsesRequest,
        client: Client,
    ) -> reqwest::RequestBuilder {
        let mut request_builder = client
            .post(&self.responses_url)
            .header("Authorization", format!("Bearer {bearer_token}"))
            .header("OpenAI-Beta", "responses=experimental")
            .header("originator", "pi")
            .header("Content-Type", "application/json");

        if request.stream {
            request_builder = request_builder.header("accept", "text/event-stream");
        }

        if let Some(account_id) = account_id {
            request_builder = request_builder.header("chatgpt-account-id", account_id);
        }

        // The body field alone does not pin the backend's cache; the header does.
        if let Some(key) = request.prompt_cache_key.as_deref() {
            request_builder = request_builder.header("session-id", key);
        }

        if use_gateway_api_key_auth {
            if let Some(access_token) = access_token {
                request_builder = request_builder.header("x-openai-access-token", access_token);
            }
            if let Some(account_id) = account_id {
                request_builder = request_builder.header("x-openai-account-id", account_id);
            }
        }

        request_builder
    }

    async fn send_responses_attempt(
        &self,
        creds: &ResolvedCodexCredentials,
        request: &ResponsesRequest,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
        previous_error: Option<anyhow::Error>,
        capture: AttemptCapture,
    ) -> anyhow::Result<anyhow::Result<ResponsesTurnResult>> {
        // Transport/HTTP errors never trigger the body-decode fallback.
        // Within a successful HTTP response, usage and decode acceptance
        // are independent; keep both on this physical attempt.
        let attempt = async {
            let http_request = self
                .responses_request_builder_with_client(
                    &creds.bearer_token,
                    creds.account_id.as_deref(),
                    creds.access_token.as_deref(),
                    creds.use_gateway_api_key_auth,
                    request,
                    self.http_client_for_budget(budget)?,
                )
                .json(request);
            let response = crate::bounded::send(http_request, budget, previous_error).await?;
            if !response.status().is_success() {
                return Err(responses_api_error("OpenAI Codex", response).await);
            }
            match decode_responses_body(response, capture).await {
                Err(error) if error.is::<ResponsesBodyReadError>() => Err(error),
                decoded => Ok(decoded),
            }
        };
        let result = match capture {
            AttemptCapture::Off => attempt.await,
            AttemptCapture::String => {
                crate::dispatch::accounted_string_call(self, &request.model, attempt).await
            }
            AttemptCapture::Structured => {
                crate::dispatch::accounted_response_call(
                    self,
                    &request.model,
                    false,
                    attempt,
                    |lease, decoded| {
                        match decoded {
                            Ok(turn) => lease.finish_response(turn.usage.clone()),
                            // Keep a terminal observation if the parser already
                            // settled this request. Otherwise a retry cannot
                            // erase the uncertainty of the first request.
                            Err(_) => lease.set_unknown(),
                        }
                    },
                )
                .await
            }
        };
        match result {
            // Leave this physical attempt outcome unknown without taking
            // away the caller's existing body-decode retry policy.
            Err(error) if error.is::<ResponsesBodyReadError>() => Ok(Err(error)),
            result => result,
        }
    }

    async fn send_responses_request(
        &self,
        input: Vec<Value>,
        instructions: Option<String>,
        tools: Option<Vec<ResponsesToolSpec>>,
        model: &str,
        capture: AttemptCapture,
        thinking_level: Option<zeroclaw_api::model_provider::ThinkingLevel>,
        call: super::openai_reasoning::ReasoningCall,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ResponsesTurnResult> {
        let creds = self.resolve_credentials().await?;
        let normalized_model = normalize_model_id(model);

        let tools_count = tools.as_ref().map_or(0, Vec::len);
        let has_tools = has_turn_tools(tools.as_ref());
        let mut request = ResponsesRequest {
            model: normalized_model.to_string(),
            input,
            instructions,
            store: false,
            stream: true,
            text: ResponsesTextOptions {
                verbosity: "medium".to_string(),
            },
            reasoning: ResponsesReasoningOptions {
                effort: self
                    .request_reasoning_effort(
                        normalized_model,
                        thinking_level,
                        has_tools,
                        call,
                        &creds,
                        zeroclaw_api::reasoning_effort_override(),
                    )
                    .await,
                summary: "auto".to_string(),
            },
            include: vec!["reasoning.encrypted_content".to_string()],
            tools,
            tool_choice: has_tools.then(|| "auto".to_string()),
            parallel_tool_calls: has_tools.then_some(true),
            prompt_cache_key: self.prompt_cache_key(),
        };
        if ::zeroclaw_log::debug_enabled() {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                    .with_attrs(::serde_json::json!({
                        "provider": "openai_codex",
                        "alias": &self.alias,
                        "request_api": WIRE_API,
                        "model": &request.model,
                        "stream": true,
                        "tools_count": tools_count,
                        "tool_choice": request.tool_choice.as_deref(),
                        "parallel_tool_calls": request.parallel_tool_calls,
                        "cache_affinity": request.prompt_cache_key.is_some(),
                    })),
                "openai codex responses provider request prepared"
            );
        }

        let capture = match capture {
            AttemptCapture::String if !accounting::string_usage_observation_enabled() => {
                AttemptCapture::Off
            }
            AttemptCapture::Structured if !accounting::has_open_attempt() => AttemptCapture::Off,
            mode => mode,
        };
        match self
            .send_responses_attempt(&creds, &request, budget, None, capture)
            .await?
        {
            Ok(result) => Ok(result),
            Err(stream_err) => {
                if stream_err
                    .downcast_ref::<ResponsesStreamApiError>()
                    .is_some()
                {
                    return Err(stream_err);
                }

                // The default ChatGPT Codex backend accepts only streaming
                // requests and answers `stream: false` with
                // 400 "Stream must be set to true", so a non-streaming retry
                // can never recover there: retry the stream once instead.
                // Custom endpoints keep the non-streaming recovery.
                let retry_streaming = !self.custom_endpoint;
                let retry_label = if retry_streaming {
                    "streaming retry"
                } else {
                    "non-streaming retry"
                };
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "error": format!("{}", stream_err),
                            "retry": retry_label,
                        })),
                    "OpenAI Codex streaming response decode failed, retrying once"
                );

                let stream_detail = stream_err.to_string();
                request.stream = retry_streaming;
                let (reported_stream_error, previous_error) = if capture == AttemptCapture::String {
                    (
                        Some(stream_err),
                        budget.map(|_| anyhow::Error::msg(stream_detail.clone())),
                    )
                } else {
                    (None, Some(stream_err))
                };
                self.send_responses_attempt(
                    &creds,
                    &request,
                    budget,
                    previous_error,
                    capture,
                )
                    .await?
                    .map_err(|fallback_err| {
                        ::zeroclaw_log::record!(
                            ERROR,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Fail
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "stream_err": stream_detail,
                                "fallback_err": format!("{}", fallback_err),
                                "retry": retry_label,
                            })),
                            "openai_codex: stream decode and retry both failed"
                        );
                        if let Some(stream_err) = reported_stream_error {
                            ResponsesDecodeRetryError {
                                stream_err,
                                fallback_err,
                                retry_label,
                            }.into()
                        } else {
                            anyhow::Error::msg(format!(
                                "OpenAI Codex streaming response decode failed ({stream_detail}); {retry_label} failed ({fallback_err})"
                            ))
                        }
                    })
            }
        }
    }
}

impl OpenAiCodexModelProvider {
    async fn chat_inner(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        _temperature: Option<f64>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ProviderChatResponse> {
        if let Some(budget) = budget {
            budget.ensure_available()?;
        }
        let prepared = crate::multimodal::prepare_messages_for_provider(
            request.messages,
            crate::multimodal::ImagePreparationPolicy::new(&self.multimodal, &self.nat64_prefixes),
        )
        .await?;
        let (instructions, input) = build_responses_input(&prepared.messages, model);
        let response = self
            .send_responses_request(
                input,
                instructions,
                convert_tools(request.tools),
                model,
                AttemptCapture::Structured,
                request.thinking_level,
                super::openai_reasoning::ReasoningCall::Turn,
                budget,
            )
            .await?;

        Ok(ProviderChatResponse {
            text: response.text,
            tool_calls: response.tool_calls,
            usage: response.usage,
            reasoning_content: response.reasoning_content,
        })
    }
}

#[async_trait]
impl ModelProvider for OpenAiCodexModelProvider {
    // ── Provider-family defaults ──
    fn default_wire_api(&self) -> &str {
        WIRE_API
    }

    fn default_base_url(&self) -> Option<&str> {
        Some(DEFAULT_CODEX_RESPONSES_URL)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: true,
            vision: true,
            prompt_caching: false,
            extended_thinking: false,
        }
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        // Build temporary messages array
        let mut messages = Vec::new();
        if let Some(sys) = system_prompt {
            messages.push(ChatMessage::system(sys));
        }
        messages.push(ChatMessage::user(message));

        // Normalize images: convert file paths to data URIs, under the
        // configured policy rather than defaults.
        let prepared = crate::multimodal::prepare_messages_for_provider(
            &messages,
            crate::multimodal::ImagePreparationPolicy::new(&self.multimodal, &self.nat64_prefixes),
        )
        .await?;

        let (instructions, input) = build_responses_input(&prepared.messages, model);
        self.send_responses_request(
            input,
            instructions,
            None,
            model,
            AttemptCapture::String,
            zeroclaw_api::current_one_shot_native_thinking_level(),
            super::openai_reasoning::ReasoningCall::OneShot,
            None,
        )
        .await
        .map(|response| response.text.unwrap_or_default())
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        // Normalize image markers: convert file paths to data URIs, under the
        // configured policy rather than defaults.
        let prepared = crate::multimodal::prepare_messages_for_provider(
            messages,
            crate::multimodal::ImagePreparationPolicy::new(&self.multimodal, &self.nat64_prefixes),
        )
        .await?;

        let (instructions, input) = build_responses_input(&prepared.messages, model);
        self.send_responses_request(
            input,
            instructions,
            None,
            model,
            AttemptCapture::String,
            None,
            super::openai_reasoning::ReasoningCall::OneShot,
            None,
        )
        .await
        .map(|response| response.text.unwrap_or_default())
    }

    async fn chat(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ProviderChatResponse> {
        self.chat_inner(request, model, _temperature, None).await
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
        _temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        if !options.enabled {
            return stream::once(async { Ok(StreamEvent::Final) }).boxed();
        }

        let provider = self.clone();
        let messages = request.messages.to_vec();
        let tools = request.tools.map(|items| items.to_vec());
        let thinking_level = request.thinking_level;
        let model = model.to_string();
        let count_tokens = options.count_tokens;
        // Capture both task-local values before the stream crosses the spawn.
        let turn_effort = zeroclaw_api::reasoning_effort_override();
        let prompt_cache_key = provider.prompt_cache_key();
        let (tx, rx) = tokio::sync::mpsc::channel::<StreamResult<StreamEvent>>(100);
        let delivery = crate::openai::ResponsesRequestDelivery::default();
        let send_delivery = delivery.clone();

        let handle = ::zeroclaw_spawn::spawn!(async move {
            let prepared = match crate::multimodal::prepare_messages_for_provider(
                &messages,
                crate::multimodal::ImagePreparationPolicy::new(
                    &provider.multimodal,
                    &provider.nat64_prefixes,
                ),
            )
            .await
            {
                Ok(prepared) => prepared,
                Err(err) => {
                    send_delivery.mark_not_sent();
                    let _ = tx
                        .send(Err(StreamError::ModelProvider(err.to_string())))
                        .await;
                    return;
                }
            };

            let creds = match provider.resolve_credentials().await {
                Ok(c) => c,
                Err(err) => {
                    send_delivery.mark_not_sent();
                    let _ = tx
                        .send(Err(StreamError::ModelProvider(err.to_string())))
                        .await;
                    return;
                }
            };

            let (instructions, input) = build_responses_input(&prepared.messages, &model);
            let normalized_model = normalize_model_id(&model);
            let tools = convert_tools(tools.as_deref());
            let tools_count = tools.as_ref().map_or(0, Vec::len);
            let has_tools = has_turn_tools(tools.as_ref());
            let request = ResponsesRequest {
                model: normalized_model.to_string(),
                input,
                instructions,
                store: false,
                stream: true,
                text: ResponsesTextOptions {
                    verbosity: "medium".to_string(),
                },
                reasoning: ResponsesReasoningOptions {
                    effort: provider
                        .request_reasoning_effort(
                            normalized_model,
                            thinking_level,
                            has_tools,
                            super::openai_reasoning::ReasoningCall::Turn,
                            &creds,
                            turn_effort,
                        )
                        .await,
                    summary: "auto".to_string(),
                },
                include: vec!["reasoning.encrypted_content".to_string()],
                tools,
                tool_choice: has_tools.then(|| "auto".to_string()),
                parallel_tool_calls: has_tools.then_some(true),
                prompt_cache_key,
            };
            if ::zeroclaw_log::debug_enabled() {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                        .with_attrs(::serde_json::json!({
                            "provider": "openai_codex",
                            "alias": &provider.alias,
                            "request_api": WIRE_API,
                            "model": &request.model,
                            "stream": true,
                            "tools_count": tools_count,
                            "tool_choice": request.tool_choice.as_deref(),
                            "parallel_tool_calls": request.parallel_tool_calls,
                            "cache_affinity": request.prompt_cache_key.is_some(),
                        })),
                    "openai codex responses streaming provider request prepared"
                );
            }

            let request_builder = provider
                .responses_request_builder(
                    &creds.bearer_token,
                    creds.account_id.as_deref(),
                    creds.access_token.as_deref(),
                    creds.use_gateway_api_key_auth,
                    &request,
                )
                .json(&request);

            crate::openai::run_responses_sse(
                request_builder,
                &tx,
                &send_delivery,
                count_tokens,
                provider.stream_idle_bound(),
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

impl ::zeroclaw_api::attribution::Attributable for OpenAiCodexModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::OpenAiCodex,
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

    const TOOL_IMAGE: &str = concat!(
        "data:image/png;base64,",
        "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAb0lEQVR4nO3PAQkAAAyEwO9feoshgnABdLep8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3IPanc8OLDQitxAAAAAElFTkSuQmCC"
    );

    enum MockCodexReply {
        Sse(&'static str),
        SseBody(axum::body::Body),
        TruncatedSse(&'static str),
        Json(serde_json::Value),
        Status(axum::http::StatusCode, &'static str),
    }

    async fn mock_codex_provider(
        replies: Vec<MockCodexReply>,
    ) -> (
        OpenAiCodexModelProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
        crate::RuntimeProxyTestGuard,
    ) {
        mock_codex_provider_with(replies, false).await
    }

    /// With `stream_only`, the mock rejects any request whose body does not
    /// set `stream: true` the way the default ChatGPT Codex backend does
    /// (400 "Stream must be set to true"), without consuming a queued reply.
    async fn mock_codex_provider_with(
        replies: Vec<MockCodexReply>,
        stream_only: bool,
    ) -> (
        OpenAiCodexModelProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
        crate::RuntimeProxyTestGuard,
    ) {
        use axum::http::{HeaderMap, header};
        use axum::response::IntoResponse;
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let replies_clone = Arc::clone(&replies);

        let catalog_captured = Arc::clone(&captured);
        let app = Router::new()
            .route(
                "/responses",
                post(
                    move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                        let captured = Arc::clone(&captured_clone);
                        let replies = Arc::clone(&replies_clone);
                        async move {
                            let key = body.get("prompt_cache_key").and_then(Value::as_str);
                            assert_eq!(
                                headers
                                    .get("session-id")
                                    .map(|value| value.to_str().unwrap()),
                                key,
                                "the wire header must match the body key, including its absence"
                            );
                            if key.is_some() {
                                assert_eq!(
                                    headers.get("authorization").unwrap(),
                                    "Bearer test-codex-oauth-token"
                                );
                                assert_eq!(
                                    headers.get("chatgpt-account-id").unwrap(),
                                    "test-account"
                                );
                                assert!(headers.get("x-openai-access-token").is_none());
                            }
                            let streaming = body["stream"] == true;
                            captured.lock().unwrap().push(body);
                            if stream_only && !streaming {
                                return (
                                    axum::http::StatusCode::BAD_REQUEST,
                                    [(header::CONTENT_TYPE, "application/json")],
                                    r#"{"detail":"Stream must be set to true"}"#.to_string(),
                                )
                                    .into_response();
                            }
                            match replies.lock().unwrap().pop_front().unwrap_or(
                                MockCodexReply::Status(
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    "",
                                ),
                            ) {
                                MockCodexReply::Sse(body) => (
                                    axum::http::StatusCode::OK,
                                    [(header::CONTENT_TYPE, "text/event-stream")],
                                    format!("{body}\n\n"),
                                )
                                    .into_response(),
                                MockCodexReply::SseBody(body) => {
                                    ([(header::CONTENT_TYPE, "text/event-stream")], body)
                                        .into_response()
                                }
                                MockCodexReply::TruncatedSse(prefix) => {
                                    let prefix_chunks = futures_util::stream::iter([Ok(
                                        axum::body::Bytes::from_static(prefix.as_bytes()),
                                    )]);
                                    let interruption = futures_util::stream::once(async {
                                        // Permit a flush cycle so the client reaches
                                        // the body reader before the wire closes.
                                        tokio::time::sleep(std::time::Duration::from_millis(50))
                                            .await;
                                        Err(std::io::Error::other("fixture body interrupted"))
                                    });
                                    let body = axum::body::Body::from_stream(
                                        prefix_chunks.chain(interruption),
                                    );
                                    (
                                        [
                                            (header::CONTENT_TYPE, "text/event-stream".to_string()),
                                            (
                                                header::CONTENT_LENGTH,
                                                (prefix.len() + 64).to_string(),
                                            ),
                                        ],
                                        body,
                                    )
                                        .into_response()
                                }
                                MockCodexReply::Json(body) => Json(body).into_response(),
                                MockCodexReply::Status(status, body) => {
                                    (status, body.to_string()).into_response()
                                }
                            }
                        }
                    },
                ),
            )
            .route(
                "/models",
                get(
                    move |headers: axum::http::HeaderMap, uri: axum::http::Uri| {
                        let captured = Arc::clone(&catalog_captured);
                        async move {
                            assert_eq!(headers["authorization"], "Bearer test-access-token");
                            assert_eq!(headers["chatgpt-account-id"], "test-account");
                            assert!(
                                uri.query()
                                    .is_some_and(|q| q.starts_with("client_version="))
                            );
                            captured
                                .lock()
                                .unwrap()
                                .push(serde_json::json!({"method":"catalog"}));
                            Json(serde_json::json!({"models": [{
                                "slug":"future-codex-model",
                                "supported_reasoning_levels":[{"effort":"low"},{"effort":"xhigh"}]
                            }]}))
                        }
                    },
                ),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some(format!("http://{addr}")),
            zeroclaw_dir: Some(temp_dir.path().to_path_buf()),
            secrets_encrypt: false,
            ..ModelProviderRuntimeOptions::default()
        };
        let provider = OpenAiCodexModelProvider::new("test", &options, Some("test-key")).unwrap();

        (provider, captured, server_handle, temp_dir, proxy_guard)
    }

    const COMPLETED_SSE: &str = "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"output_text\":\"ok\"}}\n\ndata: [DONE]\n";

    #[test]
    fn developer_prompt_model_matcher_table() {
        for model in [
            "gpt-6.2",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "GPT-6.2-Sol",
            "openai/gpt-6.2-sol",
            "us.openai.gpt-6.2-astra",
            "us-east-1.openai.gpt-6.2",
            "openai.gpt-6.2",
            "gpt-6.3",
            "gpt-6.10",
            "gpt-6.10-mini",
            "gpt-7",
            "gpt-7.0",
            "gpt-7-mini",
            "openai/gpt-12.1",
        ] {
            assert!(uses_developer_prompt_input(model), "{model} should match");
        }
        for model in [
            "",
            "gpt-6",
            "gpt-6-mini",
            "gpt-6.0",
            "gpt-6.1",
            "gpt-6.1-sol",
            "gpt-5.5",
            "gpt-5-codex",
            "gpt-4o",
            "gpt-4.1",
            "gpt-oss-120b",
            "gpt-6.2x",
            "gpt-6.2.1",
            "gpt-",
            "o3",
            "o4-mini",
            "claude-sonnet-5-5",
            "anthropic/gpt-6.2-sol",
            "xai/grok-6.2",
            "grok-6.2",
            "my-gpt-6.2",
            "gpt6.2",
            "not-gpt-6.2-sol",
            "mistral/not-openai.gpt-6.2",
            "not-openai.gpt-6.2",
            "spoofopenai.gpt-6.2",
            "arbitrary/openai/gpt-6.2",
            "openai/openai/gpt-6.2",
            "openai/us.openai.gpt-6.2",
            "evil.us.openai.gpt-6.2",
            ".openai.gpt-6.2",
            "us_east.openai.gpt-6.2",
            "gpt-7.",
            "gpt-7.-mini",
            "gpt-6.",
            "openai/gpt-6.2/x",
        ] {
            assert!(
                !uses_developer_prompt_input(model),
                "{model} must keep the legacy instructions shape"
            );
        }
    }

    #[test]
    fn build_responses_input_gpt62_moves_system_prompt_to_leading_developer_item() {
        let messages = vec![
            ChatMessage::system("stable prompt"),
            ChatMessage::user("hi"),
            ChatMessage::system("late system"),
            ChatMessage::assistant("hello"),
            ChatMessage::user("again"),
        ];
        let (instructions, input) = build_responses_input(&messages, "openai/gpt-6.2-sol");
        assert_eq!(instructions, None);
        assert_eq!(
            input[0],
            serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": "stable prompt\n\nlate system"}],
            })
        );
        let roles: Vec<_> = input
            .iter()
            .map(|item| item["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["developer", "user", "assistant", "user"]);

        // Legacy shape for the same history stays byte-for-byte unchanged.
        let (legacy, legacy_input) = build_responses_input(&messages, "gpt-6.1");
        assert_eq!(legacy.as_deref(), Some("stable prompt\n\nlate system"));
        assert_eq!(legacy_input, input[1..]);
    }

    #[test]
    fn build_responses_input_gpt62_keeps_fallback_identity_and_skips_empty_prompt() {
        let messages = vec![ChatMessage::user("hi")];
        let (instructions, input) = build_responses_input(&messages, "gpt-6.2-astra");
        assert_eq!(instructions, None);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["text"], DEFAULT_CODEX_INSTRUCTIONS);
        assert_eq!(input.len(), 2);

        // An empty system prompt yields no developer item and no instructions.
        let (instructions, input) =
            build_responses_input(&[ChatMessage::system("")], "gpt-6.2-astra");
        assert_eq!(instructions, None);
        assert!(input.is_empty());

        // Whitespace-only system content is never trimmed; legacy keeps it too.
        let ws = [ChatMessage::system("  \n "), ChatMessage::user("hi")];
        let (instructions, input) = build_responses_input(&ws, "gpt-6.2-astra");
        assert_eq!(instructions, None);
        assert_eq!(input[0]["content"][0]["text"], "  \n ");
        let (legacy, _) = build_responses_input(&ws, "gpt-6.1");
        assert_eq!(legacy.as_deref(), Some("  \n "));
        let (legacy, _) = build_responses_input(&[ChatMessage::system("")], "gpt-6.1");
        assert_eq!(legacy.as_deref(), Some(""));
    }

    #[test]
    fn build_responses_input_gpt62_image_suffix_matches_legacy() {
        let messages = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("look [IMAGE:data:image/png;base64,abc]"),
        ];
        let (_, legacy) = build_responses_input(&messages, "gpt-6.1");
        let (_, input) = build_responses_input(&messages, "gpt-6.2-sol");
        assert_eq!(&input[1..], legacy.as_slice());
        assert_eq!(input[1]["content"][1]["type"], "input_image");
    }

    #[test]
    fn build_responses_input_gpt62_keeps_tool_and_reasoning_replay_order() {
        let assistant = serde_json::json!({
            "content": "calling",
            "tool_calls": [{"id": "call_1", "name": "shell", "arguments": "{}"}],
            "reasoning_content": encode_responses_history_items(
                &[
                    serde_json::json!({"type": "reasoning", "id": "rs_1", "summary": []}),
                    serde_json::json!({"type": "function_call", "call_id": "call_1", "name": "shell", "arguments": "{}"}),
                ],
                true,
            ),
        });
        let tool = serde_json::json!({"tool_call_id": "call_1", "content": "done"});
        let messages = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("run it"),
            ChatMessage::assistant(assistant.to_string()),
            ChatMessage::tool(tool.to_string()),
        ];
        let (_, legacy) = build_responses_input(&messages, "gpt-6.1");
        let (instructions, input) = build_responses_input(&messages, "gpt-6.2-sol");
        assert_eq!(instructions, None);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(&input[1..], legacy.as_slice());
        let kinds: Vec<_> = input[1..]
            .iter()
            .map(|item| response_item_type(item).unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "message",
                "message",
                "reasoning",
                "function_call",
                "function_call_output"
            ]
        );
    }

    fn assert_developer_shape(body: &serde_json::Value, prompt: &str) {
        assert!(
            body.get("instructions").is_none(),
            "instructions key must be absent: {body}"
        );
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], prompt);
        assert_eq!(
            body.to_string().matches(prompt).count(),
            1,
            "prompt must appear exactly once on the wire"
        );
        assert_eq!(input[1]["role"], "user");
    }

    async fn drain_stream(provider: &OpenAiCodexModelProvider, model: &str, tools: &[ToolSpec]) {
        let messages = vec![
            ChatMessage::system("PROMPT-UNIQUE"),
            ChatMessage::user("hi"),
        ];
        let mut stream = provider.stream_chat(
            ProviderChatRequest {
                messages: &messages,
                tools: Some(tools),
                thinking_level: None,
                thinking: None,
            },
            model,
            None,
            StreamOptions::new(true),
        );
        while let Some(event) = stream.next().await {
            event.expect("stream event");
        }
    }

    #[tokio::test]
    async fn codex_requests_use_developer_prompt_for_gpt62_and_legacy_otherwise() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider((0..6).map(|_| MockCodexReply::Sse(COMPLETED_SSE)).collect()).await;
        let messages = vec![
            ChatMessage::system("PROMPT-UNIQUE"),
            ChatMessage::user("hi"),
        ];
        let tools = vec![ToolSpec::new(
            "shell",
            "run",
            serde_json::json!({"type": "object"}),
        )];
        for model in ["gpt-6.2-sol", "openai/gpt-6.2-astra", "gpt-6.1"] {
            provider
                .chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: Some(&tools),
                        thinking_level: None,
                        thinking: None,
                    },
                    model,
                    None,
                )
                .await
                .expect("non-streaming chat");
            drain_stream(&provider, model, &tools).await;
        }
        server_handle.abort();

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 6);
        // Order: chat(sol), stream(sol), chat(astra), stream(astra), chat(6.1), stream(6.1).
        for body in &requests[..4] {
            assert_developer_shape(body, "PROMPT-UNIQUE");
        }
        for body in &requests[..] {
            assert_eq!(body["tools"][0]["name"], "shell", "{body}");
        }
        assert_eq!(requests[2]["model"], "gpt-6.2-astra");
        for body in &requests[4..] {
            assert_eq!(body["instructions"], "PROMPT-UNIQUE");
            assert_eq!(body["input"][0]["role"], "user");
            assert_eq!(body["input"].as_array().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn codex_gpt62_non_streaming_retry_preserves_developer_prompt() {
        use zeroclaw_api::model_provider::{GenerationAttemptBudget, ToolRoundPolicy};

        let messages = [
            ChatMessage::system("PROMPT-UNIQUE"),
            ChatMessage::user("hi"),
        ];
        for bounded in [false, true] {
            let (provider, captured, server, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
                MockCodexReply::Sse("data: not-json\n\n"),
                MockCodexReply::Json(serde_json::json!({"output_text": "ok", "output": []})),
            ])
            .await;
            let request = ProviderChatRequest::new(&messages);
            let result = if bounded {
                let budget = GenerationAttemptBudget::new(2);
                let result = provider
                    .chat_with_attempt_budget(
                        request,
                        "gpt-6.2-astra",
                        None,
                        ToolRoundPolicy::Batch,
                        &budget,
                    )
                    .await
                    .expect("bounded non-streaming recovery");
                assert_eq!(budget.remaining(), 0);
                result
            } else {
                provider
                    .chat(request, "gpt-6.2-astra", None)
                    .await
                    .expect("non-streaming recovery")
            };
            assert_eq!(result.text.as_deref(), Some("ok"));
            server.abort();

            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0]["stream"], true);
            assert_eq!(requests[1]["stream"], false);
            for body in requests.iter() {
                assert_developer_shape(body, "PROMPT-UNIQUE");
            }
            assert_eq!(requests[0]["input"], requests[1]["input"]);
        }
    }

    #[test]
    fn provider_construction_carries_operator_multimodal_policy() {
        let multimodal = zeroclaw_config::schema::MultimodalConfig {
            max_images: 1,
            max_image_size_mb: 2,
            ..Default::default()
        };

        let options = ModelProviderRuntimeOptions {
            multimodal,
            ..ModelProviderRuntimeOptions::default()
        };
        let provider = OpenAiCodexModelProvider::new("test", &options, None).unwrap();

        // Every `prepare_messages_for_provider` call in this adapter uses this
        // field; defaults would drop the operator's image limits.
        assert_eq!(provider.multimodal.max_images, 1);
        assert_eq!(provider.multimodal.max_image_size_mb, 2);
    }

    #[tokio::test]
    async fn codex_responses_provider_honors_runtime_proxy_after_construction() {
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

        let temp_dir = tempfile::tempdir().unwrap();
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some(format!("http://{direct_addr}")),
            zeroclaw_dir: Some(temp_dir.path().to_path_buf()),
            secrets_encrypt: false,
            ..ModelProviderRuntimeOptions::default()
        };
        let provider = OpenAiCodexModelProvider::new("test", &options, Some("test-key")).unwrap();

        set_runtime_proxy_config(ProxyConfig {
            enabled: true,
            http_proxy: Some(format!("http://{proxy_addr}")),
            scope: ProxyScope::Services,
            services: vec!["model_provider.openai".to_string()],
            ..Default::default()
        });

        let request = ResponsesRequest {
            model: "gpt-5".to_string(),
            input: vec![serde_json::json!({
                "role": "user",
                "content": "hello"
            })],
            instructions: Some(DEFAULT_CODEX_INSTRUCTIONS.to_string()),
            store: false,
            stream: true,
            text: ResponsesTextOptions {
                verbosity: "medium".to_string(),
            },
            reasoning: ResponsesReasoningOptions {
                effort: "medium".to_string(),
                summary: "auto".to_string(),
            },
            include: vec!["reasoning.encrypted_content".to_string()],
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            prompt_cache_key: None,
        };
        let request_builder =
            provider.responses_request_builder("test-key", None, None, true, &request);
        set_runtime_proxy_config(ProxyConfig::default());

        let response_body: serde_json::Value = request_builder
            .json(&request)
            .send()
            .await
            .expect("codex Responses request should succeed through runtime proxy")
            .json()
            .await
            .expect("proxy should return a Responses-shaped JSON body");

        proxy_server.abort();
        direct_server.abort();

        assert_eq!(
            response_body
                .get("output_text")
                .and_then(serde_json::Value::as_str),
            Some("proxied")
        );
        assert_eq!(
            proxy_hits.load(Ordering::SeqCst),
            1,
            "runtime proxy server should receive the Codex Responses request"
        );
        assert_eq!(
            direct_hits.load(Ordering::SeqCst),
            0,
            "direct Codex Responses endpoint must not be contacted when runtime proxy applies"
        );
    }

    #[test]
    fn extracts_output_text_first() {
        let response = ResponsesResponse {
            output: vec![],
            output_text: Some("hello".into()),
            usage: None,
            status: None,
            error: None,
            incomplete_details: None,
        };
        assert_eq!(extract_responses_text(&response).as_deref(), Some("hello"));
    }

    #[test]
    fn extracts_nested_output_text() {
        let response = ResponsesResponse {
            output: vec![serde_json::json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {
                        "type": "output_text",
                        "text": "nested"
                    }
                ]
            })],
            output_text: None,
            usage: None,
            status: None,
            error: None,
            incomplete_details: None,
        };
        assert_eq!(extract_responses_text(&response).as_deref(), Some("nested"));
    }

    #[test]
    fn parses_responses_usage_without_synthesizing_missing_fields() {
        let usage = parse_responses_usage(Some(&serde_json::json!({
            "input_tokens": 120,
            "input_tokens_details": {"cached_tokens": 45},
            "output_tokens": 30
        })))
        .expect("valid usage should be reported");
        assert_eq!(usage.input_tokens, Some(120));
        assert_eq!(usage.cached_input_tokens, Some(45));
        assert_eq!(usage.output_tokens, Some(30));

        let partial = parse_responses_usage(Some(&serde_json::json!({
            "input_tokens": "not-a-number",
            "output_tokens": 7,
            "input_tokens_details": {"cached_tokens": null}
        })))
        .expect("a valid optional field should survive malformed siblings");
        assert_eq!(partial.input_tokens, None);
        assert_eq!(partial.cached_input_tokens, None);
        assert_eq!(partial.output_tokens, Some(7));
        assert!(parse_responses_usage(None).is_none());
        assert!(parse_responses_usage(Some(&serde_json::json!({}))).is_none());
    }

    #[test]
    fn parses_responses_usage_reasoning_tokens() {
        let usage = parse_responses_usage(Some(&serde_json::json!({
            "input_tokens": 50,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 400,
            "output_tokens_details": {"reasoning_tokens": 320},
            "total_tokens": 450
        })))
        .expect("valid usage should be reported");
        assert_eq!(usage.output_tokens, Some(400));
        assert_eq!(usage.reasoning_tokens, Some(320));

        let no_details = parse_responses_usage(Some(&serde_json::json!({
            "input_tokens": 5,
            "output_tokens": 7
        })))
        .expect("valid usage should be reported");
        assert_eq!(no_details.reasoning_tokens, None);
    }

    #[test]
    fn completed_stream_event_emits_authoritative_usage() {
        let mut state = ResponsesStreamState::default();
        let events = process_sse_chunk(
            "data: {\"type\":\"response.completed\",\"response\":{\"output_text\":\"done\",\"usage\":{\"input_tokens\":120,\"input_tokens_details\":{\"cached_tokens\":45},\"output_tokens\":30}}}",
            &mut state,
        )
        .expect("completed event should parse");

        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Usage(TokenUsage {
                input_tokens: Some(120),
                cached_input_tokens: Some(45),
                cache_creation_input_tokens: None,
                output_tokens: Some(30),
                ..
            })]
        ));
        assert_eq!(
            state.usage.as_ref().and_then(|usage| usage.input_tokens),
            Some(120)
        );
    }

    #[test]
    fn completed_stream_event_omits_usage_when_provider_does_not_report_it() {
        let mut state = ResponsesStreamState::default();
        let events = process_sse_chunk(
            "data: {\"type\":\"response.completed\",\"response\":{\"output_text\":\"done\"}}",
            &mut state,
        )
        .expect("completed event should parse");

        assert!(events.is_empty());
        assert!(state.usage.is_none());
    }

    #[test]
    fn completed_stream_event_orders_fallback_tool_call_before_usage() {
        let mut state = ResponsesStreamState::default();
        let events = process_sse_chunk(
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"echo\",\"arguments\":\"{}\"}],\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}",
            &mut state,
        )
        .expect("completed event should parse");

        assert!(matches!(
            events.as_slice(),
            [StreamEvent::ToolCall(_), StreamEvent::Usage(_)]
        ));
    }

    #[test]
    fn done_alias_does_not_emit_usage() {
        let mut state = ResponsesStreamState::default();
        let events = process_sse_chunk(
            "data: {\"type\":\"response.done\",\"response\":{\"output_text\":\"done\",\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}",
            &mut state,
        )
        .expect("done alias should parse");

        assert!(events.is_empty());
        assert!(state.usage.is_none());
    }

    #[tokio::test]
    async fn goal_string_usage_preserves_codex_request_and_text() {
        let (mut provider, captured, server, _temp_dir, _proxy_guard) =
            mock_codex_provider(vec![MockCodexReply::Json(serde_json::json!({
                "output_text": "ok", "output": [],
                "usage": {"input_tokens": 8, "output_tokens": 3}
            }))])
            .await;
        provider.multimodal.max_images = 1;
        let dispatch = crate::dispatch::ProviderDispatch::new(std::sync::Arc::new(provider));
        let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
        let image = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let message = format!("hello [IMAGE:{image}] [IMAGE:{image}]");
        let text = scope
            .scope(dispatch.chat_with_system(Some("system"), &message, "gpt-5-codex", Some(0.4)))
            .await
            .unwrap();
        let report = scope.take();
        server.abort();
        assert_eq!(text, "ok");
        assert!(
            matches!(report.attempts()[0].outcome(), crate::dispatch::AttemptUsageOutcome::Complete(usage)
            if usage.input_tokens == Some(8) && usage.output_tokens == Some(3))
        );
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["model"], "gpt-5-codex");
        assert_eq!(requests[0]["instructions"], "system");
        assert!(requests[0]["input"].to_string().contains("hello"));
        assert_eq!(
            requests[0]["input"]
                .to_string()
                .matches("input_image")
                .count(),
            1
        );
        assert!(requests[0].get("temperature").is_none());
    }

    #[tokio::test]
    async fn goal_string_usage_distinguishes_codex_responses_cache_shapes() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, InvalidUsageReason};

        let (provider, _, server, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
            MockCodexReply::Json(serde_json::json!({
                "output_text":"ok","usage":{"input_tokens":8,"output_tokens":3}
            })),
            MockCodexReply::Json(serde_json::json!({
                "output_text":"ok","usage":{"input_tokens":8,"output_tokens":3,"input_tokens_details":{"cached_tokens":0}}
            })),
            MockCodexReply::Sse(r#"data: {"type":"response.completed","response":{"output_text":"ok","usage":{"input_tokens":8,"output_tokens":3,"input_tokens_details":{"cached_tokens":2}}}}"#),
            MockCodexReply::Sse(r#"data: {"type":"response.completed","response":{"output_text":"ok","usage":{"input_tokens":8,"output_tokens":3,"input_tokens_details":{"cached_tokens":"bad"}}}}"#),
        ])
        .await;
        let dispatch = crate::dispatch::ProviderDispatch::from_ref(&provider);
        for (index, cache) in [None, Some(0), Some(2), None].into_iter().enumerate() {
            let scope = AccountedChatScope::new_with_string_usage();
            assert_eq!(
                scope
                    .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                    .await
                    .unwrap(),
                "ok"
            );
            let report = scope.take();
            let usage = match report.attempts()[0].outcome() {
                AttemptUsageOutcome::Complete(usage) if index < 3 => usage,
                AttemptUsageOutcome::Invalid {
                    observed: usage,
                    reason: InvalidUsageReason::MalformedUsage,
                } if index == 3 => usage,
                other => panic!("unexpected cache case {index}: {other:?}"),
            };
            assert_eq!(
                (
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_input_tokens
                ),
                (Some(8), Some(3), cache)
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn goal_string_usage_settles_both_codex_requests_after_decode_retry() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};

        for first in [
            MockCodexReply::Json(serde_json::json!({
                "output":null,"usage":{"input_tokens":12,"output_tokens":3}
            })),
            MockCodexReply::Sse(
                r#"data: {"type":"response.completed","response":{"output":null,"usage":{"input_tokens":12,"output_tokens":3}}}"#,
            ),
            MockCodexReply::Sse(concat!(
                r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
                "\n\n",
                r#"data: {"type":"response.completed","response":{"output":null,"usage":{"input_tokens":12,"output_tokens":3}}}"#,
            )),
        ] {
            let (provider, captured, server, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
                first,
                MockCodexReply::Json(serde_json::json!({
                    "output_text":"fallback","usage":{"input_tokens":7,"output_tokens":2}
                })),
            ])
            .await;
            let dispatch = ProviderDispatch::from_ref(&provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let result = scope
                .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                .await;
            assert_eq!(result.unwrap(), "fallback");
            scope.mark_logical_success();
            let report = scope.take();
            assert_eq!(report.attempts().len(), 2);
            assert_eq!(report.rejected_attempts().len(), 1);
            assert!(report.accepted_route().is_some());
            for (attempt, (input, output)) in report.attempts().iter().zip([(12, 3), (7, 2)]) {
                assert!(
                    matches!(attempt.outcome(), AttemptUsageOutcome::Complete(usage)
                    if usage.input_tokens == Some(input) && usage.output_tokens == Some(output))
                );
            }
            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0]["stream"], true);
            assert_eq!(requests[1]["stream"], false);
            server.abort();
        }
    }

    #[tokio::test]
    async fn goal_string_usage_retains_final_codex_terminal_cause_after_decode_retry() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};

        for second in [
            MockCodexReply::Json(serde_json::json!({
                "status":"failed","output":null,"usage":{"input_tokens":8,"output_tokens":3}
            })),
            MockCodexReply::Sse(
                r#"data: {"type":"response.failed","response":{"usage":{"input_tokens":8,"output_tokens":3}}}"#,
            ),
        ] {
            let (provider, captured, server, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
                MockCodexReply::Json(serde_json::json!({
                    "output":null,"usage":{"input_tokens":12,"output_tokens":4}
                })),
                second,
            ])
            .await;
            let dispatch = ProviderDispatch::from_ref(&provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let error = scope
                .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                .await
                .unwrap_err();
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<ResponsesStreamApiError>())
            );
            let message = error.to_string();
            assert!(message.contains("OpenAI Codex JSON parse failed"));
            assert!(message.contains("response did not complete"));
            let report = scope.take();
            assert!(report.accepted_route().is_none());
            assert_eq!(report.attempts().len(), 2);
            assert_eq!(report.rejected_attempts().len(), 2);
            for (attempt, (input, output)) in report.attempts().iter().zip([(12, 4), (8, 3)]) {
                assert!(
                    matches!(attempt.outcome(), AttemptUsageOutcome::Complete(usage)
                    if (usage.input_tokens, usage.output_tokens) == (Some(input), Some(output)))
                );
            }
            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0]["stream"], true);
            assert_eq!(requests[1]["stream"], false);
            server.abort();
        }
    }

    #[tokio::test]
    async fn goal_string_usage_rejects_unsuccessful_codex_body_status_without_retry() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};

        for (reply, expected_error) in [
            (
                MockCodexReply::Json(serde_json::json!({
                    "status":"incomplete","output_text":"partial",
                    "usage":{"input_tokens":8,"output_tokens":3}
                })),
                Some("response did not complete"),
            ),
            (
                MockCodexReply::Json(serde_json::json!({
                    "status":"in_progress","output_text":"partial",
                    "usage":{"input_tokens":8,"output_tokens":3}
                })),
                Some("response did not complete"),
            ),
            (
                MockCodexReply::Json(serde_json::json!({
                    "status":{},"output_text":"partial",
                    "usage":{"input_tokens":8,"output_tokens":3}
                })),
                Some("response did not complete"),
            ),
            (
                MockCodexReply::Json(serde_json::json!({
                    "status":null,"output_text":"partial",
                    "usage":{"input_tokens":8,"output_tokens":3}
                })),
                Some("response did not complete"),
            ),
            (
                MockCodexReply::Json(serde_json::json!({
                    "status":"failed","output_text":"partial","error":{"message":"native failure"},
                    "usage":{"input_tokens":8,"output_tokens":3}
                })),
                Some("native failure"),
            ),
            (
                MockCodexReply::Json(serde_json::json!({
                    "status":"failed","output":null,"error":{"message":"native failure"},
                    "usage":{"input_tokens":8,"output_tokens":3}
                })),
                Some("native failure"),
            ),
            (
                MockCodexReply::Sse(concat!(
                    r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
                    "\n\n",
                    r#"data: {"type":"response.completed","response":{"status":"failed","usage":{"input_tokens":8,"output_tokens":3}}}"#,
                )),
                Some("response did not complete"),
            ),
            (
                MockCodexReply::Json(serde_json::json!({
                    "status":"completed","output_text":"done",
                    "usage":{"input_tokens":8,"output_tokens":3}
                })),
                None,
            ),
            (
                MockCodexReply::Json(serde_json::json!({
                    "output_text":"done","usage":{"input_tokens":8,"output_tokens":3}
                })),
                None,
            ),
            (
                MockCodexReply::Sse(concat!(
                    "{\n\n",
                    r#""data: ignored":"inline data: marker","output_text":"done","usage":{"input_tokens":8,"output_tokens":3}}"#,
                )),
                None,
            ),
        ] {
            let (provider, captured, server, _temp_dir, _proxy_guard) =
                mock_codex_provider(vec![reply]).await;
            let dispatch = ProviderDispatch::from_ref(&provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let result = scope
                .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                .await;
            let successful = expected_error.is_none();
            if let Some(expected) = expected_error {
                let error = result.unwrap_err();
                let terminal = error.downcast_ref::<ResponsesStreamApiError>().unwrap();
                assert_eq!(terminal.0, expected);
            } else {
                assert_eq!(result.unwrap(), "done");
                scope.mark_logical_success();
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
            assert_eq!(captured.lock().unwrap().len(), 1);
            server.abort();
        }
    }

    #[tokio::test]
    async fn goal_string_usage_preserves_http_responses_rejection_in_both_adapters() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};
        use crate::openai::OpenAiResponsesModelProvider;

        const BODY: &str = r#"{"error":{"message":"hardware quota"},"usage":{"input_tokens":8,"output_tokens":3}}"#;
        let status = axum::http::StatusCode::TOO_MANY_REQUESTS;
        let (codex, captured, server, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
            MockCodexReply::Status(status, BODY),
            MockCodexReply::Status(status, BODY),
        ])
        .await;
        let base_url = codex.responses_url.strip_suffix("/responses").unwrap();
        let openai = OpenAiResponsesModelProvider::builder("fixture")
            .api_url(base_url)
            .credential(Some("test-key"))
            .build();
        for provider in [&codex as &dyn ModelProvider, &openai] {
            let dispatch = ProviderDispatch::from_ref(provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let error = scope
                .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("hardware quota"));
            let report = scope.take();
            let [attempt] = report.attempts() else {
                panic!("expected one rejected HTTP request");
            };
            assert!(matches!(
                attempt.outcome(),
                AttemptUsageOutcome::Complete(usage)
                    if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3))
            ));
            assert_eq!(report.rejected_attempts().len(), 1);
            assert!(report.accepted_route().is_none());
        }
        assert_eq!(captured.lock().unwrap().len(), 2);
        server.abort();
    }

    #[test]
    fn sse_frame_cursor_does_not_treat_split_crlf_as_blank_line() {
        let mut frames = ResponsesSseFrames::default();
        let prefix = "{extension}: café\r\ndata: {}";
        let mut input = format!("{prefix}\r");
        assert_eq!(frames.next(&input).unwrap(), None);
        input.push('\n');
        assert_eq!(frames.next(&input).unwrap(), None);
        input.push('\r');
        assert_eq!(
            frames.next(&input).unwrap(),
            Some("{extension}: café\r\ndata: {}\r\n")
        );
        input.push_str("\ndata: {}\r\r");
        assert_eq!(frames.next(&input).unwrap(), Some(""));
        assert_eq!(frames.next(&input).unwrap(), Some("data: {}\r"));
        assert_eq!(frames.next(&input).unwrap(), None);
        assert!(frames.remaining(&input).unwrap().is_empty());
    }

    #[test]
    fn sse_frame_cursor_rejects_invalid_offsets() {
        let mut frames = ResponsesSseFrames {
            scanned: 1,
            ..Default::default()
        };
        assert!(frames.next("é").is_err());

        let mut frames = ResponsesSseFrames {
            frame_start: 1,
            line_start: 2,
            scanned: 2,
        };
        assert!(frames.next("é\n").is_err());
        assert!(frames.remaining("é").is_err());
    }

    #[tokio::test]
    async fn goal_string_usage_codex_terminal_frame_precedes_reader_completion() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};
        use axum::body::{Body, Bytes};

        const FAILED: &str = concat!(
            "[extension]: ignored\n\n: keepalive\n\n",
            r#"data: {"type":"response.failed","response":{"error":{"message":"native failure"},"usage":{"input_tokens":8,"output_tokens":3}}}"#,
            "\n\r\n"
        );
        const INCOMPLETE: &str = concat!(
            "\u{feff}id: 1\r\n",
            r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":8,"output_tokens":3}}}"#,
            "\r\r"
        );
        let trailing_invalid_utf8 = [FAILED.as_bytes(), &[0xff]].concat();
        let unterminated_body = futures_util::stream::iter([Ok::<_, std::io::Error>(
            Bytes::from_static(INCOMPLETE.as_bytes()),
        )])
        .chain(futures_util::stream::pending());

        for (reply, reason) in [
            (
                MockCodexReply::SseBody(Body::from(trailing_invalid_utf8)),
                "native failure",
            ),
            (MockCodexReply::TruncatedSse(FAILED), "native failure"),
            (
                MockCodexReply::SseBody(Body::from_stream(unterminated_body)),
                "max_output_tokens",
            ),
        ] {
            let (provider, captured, server, _temp_dir, _proxy_guard) =
                mock_codex_provider(vec![reply]).await;
            let dispatch = ProviderDispatch::from_ref(&provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                scope.scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None)),
            )
            .await
            .expect("a framed failure does not need EOF")
            .unwrap_err();
            let terminal = err
                .downcast_ref::<ResponsesStreamApiError>()
                .unwrap_or_else(|| panic!("expected framed {reason}: {err:#}"));
            assert_eq!(terminal.0, reason);
            assert_eq!(captured.lock().unwrap().len(), 1);
            let report = scope.take();
            assert_eq!(report.rejected_attempts().len(), 1);
            assert!(report.accepted_route().is_none());
            assert!(matches!(
                report.attempts()[0].outcome(),
                AttemptUsageOutcome::Complete(usage)
                    if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3))
            ));
            server.abort();
        }
    }

    #[tokio::test]
    async fn goal_string_usage_codex_eof_does_not_dispatch_an_unfinished_event() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};
        use axum::body::Body;

        const DELTA: &str = concat!(
            "[extension]: ignored\n\n",
            r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
            "\n\n"
        );
        const TERMINAL: &str = concat!(
            r#"data: {"type":"response.completed","response":{"output_text":"partial","usage":{"input_tokens":8,"output_tokens":3}}}"#,
            "\n"
        );
        for (prefix, framed) in [("", false), (DELTA, false), (DELTA, true)] {
            let body = format!("{prefix}{TERMINAL}{}", if framed { "\n" } else { "" });
            let mut replies = vec![MockCodexReply::SseBody(Body::from(body))];
            if !framed {
                replies.push(MockCodexReply::Json(serde_json::json!({
                    "output_text":"fallback","usage":{"input_tokens":5,"output_tokens":2}
                })));
            }
            let (provider, captured, server, _temp_dir, _proxy_guard) =
                mock_codex_provider(replies).await;
            let dispatch = ProviderDispatch::from_ref(&provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let answer = scope
                .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                .await
                .unwrap();
            assert_eq!(answer, if framed { "partial" } else { "fallback" });
            scope.mark_logical_success();
            let report = scope.take();
            assert!(report.accepted_route().is_some());
            assert_eq!(report.attempts().len(), if framed { 1 } else { 2 });
            assert!(report.rejected_attempts().is_empty());
            if !framed {
                assert!(matches!(
                    report.attempts()[0].outcome(),
                    AttemptUsageOutcome::Missing
                ));
            }
            let expected_usage = if framed {
                (Some(8), Some(3))
            } else {
                (Some(5), Some(2))
            };
            assert!(matches!(
                report.attempts().last().unwrap().outcome(),
                AttemptUsageOutcome::Complete(usage)
                    if (usage.input_tokens, usage.output_tokens) == expected_usage
            ));
            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), report.attempts().len());
            assert_eq!(requests[0]["stream"], true);
            if !framed {
                assert_eq!(requests[1]["stream"], false);
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn goal_string_usage_codex_broken_body_stays_unknown_after_decode_retry() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};

        let (provider, captured, server, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
            MockCodexReply::TruncatedSse("data: {"),
            MockCodexReply::Json(serde_json::json!({
                "output_text":"fallback","usage":{"input_tokens":8,"output_tokens":3}
            })),
        ])
        .await;
        let dispatch = ProviderDispatch::from_ref(&provider);
        let scope = AccountedChatScope::new_with_string_usage();
        let response = scope
            .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
            .await
            .unwrap();
        assert_eq!(response, "fallback");
        scope.mark_logical_success();
        let report = scope.take();
        let [interrupted, accepted] = report.attempts() else {
            panic!("expected interrupted request followed by its ordinary retry");
        };
        assert!(matches!(
            interrupted.outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
        assert!(matches!(
            accepted.outcome(),
            AttemptUsageOutcome::Complete(usage)
                if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3))
        ));
        assert!(report.accepted_route().is_some());
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["stream"], true);
        assert_eq!(requests[1]["stream"], false);
        server.abort();
    }

    #[tokio::test]
    async fn goal_codex_structured_retry_and_reliable_fallback_keep_every_attempt() {
        use crate::dispatch::{AttemptUsageOutcome, CallAccountingState, ProviderDispatch};
        use crate::reliable::ReliableModelProvider;

        const BILLED: &str = r#"data: {"type":"response.failed","response":{"error":{"message":"overloaded"},"usage":{"input_tokens":8,"output_tokens":3}}}"#;
        const ZERO: &str = r#"data: {"type":"response.failed","response":{"error":{"message":"overloaded"},"usage":{"input_tokens":0,"output_tokens":0}}}"#;
        for (truncated, failed) in [(true, BILLED), (true, ZERO), (false, BILLED), (false, ZERO)] {
            let mut replies = Vec::new();
            if truncated {
                replies.push(MockCodexReply::TruncatedSse("data: {"));
            }
            replies.push(MockCodexReply::Sse(failed));
            replies.push(MockCodexReply::Json(serde_json::json!({
                "output_text":"fallback","usage":{"input_tokens":15,"output_tokens":3}
            })));
            let (primary, captured, server, _temp_dir, _proxy_guard) =
                mock_codex_provider(replies).await;
            let mut backup = primary.clone();
            backup.alias = "backup".into();
            let reliable = ReliableModelProvider::new(
                "test",
                vec![
                    ("openai_codex.primary".into(), Box::new(primary)),
                    ("openai_codex.backup".into(), Box::new(backup)),
                ],
                0,
                1,
            );
            let outcome = ProviderDispatch::from_ref(&reliable)
                .chat_accounted_outcome(
                    ProviderChatRequest {
                        messages: &[ChatMessage::user("hello")],
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "gpt-5-codex",
                    None,
                )
                .await;
            let response = outcome.result.unwrap().response;
            assert_eq!(response.text.as_deref(), Some("fallback"));
            let report = outcome.accounting;
            let attempts = report.attempts();
            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), if truncated { 3 } else { 2 });
            assert_eq!(attempts.len(), requests.len(), "{attempts:?}");
            assert_eq!(requests[0]["stream"], true);
            assert_eq!(requests[1]["stream"], !truncated);
            let attempts = if truncated {
                assert_eq!(requests[2]["stream"], true);
                assert_eq!(
                    report.accounting_state(),
                    CallAccountingState::OutcomeUnknown
                );
                assert_eq!(attempts[0].provider_ref(), "openai_codex.primary");
                assert!(matches!(
                    attempts[0].outcome(),
                    AttemptUsageOutcome::OutcomeUnknown { observed: None }
                ));
                &attempts[1..]
            } else {
                assert_eq!(report.accounting_state(), CallAccountingState::Complete);
                attempts
            };
            let [rejected, accepted] = attempts else {
                panic!("expected a failed response and its fallback");
            };
            assert_eq!(rejected.provider_ref(), "openai_codex.primary");
            if failed == ZERO {
                assert!(matches!(
                    rejected.outcome(),
                    AttemptUsageOutcome::RejectedBeforeGeneration
                ));
            } else {
                assert!(matches!(
                    rejected.outcome(),
                    AttemptUsageOutcome::Complete(usage)
                        if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3))
                ));
            }
            assert_eq!(accepted.provider_ref(), "openai_codex.backup");
            assert_eq!(
                report.accepted_route().unwrap().provider_ref(),
                accepted.provider_ref()
            );
            assert!(matches!(
                accepted.outcome(),
                AttemptUsageOutcome::Complete(usage)
                    if (usage.input_tokens, usage.output_tokens) == (Some(15), Some(3))
            ));
            server.abort();
        }
    }

    #[tokio::test]
    async fn goal_string_usage_preserves_ordinary_codex_json_status_and_decode_retry() {
        let (provider, captured, server, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
            MockCodexReply::Json(serde_json::json!({
                "status":"incomplete","output_text":"partial",
                "usage":{"input_tokens":8,"output_tokens":3}
            })),
            MockCodexReply::Json(serde_json::json!({
                "status":"failed","output":null,
                "usage":{"input_tokens":8,"output_tokens":3}
            })),
            MockCodexReply::Json(serde_json::json!({"output_text":"fallback"})),
        ])
        .await;
        assert_eq!(
            provider
                .chat_with_system(None, "hello", "gpt-5-codex", None)
                .await
                .unwrap(),
            "partial"
        );
        assert_eq!(captured.lock().unwrap().len(), 1);
        assert_eq!(
            provider
                .chat_with_system(None, "hello", "gpt-5-codex", None)
                .await
                .unwrap(),
            "fallback"
        );
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["stream"], true);
        assert_eq!(requests[1]["stream"], true);
        assert_eq!(requests[2]["stream"], false);
        server.abort();
    }

    #[tokio::test]
    async fn chat_propagates_non_streaming_responses_usage() {
        let (provider, _captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider(vec![MockCodexReply::Json(serde_json::json!({
                "output_text": "ok",
                "output": [],
                "usage": {
                    "input_tokens": 120,
                    "input_tokens_details": {"cached_tokens": 45},
                    "output_tokens": 30
                }
            }))])
            .await;
        let messages = vec![ChatMessage::user("hello")];

        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5-codex",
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

    #[test]
    fn has_turn_tools_returns_false_for_empty_and_none() {
        // Pure unit test on the gate helper, complementing the end-to-end
        // `chat()`-based regression below. Asserts the four boundary
        // cases of the `is_some_and(!is_empty())` invariant.
        assert!(!has_turn_tools(None));
        assert!(!has_turn_tools(Some(&vec![])));
        assert!(has_turn_tools(Some(&vec![make_test_tool_spec("echo")])));
        // A non-empty list still passes even when all entries are
        // syntactically distinct from each other; the helper does not
        // dedupe.
        let two = vec![make_test_tool_spec("a"), make_test_tool_spec("b")];
        assert!(has_turn_tools(Some(&two)));
    }

    fn make_test_tool_spec(name: &str) -> ResponsesToolSpec {
        ResponsesToolSpec {
            kind: "function".to_string(),
            name: name.to_string(),
            description: String::new(),
            parameters: serde_json::json!({}).into(),
            strict: false,
        }
    }

    #[tokio::test]
    async fn chat_with_empty_tools_list_omits_tool_choice_and_parallel_tool_calls() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider(vec![MockCodexReply::Json(serde_json::json!({
                "output_text": "ok",
                "output": []
            }))])
            .await;

        let messages = vec![ChatMessage::user("hello")];
        let empty_tools: Vec<zeroclaw_api::tool::ToolSpec> = vec![];
        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: Some(&empty_tools),
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect("chat() should succeed with an empty tool list");
        assert_eq!(response.text.as_deref(), Some("ok"));

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1, "expected exactly one captured request");
        let body = &requests[0];
        assert!(
            body.get("tool_choice").is_none(),
            "empty tools list must produce a request body without `tool_choice`; got: {body}"
        );
        assert!(
            body.get("parallel_tool_calls").is_none(),
            "empty tools list must produce a request body without `parallel_tool_calls`; got: {body}"
        );
        // Sanity: a non-empty tool list still produces both fields.
        assert!(
            body.get("tools").is_none() || body["tools"].as_array().is_none_or(|a| a.is_empty()),
            "empty input list should produce a no-tools request; got: {body}"
        );

        server_handle.abort();
    }

    #[test]
    fn default_state_dir_is_non_empty() {
        let path = default_zeroclaw_dir();
        assert!(!path.as_os_str().is_empty());
    }

    #[test]
    fn build_responses_url_appends_suffix_for_base_url() {
        assert_eq!(
            build_responses_url("https://api.tonsof.blue/v1").unwrap(),
            "https://api.tonsof.blue/v1/responses"
        );
    }

    #[test]
    fn build_responses_url_keeps_existing_responses_endpoint() {
        assert_eq!(
            build_responses_url("https://api.tonsof.blue/v1/responses").unwrap(),
            "https://api.tonsof.blue/v1/responses"
        );
    }

    #[test]
    fn resolve_responses_url_uses_provider_api_url_override() {
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some("https://proxy.example.com/v1".to_string()),
            ..ModelProviderRuntimeOptions::default()
        };

        assert_eq!(
            resolve_responses_url(&options).unwrap(),
            "https://proxy.example.com/v1/responses"
        );
    }

    #[test]
    fn default_responses_url_detector_handles_equivalent_urls() {
        assert!(is_default_responses_url(DEFAULT_CODEX_RESPONSES_URL));
        assert!(is_default_responses_url(
            "https://chatgpt.com/backend-api/codex/responses/"
        ));
        assert!(!is_default_responses_url(
            "https://api.tonsof.blue/v1/responses"
        ));
    }

    #[test]
    fn constructor_enables_custom_endpoint_key_mode() {
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some("https://api.tonsof.blue/v1".to_string()),
            ..ModelProviderRuntimeOptions::default()
        };

        let provider = OpenAiCodexModelProvider::new("test", &options, Some("test-key")).unwrap();
        assert!(provider.custom_endpoint);
        assert_eq!(provider.gateway_api_key.as_deref(), Some("test-key"));
    }

    #[tokio::test]
    async fn codex_retries_non_streaming_when_stream_decode_fails() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider(vec![
                MockCodexReply::Sse("data: not-json\n\ndata: [DONE]\n"),
                MockCodexReply::Json(serde_json::json!({
                    "output_text": "fallback ok",
                    "output": []
                })),
            ])
            .await;

        let messages = vec![ChatMessage::user("hello")];
        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect("provider should retry with stream=false after streaming decode failure");

        assert_eq!(response.text.as_deref(), Some("fallback ok"));

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "expected one retry request");
        assert_eq!(requests[0]["stream"], true);
        assert_eq!(requests[1]["stream"], false);

        server_handle.abort();
    }

    #[tokio::test]
    async fn codex_retries_non_streaming_when_stream_contains_malformed_frame_after_text() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
            MockCodexReply::Sse(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\ndata: not-json\n\ndata: [DONE]\n",
            ),
            MockCodexReply::Json(serde_json::json!({
                "output_text": "fallback after partial",
                "output": []
            })),
        ])
        .await;

        let messages = vec![ChatMessage::user("hello")];
        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect("provider should retry after malformed stream frame");

        assert_eq!(response.text.as_deref(), Some("fallback after partial"));

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "expected one retry request");
        assert_eq!(requests[0]["stream"], true);
        assert_eq!(requests[1]["stream"], false);

        server_handle.abort();
    }

    /// The live ChatGPT Codex backend can end a stream right after
    /// `response.created` without any output or terminal event.
    const CODEX_STREAM_ENDED_AFTER_CREATED: &str = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\",\"output\":[]}}\n\n";

    /// A mock provider configured as the default ChatGPT Codex endpoint (OAuth
    /// credentials, `custom_endpoint == false`) whose server, like the real
    /// backend, rejects `stream: false` with 400 "Stream must be set to true".
    async fn stream_only_codex_provider(
        replies: Vec<MockCodexReply>,
    ) -> (
        OpenAiCodexModelProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
        crate::RuntimeProxyTestGuard,
    ) {
        let (mut provider, captured, server_handle, temp_dir, proxy_guard) =
            mock_codex_provider_with(replies, true).await;
        provider
            .auth
            .store_openai_tokens(
                "default",
                crate::auth::profiles::TokenSet {
                    access_token: "test-access-token".into(),
                    refresh_token: None,
                    id_token: None,
                    expires_at: None,
                    token_type: Some("Bearer".into()),
                    scope: None,
                    dpop_private_key_pkcs8: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                },
                Some("test-account".into()),
                true,
            )
            .await
            .unwrap();
        provider.custom_endpoint = false;
        (provider, captured, server_handle, temp_dir, proxy_guard)
    }

    #[tokio::test]
    async fn codex_catalog_drives_unlisted_model_effort_on_both_request_paths() {
        use zeroclaw_api::model_provider::ThinkingLevel;
        let (mut provider, captured, server, _state, _proxy) = stream_only_codex_provider(vec![
            MockCodexReply::Sse(COMPLETED_SSE),
            MockCodexReply::Sse(COMPLETED_SSE),
            MockCodexReply::Sse(COMPLETED_SSE),
        ])
        .await;
        provider.reasoning_surface = Some(crate::openai_reasoning::ReasoningSurface::Subscription);
        provider.reasoning_effort = Some("medium".into());
        let base = provider.responses_url.strip_suffix("/responses").unwrap();
        provider.reasoning_catalog.test_url = Some(format!("{base}/models"));

        let messages = [ChatMessage::user("hello")];
        let request = |level| ProviderChatRequest {
            messages: &messages,
            tools: None,
            thinking: None,
            thinking_level: level,
        };
        let model = "future-codex-model";
        provider.chat(request(None), model, None).await.unwrap();
        provider
            .chat(request(Some(ThinkingLevel::Off)), model, None)
            .await
            .unwrap();
        let mut stream = provider.stream_chat(
            request(Some(ThinkingLevel::Max)),
            model,
            None,
            StreamOptions::new(true),
        );
        while let Some(chunk) = stream.next().await {
            chunk.unwrap();
        }

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0]["reasoning"]["effort"], "medium");
        assert_eq!(requests[1]["method"], "catalog");
        assert_eq!(requests[2]["reasoning"]["effort"], "low");
        assert_eq!(requests[3]["reasoning"]["effort"], "xhigh");
        server.abort();
    }

    #[tokio::test]
    async fn codex_default_endpoint_retries_streaming_after_empty_stream() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            stream_only_codex_provider(vec![
                MockCodexReply::Sse(CODEX_STREAM_ENDED_AFTER_CREATED),
                MockCodexReply::Sse(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"retry ok\"}\n\ndata: [DONE]\n",
                ),
            ])
            .await;

        let messages = vec![ChatMessage::user("hello")];
        let response = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                    thinking_level: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect("default endpoint should recover with a streaming retry");

        assert_eq!(response.text.as_deref(), Some("retry ok"));

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "expected one retry request");
        assert_eq!(requests[0]["stream"], true);
        // `stream: false` is rejected by this backend with 400
        // "Stream must be set to true", so the retry must stream too.
        assert_eq!(requests[1]["stream"], true);

        server_handle.abort();
    }

    #[tokio::test]
    async fn codex_default_endpoint_reports_streaming_retry_failure() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            stream_only_codex_provider(vec![
                MockCodexReply::Sse(CODEX_STREAM_ENDED_AFTER_CREATED),
                MockCodexReply::Sse(CODEX_STREAM_ENDED_AFTER_CREATED),
            ])
            .await;

        let messages = vec![ChatMessage::user("hello")];
        let err = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                    thinking_level: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect_err("two empty streams must fail");

        let message = format!("{err:#}");
        assert!(
            message.contains("streaming retry failed") && !message.contains("non-streaming"),
            "error should name the streaming retry: {message}"
        );

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "exactly one retry, no third request");
        assert!(requests.iter().all(|request| request["stream"] == true));

        server_handle.abort();
    }

    #[tokio::test]
    async fn codex_default_endpoint_streaming_retry_http_error_is_not_retried_again() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            stream_only_codex_provider(vec![
                MockCodexReply::Sse(CODEX_STREAM_ENDED_AFTER_CREATED),
                MockCodexReply::Status(axum::http::StatusCode::TOO_MANY_REQUESTS, "rate limited"),
            ])
            .await;

        let messages = vec![ChatMessage::user("hello")];
        let err = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                    thinking_level: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect_err("an HTTP error on the streaming retry must fail");

        let message = format!("{err:#}");
        assert!(
            message.contains("OpenAI Codex API error (429"),
            "retry HTTP status should surface through api_error: {message}"
        );

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "exactly one retry, no third request");
        assert!(requests.iter().all(|request| request["stream"] == true));

        server_handle.abort();
    }

    #[tokio::test]
    async fn codex_custom_endpoint_reports_non_streaming_retry_failure() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider(vec![
                MockCodexReply::Sse(CODEX_STREAM_ENDED_AFTER_CREATED),
                MockCodexReply::Sse(CODEX_STREAM_ENDED_AFTER_CREATED),
            ])
            .await;

        let messages = vec![ChatMessage::user("hello")];
        let err = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                    thinking_level: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect_err("two empty responses must fail");

        let message = format!("{err:#}");
        assert!(
            message.contains("non-streaming retry failed"),
            "custom endpoints keep the non-streaming retry: {message}"
        );

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "exactly one retry, no third request");
        assert_eq!(requests[0]["stream"], true);
        assert_eq!(requests[1]["stream"], false);

        server_handle.abort();
    }

    #[tokio::test]
    async fn goal_string_usage_retains_codex_stream_failure_usage_without_retry() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};

        for (event, billed, partial) in [
            (
                r#"data: {"type":"response.failed","response":{"error":{"message":"failed"},"usage":{"input_tokens":8,"output_tokens":3}}}"#,
                true,
                false,
            ),
            (
                r#"data: {"type":"response.failed","response":{"error":{"message":"failed"}}}"#,
                false,
                false,
            ),
            (
                concat!(
                    r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
                    "\n\n",
                    r#"data: {"type":"response.incomplete","response":{"usage":{"input_tokens":8,"output_tokens":3}}}"#,
                ),
                true,
                true,
            ),
            (
                concat!(
                    r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
                    "\n\n",
                    r#"data: {"type":"response.failed","response":{"usage":{"input_tokens":8,"output_tokens":3}}}"#,
                ),
                true,
                true,
            ),
        ] {
            let mut replies = vec![MockCodexReply::Sse(event)];
            if partial {
                replies.push(MockCodexReply::Sse(event));
            }
            let (provider, captured, server, _temp_dir, _proxy_guard) =
                mock_codex_provider(replies).await;
            let dispatch = ProviderDispatch::from_ref(&provider);
            let scope = AccountedChatScope::new_with_string_usage();
            let error = scope
                .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                .await
                .unwrap_err();
            assert!(
                error.downcast_ref::<ResponsesStreamApiError>().is_some(),
                "{error:#}"
            );
            let report = scope.take();
            assert!(report.accepted_route().is_none());
            let [attempt] = report.attempts() else {
                panic!("expected one physical attempt");
            };
            if billed {
                assert!(
                    matches!(attempt.outcome(), AttemptUsageOutcome::Complete(usage)
                    if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3)))
                );
            } else {
                assert!(matches!(attempt.outcome(), AttemptUsageOutcome::Missing));
            }
            assert_eq!(captured.lock().unwrap().len(), 1);
            if partial {
                assert_eq!(
                    dispatch
                        .chat_with_system(None, "hello", "gpt-5-codex", None)
                        .await
                        .unwrap(),
                    "partial"
                );
                assert_eq!(captured.lock().unwrap().len(), 2);
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn goal_codex_error_event_retains_later_terminal_usage_without_retry() {
        use crate::dispatch::{AccountedChatScope, AttemptUsageOutcome, ProviderDispatch};
        use axum::body::{Body, Bytes};

        const ERROR: &str = "data: {\"type\":\"error\",\"message\":\"overloaded\"}\n\n";
        const ZERO: &str = concat!(
            r#"data: {"type":"response.failed","response":{"status":"failed","usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}}}"#,
            "\n\n"
        );
        const BILLED: &str = concat!(
            r#"data: {"type":"response.failed","response":{"error":{"message":"later failure"},"usage":{"input_tokens":8,"output_tokens":3,"total_tokens":11}}}"#,
            "\n\n"
        );
        const DELTA: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n";
        let progress = "data: {\"type\":\"response.in_progress\"}\n\n";
        let late = format!("{progress}{BILLED}");
        let late_zero = format!("{progress}{ZERO}");
        let late_delta = format!("{progress}{DELTA}{ZERO}");
        let inconsistent = ZERO.replace("\"total_tokens\":0", "\"total_tokens\":1");
        let crlf = ZERO.replace('\n', "\r\n");
        let wrong_id = ZERO.replace("\"status\"", "\"id\":\"other\",\"status\"");
        let created = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"first\"}}\n\n";
        for (prefix, tail, expected) in [
            ("", ZERO, "zero"),
            ("", crlf.as_str(), "zero"),
            (created, wrong_id.as_str(), "unknown"),
            ("", BILLED, "billed"),
            ("", late.as_str(), "billed"),
            ("", late_zero.as_str(), "zero"),
            ("", late_delta.as_str(), "invalid"),
            ("", "", "unknown"),
            ("", "data: [DONE]\n\n", "unknown"),
            ("", ZERO.trim_end(), "unknown"),
            ("", inconsistent.as_str(), "invalid"),
            (DELTA, ZERO, "invalid"),
        ] {
            let reply = || {
                let first = Bytes::from(format!("{prefix}{ERROR}"));
                let last = Bytes::copy_from_slice(tail.as_bytes());
                let chunks = stream::iter([Ok::<_, std::io::Error>(first)]).chain(stream::once(
                    async move {
                        // Give the server a flush cycle before the billing frame.
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        Ok(last)
                    },
                ));
                MockCodexReply::SseBody(Body::from_stream(chunks))
            };
            let (provider, captured, server, _temp_dir, _proxy_guard) =
                mock_codex_provider(vec![reply(), reply()]).await;
            let dispatch = ProviderDispatch::from_ref(&provider);
            for structured in [false, true] {
                let scope = if structured {
                    AccountedChatScope::new()
                } else {
                    AccountedChatScope::new_with_string_usage()
                };
                let error = if structured {
                    let request = ProviderChatRequest {
                        messages: &[ChatMessage::user("hello")],
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    };
                    scope
                        .scope(dispatch.chat(request, "gpt-5-codex", None))
                        .await
                        .unwrap_err()
                } else {
                    scope
                        .scope(dispatch.chat_with_system(None, "hello", "gpt-5-codex", None))
                        .await
                        .unwrap_err()
                };
                let terminal = error.downcast_ref::<ResponsesStreamApiError>().unwrap();
                assert_eq!(terminal.0, "overloaded");
                let report = scope.take();
                assert!(report.accepted_route().is_none());
                let [attempt] = report.attempts() else {
                    panic!("expected one physical attempt");
                };
                let actual = match attempt.outcome() {
                    AttemptUsageOutcome::RejectedBeforeGeneration => "zero",
                    AttemptUsageOutcome::Complete(usage)
                        if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3)) =>
                    {
                        "billed"
                    }
                    AttemptUsageOutcome::Invalid { .. } => "invalid",
                    AttemptUsageOutcome::Missing if !structured => "unknown",
                    AttemptUsageOutcome::OutcomeUnknown { observed: None } if structured => {
                        "unknown"
                    }
                    other => panic!("unexpected usage {other:?}, structured={structured}"),
                };
                assert_eq!(actual, expected, "structured={structured}, tail={tail}");
            }
            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), 2, "one request per adapter, no retries");
            assert!(requests.iter().all(|request| request["stream"] == true));
            server.abort();
        }
    }

    #[tokio::test]
    async fn failure_warnings_require_a_failed_stream() {
        let mut stream = stream::empty::<Result<Vec<u8>, ()>>();
        let mut state = ResponsesStreamState::with_failure_capture();
        let completed = r#"data: {"type":"response.completed","response":{"output":null,"usage":{"input_tokens":12,"output_tokens":3}}}"#;
        let _ = process_sse_chunk(completed, &mut state);
        assert!(state.saw_completion);
        let bill = state.failure_bill("", &[], &mut stream).await;
        assert_eq!(failure_warning(bill.as_ref()), None);

        let mut state = ResponsesStreamState::with_failure_capture();
        process_sse_chunk(r#"data: {"type":"error","message":"private"}"#, &mut state).unwrap_err();
        let bill = state.failure_bill("", &[], &mut stream).await;
        assert_eq!(
            failure_warning(bill.as_ref()),
            Some(serde_json::json!({"phase":"failure_usage","reason":"stream_closed"}))
        );
    }

    #[tokio::test]
    async fn failure_tail_stops_at_first_boundary_with_safe_reason() {
        let good = "data: {\"type\":\"response.incomplete\",\"response\":{\"usage\":{\"input_tokens\":8,\"output_tokens\":3}}}\n\n";
        for (data, reason) in [
            ("[DONE]", "done_without_usage"),
            ("private-payload", "malformed_event"),
            ("{}", "malformed_event"),
            (r#"{"type":"response.done"}"#, "unexpected_completion"),
            (r#"{"type":"response.completed"}"#, "unexpected_completion"),
            (
                r#"{"type":"response.failed","response":{}}"#,
                "absent_counters",
            ),
            (
                r#"{"type":"response.failed","response":{"usage":{}}}"#,
                "empty_counters",
            ),
            (
                r#"{"type":"response.failed","response":{"usage":{"output_tokens":1}}}"#,
                "partial_counters",
            ),
            (
                r#"{"type":"response.failed","response":{"usage":{"output_tokens":"private"}}}"#,
                "invalid_usage",
            ),
            (
                r#"{"type":"response.failed","response":{"status":"completed"}}"#,
                "invalid_status",
            ),
            (
                r#"{"type":"response.failed","type":"response.queued"}"#,
                "ambiguous_envelope",
            ),
            (
                r#"{"type":"response.in_progress","response":{"id":0}}"#,
                "ambiguous_envelope",
            ),
        ] {
            let tail = format!("data: {data}\n\n{good}");
            let mut state = ResponsesStreamState::with_failure_capture();
            let mut empty = stream::empty::<Result<Vec<u8>, ()>>();
            assert_eq!(
                recovery_issue(&state.scan_failure_tail(&tail, &[], &mut empty).await),
                Some(reason)
            );
        }
        let mut state = ResponsesStreamState::with_failure_capture();
        for (start, bytes, reason) in [
            ("", vec![], "stream_closed"),
            ("data: {", vec![], "incomplete_frame"),
            ("", vec![Ok(vec![0xff])], "invalid_utf8"),
            ("", vec![Err(())], "read_error"),
        ] {
            assert_eq!(
                state
                    .scan_failure_tail(start, &[], &mut stream::iter(bytes))
                    .await
                    .unwrap_err(),
                reason
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failure_tail_limits_span_all_events_and_reads() {
        let mut state = ResponsesStreamState::with_failure_capture();
        let progress = "data: {\"type\":\"response.in_progress\"}\r\n\r\n";
        let bill = "data: {\"type\":\"response.incomplete\",\"response\":{\"usage\":{\"input_tokens\":8,\"output_tokens\":3}}}\r\n\r\n";
        let delayed = stream::unfold((), |()| async {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            Some((Ok::<_, ()>(b"data: {\"type\":\"response.queued\"}\n\n"), ()))
        });
        let start = tokio::time::Instant::now();
        assert_eq!(
            state
                .scan_failure_tail(progress, &[], &mut Box::pin(delayed))
                .await
                .unwrap_err(),
            "timeout"
        );
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(1));
        // The final CR alone terminates an SSE blank line. Count the
        // shortest complete prefix so one additional byte truly cuts it off.
        let pad = 1024 * 1024 - progress.len() - bill.trim_end_matches('\n').len() - 3;
        for n in [pad, pad + 1] {
            let tail = format!("{progress}:{}\n\n", "x".repeat(n));
            let mut chunks = stream::iter([Ok::<_, ()>(bill.as_bytes())]);
            let result = state.scan_failure_tail(&tail, &[], &mut chunks).await;
            if n == pad {
                assert!(matches!(result, Ok(AttemptUsageOutcome::Complete(_))));
            } else {
                assert_eq!(result.unwrap_err(), "byte_limit");
            }
        }
        let start =
            format!("{progress}data: {{\"type\":\"response.output_text.delta\",\"delta\":\"");
        let end = format!("é\"}}\r\n\r\n{bill}");
        let mut chunks = stream::iter([Ok::<_, ()>(&end.as_bytes()[1..])]);
        let result = state
            .scan_failure_tail(&start, &end.as_bytes()[..1], &mut chunks)
            .await;
        assert_eq!(recovery_issue(&result), None);
        assert!(state.saw_output && state.text_accumulator.is_empty() && !state.saw_completion);
    }

    #[tokio::test]
    async fn codex_error_does_not_wait_for_an_open_stream_or_accept_later_success() {
        let mut state = ResponsesStreamState::with_failure_capture();
        let error = process_sse_chunk(
            r#"data: {"type":"error","message":"overloaded"}"#,
            &mut state,
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ResponsesStreamApiError>().unwrap().0,
            "overloaded"
        );
        let mut stream = stream::pending::<Result<Vec<u8>, std::io::Error>>();
        for tail in [
            "data: {\"type\":\"response.completed\"}\n\n",
            ": keepalive\n\n",
        ] {
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                state.failure_outcome(tail, &[], &mut stream),
            )
            .await
            .expect("the original stream error must reach fallback");
            assert!(outcome.is_none());
            assert!(!state.saw_completion);
        }
    }

    #[tokio::test]
    async fn codex_does_not_retry_stream_api_error_events() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) = mock_codex_provider(vec![
            MockCodexReply::Sse(
                "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"quota exceeded\"}}}\n\ndata: [DONE]\n",
            ),
        ])
        .await;

        let messages = vec![ChatMessage::user("hello")];
        let err = provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect_err("stream API errors should not be retried");

        assert!(
            err.to_string()
                .contains("OpenAI responses stream error: quota exceeded"),
            "{err}"
        );
        assert_eq!(captured.lock().unwrap().len(), 1);

        server_handle.abort();
    }

    #[tokio::test]
    async fn codex_does_not_retry_failed_http_status() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider(vec![MockCodexReply::Status(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "server down",
            )])
            .await;

        let messages = vec![ChatMessage::user("hello")];
        provider
            .chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "gpt-5-codex",
                None,
            )
            .await
            .expect_err("HTTP errors should not be retried");

        assert_eq!(captured.lock().unwrap().len(), 1);

        server_handle.abort();
    }

    /// Construct the default backend with an isolated synthetic OAuth profile,
    /// then redirect only the transport URL to the local server. The constructor's
    /// endpoint policy and credential selection remain unchanged.
    async fn mock_default_codex_provider(
        replies: Vec<MockCodexReply>,
    ) -> (
        OpenAiCodexModelProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
        crate::RuntimeProxyTestGuard,
    ) {
        let (mock, captured, server_handle, temp_dir, proxy_guard) =
            mock_codex_provider(replies).await;
        let options = ModelProviderRuntimeOptions {
            zeroclaw_dir: Some(temp_dir.path().to_path_buf()),
            secrets_encrypt: false,
            ..ModelProviderRuntimeOptions::default()
        };
        let mut provider = OpenAiCodexModelProvider::new("test", &options, None).unwrap();
        assert!(!provider.custom_endpoint);
        provider.responses_url = mock.responses_url;
        provider
            .auth
            .store_openai_tokens(
                "default",
                crate::auth::profiles::TokenSet {
                    access_token: "test-codex-oauth-token".to_string(),
                    refresh_token: None,
                    id_token: None,
                    expires_at: None,
                    token_type: None,
                    scope: None,
                    dpop_private_key_pkcs8: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                },
                Some("test-account".to_string()),
                true,
            )
            .await
            .expect("store the synthetic OAuth profile without provisioning an install key");
        let credentials = provider.resolve_credentials().await.unwrap();
        assert!(!credentials.use_gateway_api_key_auth);
        assert_eq!(credentials.bearer_token, "test-codex-oauth-token");
        assert_eq!(credentials.account_id.as_deref(), Some("test-account"));
        assert!(!temp_dir.path().join(".secret_key").exists());
        (provider, captured, server_handle, temp_dir, proxy_guard)
    }

    async fn mock_codex_provider_with_cache_affinity(
        replies: Vec<MockCodexReply>,
    ) -> (
        OpenAiCodexModelProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
        crate::RuntimeProxyTestGuard,
    ) {
        let (provider, captured, server_handle, temp_dir, proxy_guard) =
            mock_default_codex_provider(replies).await;
        provider
            .auth
            .install_secrets()
            .keyed_digest_or_create(b"zeroclaw.test.provision", b"")
            .expect("provision the install key");
        (provider, captured, server_handle, temp_dir, proxy_guard)
    }

    fn expected_prompt_cache_key(provider: &OpenAiCodexModelProvider, session_key: &str) -> String {
        crate::conversation_affinity::keyed_token(
            provider.auth.install_secrets(),
            PROMPT_CACHE_KEY_DOMAIN,
            session_key,
        )
        .expect("the test install has a secret key")
    }

    fn ok_reply() -> MockCodexReply {
        MockCodexReply::Json(serde_json::json!({
            "output_text": "ok",
            "output": []
        }))
    }

    #[tokio::test]
    async fn cache_affinity_is_on_for_the_chatgpt_backend_only() {
        let temp_dir = tempfile::tempdir().unwrap();
        let secrets = zeroclaw_config::secrets::SecretStore::new(temp_dir.path(), false);
        secrets
            .keyed_digest_or_create(b"zeroclaw.test.provision", b"")
            .unwrap();
        for endpoint in [
            None,
            Some(DEFAULT_CODEX_RESPONSES_URL),
            Some("https://example.com/v1"),
        ] {
            let options = ModelProviderRuntimeOptions {
                provider_api_url: endpoint.map(str::to_string),
                zeroclaw_dir: Some(temp_dir.path().to_path_buf()),
                secrets_encrypt: false,
                ..ModelProviderRuntimeOptions::default()
            };
            let provider = OpenAiCodexModelProvider::new("test", &options, None).unwrap();
            let key = zeroclaw_api::TOOL_LOOP_SESSION_KEY
                .scope(Some("gw_one".to_string()), async {
                    provider.prompt_cache_key()
                })
                .await;
            let is_default = endpoint.is_none_or(|url| url == DEFAULT_CODEX_RESPONSES_URL);
            assert_eq!(key.is_some(), is_default, "endpoint: {endpoint:?}");
            let cron = crate::dispatch::scope_cron_turn(Some("synthetic-run"), async {
                provider.prompt_cache_key()
            })
            .await;
            assert_eq!(cron.is_some(), is_default, "endpoint: {endpoint:?}");
        }
    }

    #[tokio::test]
    async fn custom_endpoint_sends_no_prompt_cache_key() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider(vec![ok_reply()]).await;
        let messages = vec![ChatMessage::user("hello")];

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(
                Some("gw_one".to_string()),
                provider.chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    "gpt-5-codex",
                    None,
                ),
            )
            .await
            .expect("chat should succeed");

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].get("prompt_cache_key").is_none(),
            "an operator-configured endpoint must not receive a conversation key; got: {}",
            requests[0]
        );

        server_handle.abort();
    }

    #[tokio::test]
    async fn install_without_a_secret_key_sends_no_prompt_cache_key() {
        let (provider, captured, server_handle, temp_dir, _proxy_guard) =
            mock_default_codex_provider(vec![ok_reply()]).await;
        assert!(
            crate::dispatch::scope_cron_turn(Some("synthetic-run"), async {
                provider.prompt_cache_key()
            })
            .await
            .is_none()
        );
        let messages = vec![ChatMessage::user("hello")];

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(
                Some("gw_one".to_string()),
                provider.chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    "gpt-5-codex",
                    None,
                ),
            )
            .await
            .expect("chat should succeed");

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].get("prompt_cache_key").is_none(),
            "without an install key no conversation identifier may be sent; got: {}",
            requests[0]
        );
        assert!(
            !temp_dir.path().join(".secret_key").exists(),
            "a request must not provision the install key"
        );

        server_handle.abort();
    }

    fn probe_request(prompt_cache_key: Option<String>) -> ResponsesRequest {
        ResponsesRequest {
            model: "gpt-5-codex".to_string(),
            input: Vec::new(),
            instructions: None,
            store: false,
            stream: true,
            text: ResponsesTextOptions {
                verbosity: "medium".to_string(),
            },
            reasoning: ResponsesReasoningOptions {
                effort: "medium".to_string(),
                summary: "auto".to_string(),
            },
            include: Vec::new(),
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            prompt_cache_key,
        }
    }

    #[tokio::test]
    async fn session_id_header_mirrors_the_prompt_cache_key() {
        let (provider, _captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider(Vec::new()).await;

        let keyed = probe_request(Some("0123456789abcdef".to_string()));
        let with_key = provider
            .responses_request_builder("test-key", None, None, true, &keyed)
            .build()
            .expect("request");
        assert_eq!(
            with_key
                .headers()
                .get("session-id")
                .and_then(|value| value.to_str().ok()),
            Some("0123456789abcdef")
        );

        let unkeyed = probe_request(None);
        let without_key = provider
            .responses_request_builder("test-key", None, None, true, &unkeyed)
            .build()
            .expect("request");
        assert!(without_key.headers().get("session-id").is_none());

        server_handle.abort();
    }

    #[tokio::test]
    async fn chat_sends_one_prompt_cache_key_per_conversation() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider_with_cache_affinity(vec![
                ok_reply(),
                ok_reply(),
                ok_reply(),
                ok_reply(),
            ])
            .await;
        let messages = vec![ChatMessage::user("hello")];
        let chat = || {
            provider.chat(
                ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                    thinking_level: None,
                },
                "gpt-5-codex",
                None,
            )
        };

        // Session keys embed channel and user identifiers.
        let one = "telegram_1001_user_a";
        let two = "telegram_1002_user_b";
        for session_key in [one, one, two] {
            zeroclaw_api::TOOL_LOOP_SESSION_KEY
                .scope(Some(session_key.to_string()), chat())
                .await
                .expect("chat should succeed");
        }
        chat().await.expect("chat should succeed");

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests[0]["prompt_cache_key"],
            expected_prompt_cache_key(&provider, one)
        );
        assert_eq!(
            requests[1]["prompt_cache_key"], requests[0]["prompt_cache_key"],
            "every call of one conversation must carry the same key"
        );
        assert_eq!(
            requests[2]["prompt_cache_key"],
            expected_prompt_cache_key(&provider, two)
        );
        assert_ne!(
            requests[2]["prompt_cache_key"], requests[0]["prompt_cache_key"],
            "conversations must not share a key"
        );
        assert!(
            requests[3].get("prompt_cache_key").is_none(),
            "a call outside a conversation must not send a key; got: {}",
            requests[3]
        );
        // The identifiers inside a session key must not leave the process.
        for body in requests.iter() {
            let wire = body.to_string();
            assert!(!wire.contains(one) && !wire.contains(two), "{wire}");
            assert!(!wire.contains("user_a"), "{wire}");
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn cron_prompt_cache_key_is_per_turn_and_only_scopes_provider_requests() {
        use crate::dispatch::scope_cron_turn;
        let (provider, captured, server, _dir, _guard) =
            mock_codex_provider_with_cache_affinity(vec![
                ok_reply(),
                MockCodexReply::Sse("data: not-json\n\ndata: [DONE]\n"),
                ok_reply(),
                MockCodexReply::Sse("data: {\"type\":\"response.completed\",\"response\":{\"output_text\":\"done\"}}\n\ndata: [DONE]\n"),
                ok_reply(),
                ok_reply(),
            ]).await;
        let messages = [ChatMessage::user("hello")];
        let request = || ProviderChatRequest {
            messages: &messages,
            tools: None,
            thinking: None,
            thinking_level: None,
        };
        let chat = || provider.chat(request(), "gpt-5-codex", None);
        let first = "synthetic-run-one";
        let second = "synthetic-run-two";
        // Neither an isolated run nor a manually triggered run should set a
        // session key. A manual caller's actual scope must survive the run.
        scope_cron_turn(Some(first), chat()).await.unwrap();
        assert!(provider.prompt_cache_key().is_none());
        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some(first.to_owned()), async {
                scope_cron_turn(Some(first), chat()).await.unwrap();
                scope_cron_turn(Some(first), async {
                    let mut stream = provider.stream_chat(
                        request(),
                        "gpt-5-codex",
                        None,
                        StreamOptions::new(true),
                    );
                    while let Some(event) = stream.next().await {
                        event.unwrap();
                    }
                })
                .await;
                scope_cron_turn(Some(second), chat()).await.unwrap();
                chat().await.unwrap();
            })
            .await;
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 6);
        let key = requests[0]["prompt_cache_key"].as_str().unwrap();
        for body in &requests[1..4] {
            assert_eq!(body["prompt_cache_key"], key);
        }
        assert_ne!(requests[4]["prompt_cache_key"].as_str().unwrap(), key);
        assert_eq!(
            requests[5]["prompt_cache_key"],
            expected_prompt_cache_key(&provider, first)
        );
        assert_ne!(requests[5]["prompt_cache_key"], key);
        for body in requests.iter() {
            assert!(!body.to_string().contains(first) && !body.to_string().contains(second));
        }
        server.abort();
    }

    #[tokio::test]
    async fn non_streaming_retry_keeps_the_prompt_cache_key() {
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider_with_cache_affinity(vec![
                MockCodexReply::Sse("data: not-json\n\ndata: [DONE]\n"),
                MockCodexReply::Json(serde_json::json!({
                    "output_text": "fallback ok",
                    "output": []
                })),
            ])
            .await;
        let messages = vec![ChatMessage::user("hello")];

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(
                Some("gw_one".to_string()),
                provider.chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    "gpt-5-codex",
                    None,
                ),
            )
            .await
            .expect("provider should retry with stream=false");

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "expected one retry request");
        assert_eq!(
            requests[0]["prompt_cache_key"],
            expected_prompt_cache_key(&provider, "gw_one")
        );
        assert_eq!(
            requests[0]["prompt_cache_key"],
            requests[1]["prompt_cache_key"]
        );

        server_handle.abort();
    }

    #[tokio::test]
    async fn stream_chat_carries_the_conversation_prompt_cache_key() {
        // The streaming path builds its request inside a spawned task, where
        // the conversation scope is not visible. A key resolved there would
        // silently be dropped, so assert the wire body.
        let (provider, captured, server_handle, _temp_dir, _proxy_guard) =
            mock_codex_provider_with_cache_affinity(vec![MockCodexReply::Sse(
                "data: {\"type\":\"response.completed\",\"response\":{\"output_text\":\"done\"}}\n\ndata: [DONE]\n",
            )])
            .await;
        let messages = vec![ChatMessage::user("hello")];

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some("gw_one".to_string()), async {
                let mut events = provider.stream_chat(
                    ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    "gpt-5-codex",
                    None,
                    StreamOptions::new(true),
                );
                while events.next().await.is_some() {}
            })
            .await;

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]["prompt_cache_key"],
            expected_prompt_cache_key(&provider, "gw_one")
        );

        server_handle.abort();
    }

    #[test]
    fn clamp_reasoning_effort_adjusts_known_models() {
        assert_eq!(
            clamp_reasoning_effort("gpt-5-codex", "xhigh"),
            "high".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5-codex", "minimal"),
            "low".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5-codex", "medium"),
            "medium".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.3-codex", "minimal"),
            "low".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1", "xhigh"),
            "high".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5-codex", "xhigh"),
            "high".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1-codex-mini", "low"),
            "medium".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1-codex-mini", "xhigh"),
            "high".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1-codex-mini", "minimal"),
            "medium".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1", "minimal"),
            "low".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1-codex", "minimal"),
            "low".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1-codex", "xhigh"),
            "high".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.1-codex-max", "xhigh"),
            "xhigh".to_string()
        );
        assert_eq!(
            clamp_reasoning_effort("gpt-5.3-codex", "xhigh"),
            "xhigh".to_string()
        );
    }

    #[tokio::test]
    async fn turn_effort_clamps_fit_model_bounds_on_both_request_paths() {
        use futures_util::StreamExt as _;

        let (mut provider, captured, server, _temp_dir, _proxy_guard) =
            mock_codex_provider((0..6).map(|_| MockCodexReply::Sse(COMPLETED_SSE)).collect()).await;
        provider.reasoning_effort = Some("high".into());
        let messages = [ChatMessage::user("hello")];
        let cases: [(&'static str, &'static str, &'static str); 3] = [
            ("gpt-5.1", "minimal", "low"),
            ("gpt-5.1-codex", "minimal", "low"),
            ("gpt-5.1-codex-mini", "low", "medium"),
        ];
        let mut seen = 0;
        for (model, effort, expected) in cases {
            zeroclaw_api::REASONING_EFFORT_OVERRIDE
                .scope(Some(effort), async {
                    provider
                        .chat(
                            ProviderChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking: None,
                                thinking_level: None,
                            },
                            model,
                            None,
                        )
                        .await
                        .unwrap();
                    let mut stream = provider.stream_chat(
                        ProviderChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                            thinking_level: None,
                        },
                        model,
                        None,
                        StreamOptions::new(true),
                    );
                    while let Some(chunk) = stream.next().await {
                        chunk.unwrap();
                    }
                })
                .await;
            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), seen + 2, "{model}: both request paths");
            for body in &requests[seen..] {
                assert_eq!(body["reasoning"]["effort"], expected, "{model}");
            }
            seen += 2;
        }
        server.abort();
    }

    #[test]
    fn resolve_reasoning_effort_prefers_configured_override() {
        // V0.8.0 grammar: configured value wins; no env-var fallback.
        assert_eq!(
            resolve_reasoning_effort("gpt-5-codex", Some("high")),
            "high".to_string()
        );
    }

    #[test]
    fn resolve_reasoning_effort_defaults_when_unconfigured() {
        assert_eq!(
            resolve_reasoning_effort("gpt-5-codex", None),
            "high".to_string()
        );
    }

    #[test]
    fn parse_sse_turn_reads_output_text_delta() {
        let payload = r#"data: {"type":"response.created","response":{"id":"resp_123"}}

data: {"type":"response.output_text.delta","delta":"Hello"}
data: {"type":"response.output_text.delta","delta":" world"}
data: {"type":"response.completed","response":{"output_text":"Hello world"}}
data: [DONE]
"#;

        assert_eq!(
            parse_sse_turn(payload).unwrap().text.as_deref(),
            Some("Hello world")
        );
    }

    #[test]
    fn process_sse_chunk_marks_completion_on_response_completed() {
        let mut state = ResponsesStreamState::default();
        let _ = process_sse_chunk(
            "data: {\"type\":\"response.completed\",\"response\":{\"output_text\":\"hi\"}}",
            &mut state,
        )
        .unwrap();
        assert!(state.saw_completion);
    }

    #[test]
    fn process_sse_chunk_marks_completion_on_done_sentinel() {
        let mut state = ResponsesStreamState::default();
        let _ = process_sse_chunk("data: [DONE]", &mut state).unwrap();
        assert!(state.saw_completion);
    }

    #[test]
    fn process_sse_chunk_leaves_completion_unset_on_text_delta() {
        let mut state = ResponsesStreamState::default();
        let _ = process_sse_chunk(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}",
            &mut state,
        )
        .unwrap();
        assert!(!state.saw_completion);
    }

    #[test]
    fn parse_sse_turn_falls_back_to_completed_response() {
        let payload = r#"data: {"type":"response.completed","response":{"output_text":"Done"}}
data: [DONE]
"#;

        assert_eq!(
            parse_sse_turn(payload).unwrap().text.as_deref(),
            Some("Done")
        );
    }

    #[test]
    fn parse_responses_body_rejects_unrecognized_sse_without_payload() {
        let payload = r#"data: not-json
data: [DONE]
"#;

        let err = parse_responses_body(payload).expect_err("empty SSE should fail closed");
        assert!(
            err.to_string()
                .contains("OpenAI Codex SSE data parse failed"),
            "{err}"
        );
    }

    #[test]
    fn parse_responses_body_rejects_json_without_text_or_tool_calls() {
        let payload = r#"{"output":[]}"#;

        let err = parse_responses_body(payload).expect_err("empty JSON should fail closed");
        assert!(
            err.to_string().contains("No response from OpenAI Codex"),
            "{err}"
        );
    }

    #[test]
    fn parse_responses_body_allows_sse_markers_inside_json_text() {
        let payload = serde_json::json!({
            "output_text": "Example SSE frame:\ndata: {\"type\":\"example\"}\nevent: response.done",
            "output": []
        })
        .to_string();

        let result = parse_responses_body(&payload).expect("JSON text should not be parsed as SSE");
        assert_eq!(
            result.text.as_deref(),
            Some("Example SSE frame:\ndata: {\"type\":\"example\"}\nevent: response.done")
        );
        assert!(result.tool_calls.is_empty());
    }

    #[test]
    fn parse_responses_body_preserves_reasoning_items_for_tool_calls() {
        let payload = serde_json::json!({
            "output": [
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [],
                    "encrypted_content": "enc_reasoning"
                },
                {
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_1",
                    "name": "shell",
                    "arguments": "{\"command\":\"pwd\"}",
                    "status": "completed"
                }
            ]
        })
        .to_string();

        let result = parse_responses_body(&payload).expect("tool call response should parse");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].id, "call_1");

        let items = decode_responses_history_items(
            result
                .reasoning_content
                .as_deref()
                .expect("Responses history items should be captured"),
        )
        .expect("history envelope should decode");

        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "reasoning");
        assert_eq!(items[0]["encrypted_content"], "enc_reasoning");
        assert_eq!(items[1]["type"], "function_call");
        assert_eq!(items[1]["call_id"], "call_1");
    }

    #[test]
    fn build_responses_input_maps_content_types_by_role() {
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: "You are helpful.".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "Hi".into(),
            },
            ChatMessage {
                role: "assistant".into(),
                content: "Hello!".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "Thanks".into(),
            },
        ];
        let (instructions, input) = build_responses_input(&messages, "gpt-5");
        assert_eq!(instructions.as_deref(), Some("You are helpful."));
        assert_eq!(input.len(), 3);

        let json: Vec<Value> = input
            .iter()
            .map(|item| serde_json::to_value(item).unwrap())
            .collect();
        assert_eq!(json[0]["role"], "user");
        assert_eq!(json[0]["content"][0]["type"], "input_text");
        assert_eq!(json[1]["role"], "assistant");
        assert_eq!(json[1]["content"][0]["type"], "output_text");
        assert_eq!(json[2]["role"], "user");
        assert_eq!(json[2]["content"][0]["type"], "input_text");
    }

    #[test]
    fn build_responses_input_uses_default_instructions_without_system() {
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "Hello".into(),
        }];
        let (instructions, input) = build_responses_input(&messages, "gpt-5");
        assert_eq!(instructions.as_deref(), Some(DEFAULT_CODEX_INSTRUCTIONS));
        assert_eq!(input.len(), 1);
    }

    #[test]
    fn build_responses_input_preserves_declared_tool_images() {
        let image = TOOL_IMAGE;
        let messages = vec![ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": "call_image",
                "content": "Tool caption",
                "attachments": [{"kind": "image", "target": image}],
            })
            .to_string(),
        )];

        for model in ["gpt-5", "gpt-6.2-sol"] {
            let (instructions, input) = build_responses_input(&messages, model);
            let tool_index = if model == "gpt-6.2-sol" {
                assert!(instructions.is_none());
                assert_eq!(input[0]["role"], "developer");
                1
            } else {
                assert_eq!(instructions.as_deref(), Some(DEFAULT_CODEX_INSTRUCTIONS));
                0
            };

            assert_eq!(input.len(), tool_index + 1);
            assert_eq!(
                input[tool_index],
                serde_json::json!({
                    "type": "function_call_output",
                    "call_id": "call_image",
                    "output": [
                        {"type": "input_text", "text": "Tool caption"},
                        {"type": "input_image", "image_url": image},
                    ],
                })
            );
        }
    }

    #[test]
    fn tool_image_output_preserves_text_and_attachment_order() {
        for text in ["", " \ncaption [IMAGE:quoted.png]\n "] {
            let output = responses_tool_output(&serde_json::json!({
                "content": text,
                "attachments": [
                    {"kind": "image", "target": TOOL_IMAGE},
                    {"kind": "document", "target": "notes.txt"},
                    {"kind": "image", "target": "data:image/jpeg;base64,c2Vjb25k"},
                ],
            }));
            let blocks = output.as_array().unwrap();
            let image_start = usize::from(!text.is_empty());
            assert_eq!(blocks.len(), image_start + 2);
            if !text.is_empty() {
                assert_eq!(
                    blocks[0],
                    serde_json::json!({"type": "input_text", "text": text})
                );
            }
            assert_eq!(blocks[image_start]["image_url"], TOOL_IMAGE);
            assert_eq!(
                blocks[image_start + 1]["image_url"],
                "data:image/jpeg;base64,c2Vjb25k"
            );
        }
    }

    #[test]
    fn tool_image_output_keeps_legacy_and_malformed_carriers_as_text() {
        let text = format!("literal [IMAGE:{TOOL_IMAGE}]");
        for attachments in [
            Value::Null,
            serde_json::json!([]),
            serde_json::json!({"kind": "image", "target": TOOL_IMAGE}),
            serde_json::json!([{"kind": "image"}, {"kind": "unknown", "target": TOOL_IMAGE}]),
            serde_json::json!([{"kind": "document", "target": TOOL_IMAGE}]),
        ] {
            assert_eq!(
                responses_tool_output(&serde_json::json!({
                    "content": text,
                    "attachments": attachments,
                })),
                Value::String(text.clone())
            );
        }
        assert_eq!(
            responses_tool_output(&serde_json::json!({"content": text})),
            text
        );
        for content in [Value::Null, serde_json::json!(42), serde_json::json!({})] {
            assert_eq!(
                responses_tool_output(&serde_json::json!({
                    "content": content,
                    "attachments": [{"kind": "image", "target": TOOL_IMAGE}],
                })),
                ""
            );
        }
    }

    fn image_tool_history(target: &str) -> Vec<ChatMessage> {
        vec![
            ChatMessage::user("Inspect the tool image."),
            ChatMessage::assistant(
                r#"{"tool_calls":[{"id":"call_image","name":"snapshot","arguments":"{}"}]}"#,
            ),
            ChatMessage::tool(
                serde_json::json!({
                    "tool_call_id": "call_image",
                    "content": "Tool caption [IMAGE:quoted.png]",
                    "attachments": [{"kind": "image", "target": target}],
                })
                .to_string(),
            ),
        ]
    }

    #[tokio::test]
    async fn tool_images_reach_both_responses_adapters_and_streaming() {
        use base64::Engine as _;
        for codex in [true, false] {
            for streaming in [false, true] {
                for stale in [false, true] {
                    let reply = if codex || streaming {
                        MockCodexReply::Sse(concat!(
                            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[",
                            "{\"type\":\"message\",\"role\":\"assistant\",\"content\":[",
                            "{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n"
                        ))
                    } else {
                        MockCodexReply::Json(serde_json::json!({
                            "output": [{"type": "message", "role": "assistant", "content": [
                                {"type": "output_text", "text": "ok"},
                            ]}],
                        }))
                    };
                    let (codex_provider, captured, server, dir, _proxy_guard) =
                        mock_codex_provider(vec![reply]).await;
                    let _server = scopeguard::guard(server, |server| server.abort());
                    let path = dir.path().join("image.png");
                    std::fs::write(
                        &path,
                        base64::engine::general_purpose::STANDARD
                            .decode(TOOL_IMAGE.split_once(',').unwrap().1)
                            .unwrap(),
                    )
                    .unwrap();
                    let mut messages = image_tool_history(path.to_str().unwrap());
                    messages.push(ChatMessage::assistant(
                        r#"{"tool_calls":[{"id":"call_text","name":"echo","arguments":"{}"}]}"#,
                    ));
                    messages.push(ChatMessage::tool(
                        r#"{"tool_call_id":"call_text","content":"later text","attachments":[]}"#,
                    ));
                    if stale {
                        messages.push(ChatMessage::user("Next turn."));
                    }
                    let provider: Box<dyn ModelProvider> = if codex {
                        Box::new(codex_provider)
                    } else {
                        // The runtime prepares images before the API-key Responses boundary.
                        messages = multimodal::prepare_messages_for_provider(
                            &messages,
                            &Default::default(),
                        )
                        .await
                        .unwrap()
                        .messages;
                        Box::new(
                            crate::openai::OpenAiResponsesModelProvider::builder("test")
                                .api_url(&codex_provider.responses_url)
                                .credential(Some("test-key"))
                                .build(),
                        )
                    };
                    let request = ProviderChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    };
                    if streaming {
                        let mut events = provider.stream_chat(
                            request,
                            "test-model",
                            None,
                            StreamOptions::new(true),
                        );
                        let mut final_seen = false;
                        while let Some(event) = events.next().await {
                            final_seen |= matches!(event.unwrap(), StreamEvent::Final);
                        }
                        assert!(final_seen);
                    } else {
                        assert_eq!(
                            provider
                                .chat(request, "test-model", None)
                                .await
                                .unwrap()
                                .text
                                .as_deref(),
                            Some("ok")
                        );
                    }
                    let bodies = captured.lock().unwrap();
                    assert_eq!(bodies.len(), 1);
                    let input = bodies[0]["input"].as_array().unwrap();
                    assert_eq!(input.len(), if stale { 6 } else { 5 });
                    assert_eq!(input[2]["call_id"], "call_image");
                    assert_eq!(input[4]["output"], "later text");
                    if stale {
                        assert_eq!(input[2]["output"], "Tool caption [IMAGE:quoted.png]");
                        continue;
                    }
                    assert_eq!(
                        input[2]["output"][0],
                        serde_json::json!({
                            "type": "input_text", "text": "Tool caption [IMAGE:quoted.png]",
                        })
                    );
                    let image = &input[2]["output"][1];
                    assert_eq!(image["type"], "input_image");
                    let data_uri = image["image_url"].as_str().unwrap();
                    assert!(data_uri.starts_with("data:image/png;base64,"));
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data_uri.split_once(',').unwrap().1)
                        .unwrap();
                    let decoded = image::load_from_memory(&bytes).unwrap().to_rgb8();
                    assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0]);
                    assert_eq!(input[2]["output"].as_array().unwrap().len(), 2);
                }
            }
        }
    }

    #[tokio::test]
    async fn tool_images_respect_preparation_omissions_and_turn_lifetime() {
        for (target, stale) in [(TOOL_IMAGE, true), ("data:image/png;base64,invalid", false)] {
            let mut messages = image_tool_history(target);
            if stale {
                messages.push(ChatMessage::user("Next turn."));
            }
            let prepared =
                multimodal::prepare_messages_for_provider(&messages, &Default::default())
                    .await
                    .unwrap();
            let (_, input) = build_responses_input(&prepared.messages, "gpt-5");
            assert!(!prepared.contains_images);
            assert_eq!(input[2]["call_id"], "call_image");
            let output = input[2]["output"]
                .as_str()
                .expect("omitted images leave a string result");
            assert!(output.starts_with("Tool caption [IMAGE:quoted.png]"));
            if !stale {
                assert_ne!(
                    output, "Tool caption [IMAGE:quoted.png]",
                    "normalization reports the rejected image"
                );
            }
        }
    }

    #[tokio::test]
    async fn tool_image_rejection_is_not_retried_as_text() {
        for codex in [true, false] {
            for streaming in [false, true] {
                let (codex_provider, captured, server, _dir, _proxy_guard) =
                    mock_codex_provider(vec![MockCodexReply::Status(
                        axum::http::StatusCode::BAD_REQUEST,
                        r#"{"error":{"message":"image input rejected"}}"#,
                    )])
                    .await;
                let _server = scopeguard::guard(server, |server| server.abort());
                let provider: Box<dyn ModelProvider> = if codex {
                    Box::new(codex_provider)
                } else {
                    Box::new(
                        crate::openai::OpenAiResponsesModelProvider::builder("test")
                            .api_url(&codex_provider.responses_url)
                            .credential(Some("test-key"))
                            .build(),
                    )
                };
                let messages = image_tool_history(TOOL_IMAGE);
                let request = ProviderChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                    thinking_level: None,
                };
                let error = if streaming {
                    let mut events =
                        provider.stream_chat(request, "test-model", None, StreamOptions::new(true));
                    events.next().await.unwrap().unwrap_err().to_string()
                } else {
                    provider
                        .chat(request, "test-model", None)
                        .await
                        .unwrap_err()
                        .to_string()
                };
                assert!(error.contains("image input rejected"), "{error}");
                assert_eq!(captured.lock().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn build_responses_input_maps_tool_outputs() {
        let messages = vec![
            ChatMessage {
                role: "tool".into(),
                content: r#"{"tool_call_id":"call_123","content":"result"}"#.into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "Go".into(),
            },
        ];
        let (instructions, input) = build_responses_input(&messages, "gpt-5");
        assert_eq!(instructions.as_deref(), Some(DEFAULT_CODEX_INSTRUCTIONS));
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(input[0]["call_id"], "call_123");
        assert_eq!(input[0]["output"], "result");
        assert_eq!(input[1]["role"], "user");
    }

    #[test]
    fn build_responses_input_replays_plain_tool_text_without_synthetic_call_id() {
        let messages = vec![ChatMessage {
            role: "tool".into(),
            content: "legacy plain text result".into(),
        }];

        let (_, input) = build_responses_input(&messages, "gpt-5");

        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(
            input[0]["content"][0]["text"],
            "Legacy tool output without call_id:\nlegacy plain text result"
        );
        assert!(input[0].get("call_id").is_none());
    }

    #[test]
    fn build_responses_input_replays_tool_json_without_call_id_as_text() {
        let messages = vec![ChatMessage {
            role: "tool".into(),
            content: r#"{"content":"legacy result","status":"ok"}"#.into(),
        }];

        let (_, input) = build_responses_input(&messages, "gpt-5");

        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(
            input[0]["content"][0]["text"],
            r#"Legacy tool output without call_id:
{"content":"legacy result","status":"ok"}"#
        );
        assert!(input[0].get("call_id").is_none());
    }

    #[test]
    fn build_responses_input_replays_blank_tool_call_id_as_legacy_text() {
        for raw_id in ["", "   "] {
            let messages = vec![ChatMessage {
                role: "tool".into(),
                content: serde_json::json!({
                    "tool_call_id": raw_id,
                    "content": "legacy result"
                })
                .to_string(),
            }];

            let (_, input) = build_responses_input(&messages, "gpt-5");

            assert_eq!(input.len(), 1);
            assert_eq!(input[0]["type"], "message");
            assert_eq!(input[0]["role"], "user");
            assert_eq!(input[0]["content"][0]["type"], "input_text");
            assert!(input[0].get("call_id").is_none());
            assert!(
                input[0]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("\"legacy result\"")
            );
        }
    }

    #[test]
    fn build_responses_input_maps_native_assistant_tool_calls() {
        let messages = vec![ChatMessage::assistant(
            r#"{"content":"Using shell","tool_calls":[{"id":"call_abc","name":"shell","arguments":"{\"command\":\"pwd\"}"}]}"#,
        )];
        let (_, input) = build_responses_input(&messages, "gpt-5");

        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "assistant");
        assert_eq!(input[0]["content"][0]["type"], "output_text");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_abc");
        assert_eq!(input[1]["name"], "shell");
    }

    #[test]
    fn build_responses_input_replays_reasoning_item_before_tool_result() {
        let reasoning_item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [],
            "encrypted_content": "enc_reasoning"
        });
        let function_call_item = serde_json::json!({
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call_1",
            "name": "shell",
            "arguments": "{\"command\":\"pwd\"}",
            "status": "completed"
        });
        let reasoning_content =
            encode_responses_history_items(&[reasoning_item, function_call_item], true)
                .expect("history envelope should encode");
        let messages = vec![
            ChatMessage::assistant(
                serde_json::json!({
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "name": "shell",
                            "arguments": "{\"command\":\"pwd\"}"
                        }
                    ],
                    "reasoning_content": reasoning_content
                })
                .to_string(),
            ),
            ChatMessage::tool(
                serde_json::json!({
                    "tool_call_id": "call_1",
                    "content": "ok"
                })
                .to_string(),
            ),
        ];

        let (_, input) = build_responses_input(&messages, "gpt-5");
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["type"], "reasoning");
        assert_eq!(input[0]["encrypted_content"], "enc_reasoning");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["output"], "ok");
    }

    #[test]
    fn convert_tools_opts_out_of_responses_strict_mode() {
        let tools = vec![ToolSpec::new(
            "jira",
            "Interact with Jira",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string" },
                    "issue_key": { "type": "string" }
                },
                "required": ["action"]
            }),
        )];

        let converted = convert_tools(Some(&tools)).expect("tool should convert");
        let value = serde_json::to_value(&converted[0]).expect("tool should serialize");
        assert_eq!(value["type"], "function");
        assert_eq!(value["name"], "jira");
        assert_eq!(value["strict"], false);
        assert_eq!(value["parameters"]["required"][0], "action");
    }

    #[test]
    fn parse_sse_turn_collects_function_calls() {
        let payload = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"shell","arguments":""}}

data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"command\":\"pw"}
data: {"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":0,"name":"shell","arguments":"{\"command\":\"pwd\"}"}
data: {"type":"response.completed","response":{"output":[]}}
data: [DONE]
"#;

        let result = parse_sse_turn(payload).unwrap();
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].id, "call_1");
        assert_eq!(result.tool_calls[0].name, "shell");
        assert_eq!(result.tool_calls[0].arguments, "{\"command\":\"pwd\"}");
    }

    #[test]
    fn build_responses_input_handles_image_markers() {
        let messages = vec![ChatMessage::user(
            "Describe this\n\n[IMAGE:data:image/png;base64,abc]",
        )];
        let (_, input) = build_responses_input(&messages, "gpt-5");

        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"].as_array().unwrap().len(), 2);

        let json = input[0]["content"].as_array().unwrap();

        // First content = text
        assert_eq!(json[0]["type"], "input_text");
        assert!(json[0]["text"].as_str().unwrap().contains("Describe this"));

        // Second content = image
        assert_eq!(json[1]["type"], "input_image");
        assert_eq!(json[1]["image_url"], "data:image/png;base64,abc");
    }

    #[test]
    fn build_responses_input_preserves_text_only_messages() {
        let messages = vec![ChatMessage::user("Hello without images")];
        let (_, input) = build_responses_input(&messages, "gpt-5");

        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["content"].as_array().unwrap().len(), 1);

        let json = &input[0]["content"][0];
        assert_eq!(json["type"], "input_text");
        assert_eq!(json["text"], "Hello without images");
    }

    #[test]
    fn build_responses_input_handles_multiple_images() {
        let messages = vec![ChatMessage::user(
            "Compare these: [IMAGE:data:image/png;base64,img1] and [IMAGE:data:image/jpeg;base64,img2]",
        )];
        let (_, input) = build_responses_input(&messages, "gpt-5");

        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["content"].as_array().unwrap().len(), 3); // text + 2 images

        let json = input[0]["content"].as_array().unwrap();

        assert_eq!(json[0]["type"], "input_text");
        assert_eq!(json[1]["type"], "input_image");
        assert_eq!(json[2]["type"], "input_image");
    }

    #[test]
    fn stream_idle_bound_follows_configured_timeout_secs() {
        let bound_for = |provider_timeout_secs| {
            let options = ModelProviderRuntimeOptions {
                provider_timeout_secs,
                secrets_encrypt: false,
                ..ModelProviderRuntimeOptions::default()
            };
            OpenAiCodexModelProvider::new("test", &options, None)
                .expect("provider should initialize")
                .stream_idle_bound()
        };
        let secs = |s| std::time::Duration::from_secs(s);

        assert_eq!(
            bound_for(Some(3600)),
            crate::StreamIdleBound::Configurable(secs(3600))
        );
        // Unset or below the floor keeps the 300 s default.
        assert_eq!(
            bound_for(None),
            crate::StreamIdleBound::Configurable(crate::STREAM_IDLE_TIMEOUT)
        );
        assert_eq!(
            bound_for(Some(120)),
            crate::StreamIdleBound::Configurable(crate::STREAM_IDLE_TIMEOUT)
        );
    }

    #[test]
    fn capabilities_includes_vision() {
        let options = ModelProviderRuntimeOptions {
            secrets_encrypt: false,
            ..ModelProviderRuntimeOptions::default()
        };
        let provider = OpenAiCodexModelProvider::new("test", &options, None)
            .expect("provider should initialize");
        let caps = provider.capabilities();

        assert!(caps.native_tool_calling);
        assert!(caps.vision);
    }

    #[test]
    fn provider_advertises_streaming_tool_events() {
        let provider =
            OpenAiCodexModelProvider::new("test", &ModelProviderRuntimeOptions::default(), None)
                .expect("provider should initialize");

        assert!(provider.supports_streaming());
        assert!(provider.supports_streaming_tool_events());
    }

    #[test]
    fn build_function_call_item_sanitizes_invalid_arguments_to_empty_object() {
        // Pins that the openai_codex call site of `sanitize_tool_arguments`
        // is wired in. The helper contract itself is covered in
        // `compatible::tests::sanitize_tool_arguments_*`.
        let call = ProviderToolCall {
            id: "call_bad".to_string(),
            name: "shell".to_string(),
            arguments: r#"{"command":"rm -rf"#.to_string(),
            extra_content: None,
        };

        let item = build_function_call_item(call);
        assert_eq!(item["type"], "function_call");
        assert_eq!(item["call_id"], "call_bad");
        assert_eq!(item["name"], "shell");
        assert_eq!(item["arguments"], "{}");
    }

    #[test]
    fn build_function_call_item_passes_through_valid_arguments() {
        // Companion regression: valid JSON must round-trip byte-for-byte.
        let call = ProviderToolCall {
            id: "call_ok".to_string(),
            name: "shell".to_string(),
            arguments: r#"{"command":"pwd"}"#.to_string(),
            extra_content: None,
        };

        let item = build_function_call_item(call);
        assert_eq!(item["arguments"], r#"{"command":"pwd"}"#);
    }
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;
    use crate::bounded::tests as fixture;

    #[tokio::test]
    async fn codex_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::RESPONSES_OK),
            fixture::Reply::json(200, fixture::RESPONSES_OK),
        ])
        .await;
        let state = tempfile::tempdir().unwrap();
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some(server.url.clone()),
            zeroclaw_dir: Some(state.path().to_owned()),
            ..Default::default()
        };
        let provider =
            OpenAiCodexModelProvider::new("fixture", &options, Some("fixture-key")).unwrap();
        fixture::assert_two_requests(&provider, &server).await;
    }

    #[tokio::test]
    async fn denied_stream_decode_recovery_preserves_the_cause() {
        let server = fixture::server(vec![
            fixture::Reply::stream("data: not-json\n\n"),
            fixture::Reply::json(200, fixture::RESPONSES_OK),
        ])
        .await;
        let state = tempfile::tempdir().unwrap();
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some(server.url.clone()),
            zeroclaw_dir: Some(state.path().to_owned()),
            ..Default::default()
        };
        let provider =
            OpenAiCodexModelProvider::new("fixture", &options, Some("fixture-key")).unwrap();
        let budget = crate::traits::GenerationAttemptBudget::new(1);
        let error = fixture::at_endpoint(&server.url, fixture::call(&provider, &budget, None))
            .await
            .unwrap_err();
        assert!(
            error.is::<crate::traits::GenerationAttemptBudgetExhausted>(),
            "{error:#}"
        );
        assert_ne!(
            error.root_cause().to_string(),
            crate::traits::GenerationAttemptBudgetExhausted::default().to_string()
        );
        assert_eq!(server.requests.lock().len(), 1);
    }

    #[tokio::test]
    async fn stream_decode_recovery_spends_the_second_slot() {
        let server = fixture::server(vec![
            fixture::Reply::stream("data: not-json\n\n"),
            fixture::Reply::json(200, fixture::RESPONSES_OK),
        ])
        .await;
        let state = tempfile::tempdir().unwrap();
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some(server.url.clone()),
            zeroclaw_dir: Some(state.path().to_owned()),
            ..Default::default()
        };
        let provider =
            OpenAiCodexModelProvider::new("fixture", &options, Some("fixture-key")).unwrap();
        let budget = crate::traits::GenerationAttemptBudget::new(2);
        let response = fixture::at_endpoint(&server.url, fixture::call(&provider, &budget, None))
            .await
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("ok"));
        assert_eq!(budget.remaining(), 0);
        assert_eq!(server.requests.lock().len(), 2);
    }
}

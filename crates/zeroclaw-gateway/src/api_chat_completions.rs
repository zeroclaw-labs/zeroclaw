//! OpenAI-compatible `POST /v1/chat/completions`.
//!
//! A compatibility adapter over ZeroClaw agents, not a provider passthrough:
//! `model` names a configured agent, tools run inside ZeroClaw and their
//! results are never sent to the client, and generation settings stay in
//! ZeroClaw configuration. Requests that ask for anything else are refused
//! rather than answered as if the setting had been honoured.
//!
//! The turn uses the same session ownership, per-session queue, cancellation
//! registry and transcript helpers as `/ws/chat`. One spawned task owns all of
//! that for a request; the HTTP side only renders the updates it sends.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zeroclaw_config::pairing::PairedTokenSubject;
use zeroclaw_config::schema::Config;
use zeroclaw_infra::session_backend::ClaimOutcome;
use zeroclaw_providers::ChatMessage;
use zeroclaw_runtime::agent::{Agent, TurnEvent};

use crate::AppState;
use crate::ws::{self, UsageFold};

/// Where the endpoint is served, below any configured path prefix.
pub(crate) const PATH: &str = "/v1/chat/completions";

/// Largest accepted request body. Clients that do not send a session key resend
/// their whole conversation, which outgrows the gateway's general 64 KiB limit.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Identifies this ingress in observer events and turn logs.
const CHANNEL_NAME: &str = "chat_completions";

const SESSION_KEY_HEADER: HeaderName = HeaderName::from_static("x-session-key");
/// OpenAI SDKs retry 408, 409, 429 and 5xx on their own unless this says not to.
const SHOULD_RETRY_HEADER: HeaderName = HeaderName::from_static("x-should-retry");

/// Request fields that would change behaviour ZeroClaw does not let a client
/// change. Present with any value but null, they fail the request.
pub(crate) const UNSUPPORTED_PARAMETERS: &[&str] = &[
    "temperature",
    "max_tokens",
    "max_completion_tokens",
    "top_p",
    "stop",
    "presence_penalty",
    "frequency_penalty",
    "n",
    "seed",
    "response_format",
    "logprobs",
    "top_logprobs",
    "logit_bias",
    "parallel_tool_calls",
    "service_tier",
    "reasoning_effort",
    "functions",
    "function_call",
    "modalities",
    "audio",
    "prediction",
    "web_search_options",
    "user",
];

// ── Request wire types ──────────────────────────────────────────────────────

/// The supported request fields.
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChatCompletionRequest {
    /// `zeroclaw/<agent-alias>`, or `zeroclaw`, `zeroclaw/default` or empty for
    /// the default agent.
    #[serde(default)]
    pub model: Option<String>,
    /// The conversation. The last `user` message is the turn to run.
    pub messages: Vec<ChatCompletionMessage>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub stream_options: Option<StreamOptions>,
    /// Restricts the turn to these configured tools, by name.
    #[serde(default)]
    pub tools: Option<Vec<ChatCompletionTool>>,
    /// `auto` or `none`.
    #[serde(default)]
    pub tool_choice: Option<serde_json::Value>,
    /// Accepted and ignored.
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    /// Accepted and ignored.
    #[serde(default)]
    pub store: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct StreamOptions {
    #[serde(default)]
    pub include_usage: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChatCompletionMessage {
    /// `system`, `developer`, `user` or `assistant`.
    pub role: String,
    #[serde(default)]
    pub content: Option<MessageContent>,
    /// Not supported; present so it is refused instead of ignored.
    #[serde(default)]
    pub name: Option<serde_json::Value>,
    /// Not supported; present so it is refused instead of ignored.
    #[serde(default)]
    pub tool_calls: Option<serde_json::Value>,
    /// Not supported; present so it is refused instead of ignored.
    #[serde(default)]
    pub tool_call_id: Option<serde_json::Value>,
}

/// Message text, either whole or as a list of `text` parts.
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ContentPart {
    /// Only `text` is supported.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChatCompletionTool {
    /// Only `function` is supported.
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunction,
}

/// A tool selected by name. The configured tool's own description and
/// parameters are always used; any the client sends are ignored.
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ToolFunction {
    pub name: String,
}

// ── Response wire types ─────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChatCompletionResponse {
    id: String,
    object: &'static str,
    created: i64,
    /// `zeroclaw/<agent-alias>` of the agent that ran the turn.
    model: String,
    choices: Vec<ResponseChoice>,
    usage: CompletionUsage,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ResponseChoice {
    index: u32,
    message: AssistantMessage,
    finish_reason: &'static str,
    logprobs: Option<()>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct AssistantMessage {
    role: &'static str,
    content: String,
}

/// Token counts summed over every model call the turn made.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct CompletionUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

/// One `data:` frame of a streamed response.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChatCompletionChunk {
    id: String,
    object: &'static str,
    created: i64,
    model: String,
    choices: Vec<ChunkChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<CompletionUsage>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChunkChoice {
    index: u32,
    delta: ChunkDelta,
    finish_reason: Option<&'static str>,
    logprobs: Option<()>,
}

#[derive(Debug, Default, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChunkDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ErrorResponse {
    error: ErrorDetail,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ErrorDetail {
    message: String,
    #[serde(rename = "type")]
    kind: &'static str,
    /// The request field at fault, when there is one.
    param: Option<String>,
    code: Option<&'static str>,
}

/// A failure on its way to becoming the OpenAI error envelope.
#[derive(Debug, Clone)]
struct ApiError {
    status: StatusCode,
    kind: &'static str,
    code: Option<&'static str>,
    message: String,
    param: Option<String>,
    retry_after_secs: Option<u64>,
    /// The turn started, so tools may already have run: a client that repeats
    /// the request would repeat their effects.
    turn_started: bool,
}

impl ApiError {
    fn new(
        status: StatusCode,
        kind: &'static str,
        code: Option<&'static str>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            kind,
            code,
            message: message.into(),
            param: None,
            retry_after_secs: None,
            turn_started: false,
        }
    }

    fn invalid(param: &str, message: impl Into<String>) -> Self {
        Self {
            param: Some(param.to_string()),
            ..Self::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                None,
                message,
            )
        }
    }

    fn unsupported(param: &str, message: impl Into<String>) -> Self {
        Self {
            code: Some("unsupported_parameter"),
            ..Self::invalid(param, message)
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            None,
            message,
        )
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            None,
            message,
        )
    }

    fn timeout() -> Self {
        Self::new(
            StatusCode::REQUEST_TIMEOUT,
            "server_error",
            Some("timeout"),
            "The request timed out",
        )
    }

    fn rate_limited(message: impl Into<String>, retry_after_secs: u64) -> Self {
        Self {
            retry_after_secs: Some(retry_after_secs),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                Some("rate_limit_exceeded"),
                message,
            )
        }
    }

    fn after_turn_started(mut self) -> Self {
        self.turn_started = true;
        self
    }

    fn body(&self) -> ErrorResponse {
        ErrorResponse {
            error: ErrorDetail {
                message: self.message.clone(),
                kind: self.kind,
                param: self.param.clone(),
                code: self.code,
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.body())).into_response();
        let headers = response.headers_mut();
        if let Some(secs) = self.retry_after_secs {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(secs));
        }
        if self.turn_started {
            headers.insert(SHOULD_RETRY_HEADER, HeaderValue::from_static("false"));
        }
        response
    }
}

// ── Request validation ──────────────────────────────────────────────────────

/// The tools a request leaves the agent.
#[derive(Debug, PartialEq, Eq)]
enum ToolScope {
    /// The agent's own configured set.
    Configured,
    /// No tools at all (`tool_choice: "none"`).
    Disabled,
    /// Only these names.
    Only(Vec<String>),
}

/// Where the agent's prior turns come from.
#[derive(Debug, PartialEq, Eq)]
enum HistorySource {
    /// The stored transcript of the session.
    Stored,
    /// The request's own earlier messages; the stored transcript is only
    /// appended to.
    Request(Vec<(String, String)>),
}

/// A validated request.
#[derive(Debug)]
struct TurnRequest {
    /// The user message to run.
    user_message: String,
    /// `system` and `developer` text, already rendered for the user turn.
    context: Option<String>,
    history: HistorySource,
    tools: ToolScope,
    model: String,
    stream: bool,
    include_usage: bool,
}

fn parse_request(body: &[u8]) -> Result<TurnRequest, ApiError> {
    let raw: serde_json::Value = serde_json::from_slice(body).map_err(|e| ApiError {
        param: None,
        ..ApiError::invalid("", format!("The request body is not valid JSON: {e}"))
    })?;
    if let Some(name) = UNSUPPORTED_PARAMETERS
        .iter()
        .find(|name| raw.get(**name).is_some_and(|value| !value.is_null()))
    {
        return Err(ApiError::unsupported(
            name,
            format!(
                "`{name}` is not supported per request; generation settings belong to the \
                 agent's ZeroClaw configuration. Remove it from the request."
            ),
        ));
    }
    let request: ChatCompletionRequest = serde_json::from_value(raw).map_err(|e| ApiError {
        param: None,
        ..ApiError::invalid("", format!("Invalid chat completions request: {e}"))
    })?;

    let tools = tool_scope(&request)?;
    let multiple = request.messages.len() > 1;
    let mut context = Vec::new();
    let mut turns = Vec::new();
    for (index, message) in request.messages.into_iter().enumerate() {
        let (role, text) = message_text(index, message)?;
        if role == "system" || role == "developer" {
            if !text.trim().is_empty() {
                context.push(text);
            }
        } else {
            turns.push((role, text));
        }
    }
    let user_message = match turns.pop() {
        Some((role, text)) if role == "user" && !text.trim().is_empty() => text,
        _ => {
            return Err(ApiError::invalid(
                "messages",
                "The last message must be a `user` message with text",
            ));
        }
    };

    Ok(TurnRequest {
        user_message,
        context: (!context.is_empty()).then(|| render_request_context(&context)),
        history: if multiple {
            HistorySource::Request(turns)
        } else {
            HistorySource::Stored
        },
        tools,
        model: request.model.unwrap_or_default(),
        stream: request.stream.unwrap_or(false),
        include_usage: request
            .stream_options
            .and_then(|options| options.include_usage)
            .unwrap_or(false),
    })
}

/// Client-supplied `system`/`developer` text as the opening of a user turn. The
/// label tells the model it is the client's text, not ZeroClaw's own system
/// prompt.
fn render_request_context(parts: &[String]) -> String {
    format!(
        "[Context supplied by the API client with this message]\n{}\n[End of client context]\n\n",
        parts.join("\n\n")
    )
}

fn message_text(
    index: usize,
    message: ChatCompletionMessage,
) -> Result<(String, String), ApiError> {
    let refuse = |what: String| Err(ApiError::invalid("messages", what));
    if !matches!(
        message.role.as_str(),
        "system" | "developer" | "user" | "assistant"
    ) {
        return refuse(format!(
            "messages[{index}].role must be system, developer, user or assistant; tool results \
             are handled inside ZeroClaw"
        ));
    }
    for (name, value) in [
        ("name", &message.name),
        ("tool_calls", &message.tool_calls),
        ("tool_call_id", &message.tool_call_id),
    ] {
        if value.is_some() {
            return refuse(format!("messages[{index}].{name} is not supported"));
        }
    }
    let text = match message.content {
        None => String::new(),
        Some(MessageContent::Text(text)) => text,
        Some(MessageContent::Parts(parts)) => {
            let mut texts = Vec::with_capacity(parts.len());
            for part in parts {
                match part.text {
                    Some(text) if part.kind == "text" => texts.push(text),
                    _ => {
                        return refuse(format!(
                            "messages[{index}].content supports only text parts"
                        ));
                    }
                }
            }
            texts.join("\n")
        }
    };
    Ok((message.role, text))
}

fn tool_scope(request: &ChatCompletionRequest) -> Result<ToolScope, ApiError> {
    let disabled = match &request.tool_choice {
        None => false,
        Some(choice) => match choice.as_str() {
            Some("auto") => false,
            Some("none") => true,
            _ => {
                return Err(ApiError::unsupported(
                    "tool_choice",
                    "`tool_choice` supports only \"auto\" and \"none\"",
                ));
            }
        },
    };
    let Some(tools) = &request.tools else {
        return Ok(if disabled {
            ToolScope::Disabled
        } else {
            ToolScope::Configured
        });
    };
    if tools.is_empty() {
        return Err(ApiError::invalid(
            "tools",
            "`tools` must not be empty; omit it, or send `tool_choice: \"none\"`",
        ));
    }
    let mut names = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool.kind != "function" || tool.function.name.trim().is_empty() {
            return Err(ApiError::invalid(
                "tools",
                "Each tool must have type \"function\" and a function name",
            ));
        }
        names.push(tool.function.name.clone());
    }
    Ok(if disabled {
        ToolScope::Disabled
    } else {
        ToolScope::Only(names)
    })
}

/// Map `model` to the agent that runs the turn. Anything that is not an agent
/// reference fails: running the default agent for `gpt-4` would mislead.
fn resolve_agent(model: &str, config: &Config) -> Result<String, ApiError> {
    let alias = match model.trim() {
        "" | "zeroclaw" | "zeroclaw/default" => config
            .resolved_runtime_agent_alias()
            .ok_or_else(|| ApiError::unavailable("No ZeroClaw agent is configured"))?,
        other => other
            .strip_prefix("zeroclaw/")
            .filter(|alias| !alias.is_empty())
            .ok_or_else(|| {
                ApiError::invalid(
                    "model",
                    "`model` must be `zeroclaw/<agent-alias>`, or `zeroclaw` for the default \
                     agent",
                )
            })?,
    };
    if !config
        .agent(alias)
        .is_some_and(zeroclaw_config::schema::AliasedAgentConfig::is_dispatchable)
    {
        return Err(ApiError {
            code: Some("model_not_found"),
            ..ApiError::invalid(
                "model",
                format!("Agent `{alias}` is not configured, or is not enabled"),
            )
        });
    }
    if config
        .resolved_model_provider_for_agent(alias)
        .and_then(|(_, _, provider)| provider.model.as_deref())
        .is_none_or(|model| model.trim().is_empty())
    {
        return Err(ApiError::unavailable(format!(
            "Agent `{alias}` has no model configured"
        )));
    }
    Ok(alias.to_string())
}

/// The session id from `x-session-key`, or a new one. The id is the same one
/// `/ws/chat?session_id=` and `/api/sessions/{id}` use.
fn session_id_from(headers: &HeaderMap) -> Result<String, ApiError> {
    let Some(value) = headers.get(SESSION_KEY_HEADER) else {
        return Ok(uuid::Uuid::new_v4().to_string());
    };
    value
        .to_str()
        .ok()
        .filter(|id| zeroclaw_api::session_keys::is_canonical_session_key(id))
        .map(str::to_string)
        .ok_or_else(|| {
            ApiError::invalid(
                "x-session-key",
                "`x-session-key` must contain only [A-Za-z0-9_-] and must not be empty",
            )
        })
}

// ── HTTP handler ────────────────────────────────────────────────────────────

/// The route. It is always mounted and answers 404 while the endpoint is off:
/// the gateway's fallback serves GET only, so an absent POST route would answer
/// 405, and mounting on a startup snapshot would ignore a live config change.
pub(crate) fn routes() -> Router<AppState> {
    Router::new().route(PATH, post(handle_chat_completions))
}

async fn handle_chat_completions(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match serve(state, peer, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn serve(
    state: AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let (enabled, timeout_secs, cutover) = {
        let config = state.config.read();
        (
            config.gateway.chat_completions_enabled,
            crate::gateway_long_running_request_timeout_secs(&config.gateway),
            config.gateway.acp_webchat_cutover,
        )
    };
    if !enabled {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            None,
            "Not found",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    authorize(&state, peer, headers)?;
    // A cross-site page can send any other content type without a preflight.
    if !is_json(headers) {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_request_error",
            None,
            "Content-Type must be application/json",
        ));
    }
    if cutover {
        return Err(ApiError::unavailable(
            "Chat completions are unavailable while `gateway.acp_webchat_cutover` is on: it \
             retires the session store this endpoint saves to",
        ));
    }
    let body = tokio::time::timeout_at(deadline, axum::body::to_bytes(body, MAX_REQUEST_BYTES))
        .await
        .map_err(|_| ApiError::timeout())?
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                None,
                format!("The request body exceeds {MAX_REQUEST_BYTES} bytes"),
            )
        })?;
    let request = parse_request(&body)?;
    let agent_alias = {
        let config = state.config.read();
        resolve_agent(&request.model, &config)?
    };
    let session_id = session_id_from(headers)?;

    let shape = ReplyShape {
        id: format!("chatcmpl-{}", uuid::Uuid::new_v4()),
        created: chrono::Utc::now().timestamp(),
        model: format!("zeroclaw/{agent_alias}"),
        include_usage: request.include_usage,
    };
    let stream = request.stream;
    // Cancelled when the client goes away: axum drops this future, or the
    // response body that later takes the guard over.
    let client_gone = CancellationToken::new();
    let guard = client_gone.clone().drop_guard();
    let (ready_tx, ready_rx) = oneshot::channel();
    let (updates_tx, mut updates_rx) = mpsc::unbounded_channel();
    let turn = TurnTask {
        state,
        session_id: session_id.clone(),
        agent_alias,
        request,
        client_gone,
        deadline,
    };
    zeroclaw_spawn::spawn!(turn.run(ready_tx, updates_tx));

    let ready = ready_rx
        .await
        .unwrap_or_else(|_| Err(ApiError::internal("The turn ended unexpectedly")));
    let result = match ready {
        Err(error) => Err(error),
        Ok(()) if stream => Ok(shape.stream(updates_rx, guard)),
        Ok(()) => {
            let finished = loop {
                match updates_rx.recv().await {
                    Some(TurnUpdate::Delta(_)) => {}
                    Some(TurnUpdate::Finished(result)) => break result,
                    None => break Err(ended_unexpectedly()),
                }
            };
            finished.map(|reply| shape.json(reply))
        }
    };
    let mut response = result.unwrap_or_else(IntoResponse::into_response);
    if let Ok(value) = HeaderValue::from_str(&session_id) {
        response.headers_mut().insert(SESSION_KEY_HEADER, value);
    }
    Ok(response)
}

fn ended_unexpectedly() -> ApiError {
    ApiError::internal("The turn ended unexpectedly").after_turn_started()
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

/// Rate limit, then the paired shared-operator bearer, with the failed-attempt
/// lockout `/webhook` applies.
fn authorize(state: &AppState, peer: SocketAddr, headers: &HeaderMap) -> Result<(), ApiError> {
    let client = crate::client_key_from_request(Some(peer), headers, state.trust_forwarded_headers);
    if !state.rate_limiter.allow_chat_completions(&client) {
        return Err(ApiError::rate_limited(
            "Too many requests; retry later",
            crate::RATE_LIMIT_WINDOW_SECS,
        ));
    }
    if !state.pairing.require_pairing() {
        return Ok(());
    }
    let token = crate::api::extract_bearer_token(headers).unwrap_or("");
    let authenticated = state
        .auth_limiter
        .check_paired_bearer(&client, || {
            state.pairing.subject_for_token(token) == Some(PairedTokenSubject::SharedOperator)
        })
        .map_err(|lockout| {
            ApiError::rate_limited(
                "Too many failed authentication attempts; retry later",
                lockout.retry_after_secs,
            )
        })?;
    if !authenticated {
        state.auth_limiter.record_attempt(&client);
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            Some("invalid_api_key"),
            "Send a paired gateway token as the API key (Authorization: Bearer <token>)",
        ));
    }
    Ok(())
}

// ── Rendering ───────────────────────────────────────────────────────────────

/// What the turn task tells the HTTP side.
enum TurnUpdate {
    Delta(String),
    /// Always the last update the HTTP side reads.
    Finished(Result<TurnReply, ApiError>),
}

struct TurnReply {
    text: String,
    usage: CompletionUsage,
}

/// The fields every frame of one reply shares.
struct ReplyShape {
    id: String,
    created: i64,
    model: String,
    include_usage: bool,
}

impl ReplyShape {
    fn json(self, reply: TurnReply) -> Response {
        Json(ChatCompletionResponse {
            id: self.id,
            object: "chat.completion",
            created: self.created,
            model: self.model,
            choices: vec![ResponseChoice {
                index: 0,
                message: AssistantMessage {
                    role: "assistant",
                    content: reply.text,
                },
                finish_reason: "stop",
                logprobs: None,
            }],
            usage: reply.usage,
        })
        .into_response()
    }

    fn chunk(&self, delta: ChunkDelta, finish_reason: Option<&'static str>) -> ChatCompletionChunk {
        ChatCompletionChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk",
            created: self.created,
            model: self.model.clone(),
            choices: vec![ChunkChoice {
                index: 0,
                delta,
                finish_reason,
                logprobs: None,
            }],
            usage: None,
        }
    }

    fn text_chunk(&self, text: String) -> Event {
        data_event(&self.chunk(
            ChunkDelta {
                role: None,
                content: Some(text),
            },
            None,
        ))
    }

    /// The SSE body. It owns `guard`, so a client that stops reading and
    /// disconnects cancels the turn.
    fn stream(
        self,
        updates: mpsc::UnboundedReceiver<TurnUpdate>,
        guard: tokio_util::sync::DropGuard,
    ) -> Response {
        let opening = data_event(&self.chunk(
            ChunkDelta {
                role: Some("assistant"),
                content: Some(String::new()),
            },
            None,
        ));
        let live = (self, updates, guard, String::new());
        let rest = futures_util::stream::unfold(Some(live), |live| async move {
            let (shape, mut updates, guard, mut streamed) = live?;
            let result = match updates.recv().await {
                Some(TurnUpdate::Delta(text)) => {
                    streamed.push_str(&text);
                    let event = shape.text_chunk(text);
                    return Some((vec![event], Some((shape, updates, guard, streamed))));
                }
                Some(TurnUpdate::Finished(result)) => result,
                None => Err(ended_unexpectedly()),
            };
            Some((shape.closing_events(&streamed, result), None))
        })
        .flat_map(futures_util::stream::iter);
        let body = futures_util::stream::once(async move { opening })
            .chain(rest)
            .map(Ok::<_, Infallible>);
        Sse::new(body)
            .keep_alive(KeepAlive::default())
            .into_response()
    }

    fn closing_events(&self, streamed: &str, result: Result<TurnReply, ApiError>) -> Vec<Event> {
        let mut events = Vec::new();
        match result {
            Ok(reply) => {
                let rest = unstreamed_tail(streamed, &reply.text);
                if !rest.is_empty() {
                    events.push(self.text_chunk(rest.to_string()));
                }
                events.push(data_event(&self.chunk(ChunkDelta::default(), Some("stop"))));
                if self.include_usage {
                    events.push(data_event(&ChatCompletionChunk {
                        choices: Vec::new(),
                        usage: Some(reply.usage),
                        ..self.chunk(ChunkDelta::default(), None)
                    }));
                }
            }
            Err(error) => events.push(data_event(&error.body())),
        }
        events.push(Event::default().data("[DONE]"));
        events
    }
}

fn data_event<T: Serialize>(value: &T) -> Event {
    Event::default()
        .json_data(value)
        .unwrap_or_else(|_| Event::default().data("{}"))
}

/// The part of the final `reply` the client has not been sent. The runtime can
/// answer without streaming (a cached reply) or add a notice after the last
/// delta, and text it streamed before a tool call is not part of the reply.
fn unstreamed_tail<'a>(streamed: &str, reply: &'a str) -> &'a str {
    (0..=reply.len())
        .rev()
        .filter_map(|end| reply.split_at_checked(end))
        .find(|(sent, _)| streamed.ends_with(sent))
        .map_or(reply, |(_, rest)| rest)
}

// ── The turn ────────────────────────────────────────────────────────────────

/// Everything one request's turn needs. It runs apart from the request future,
/// so cleanup and persistence still happen when the client disconnects or the
/// response has already been sent.
struct TurnTask {
    state: AppState,
    session_id: String,
    agent_alias: String,
    request: TurnRequest,
    client_gone: CancellationToken,
    deadline: Instant,
}

/// An agent holding its session's prior turns, ready to run.
struct PreparedTurn {
    agent: Agent,
    memory: Option<Arc<dyn zeroclaw_memory::Memory>>,
    prompts: SessionPrompts,
}

/// The session's persistent prompt state, when that feature is on.
#[derive(Default)]
struct SessionPrompts {
    enabled: bool,
    tools_allowed: bool,
    budget: Option<zeroclaw_infra::session_backend::SessionPromptBudget>,
    owner: Option<zeroclaw_infra::session_backend::SessionPromptOwner>,
}

impl TurnTask {
    async fn run(
        self,
        ready: oneshot::Sender<Result<(), ApiError>>,
        updates: mpsc::UnboundedSender<TurnUpdate>,
    ) {
        let state = &self.state;
        let session_key = crate::gateway_session_key(&self.session_id);
        // A deleted or replaced agent must not finish this turn, and deleting
        // it waits for turns that hold this lease.
        let generation = state.agent_lifecycle.alias_generation(&self.agent_alias);
        let _turn_lease = match state.reserve_agent_turn_at(self.agent_alias.clone(), generation) {
            Ok(lease) => lease,
            Err(error) => {
                let _ = ready.send(Err(ApiError::unavailable(error.to_string())));
                return;
            }
        };
        let (session_generation, _session_lease) =
            state.session_queue.capture_generation(&session_key).await;
        let admitted = tokio::select! {
            biased;
            _ = self.client_gone.cancelled() => return,
            _ = tokio::time::sleep_until(self.deadline) => Err(ApiError::timeout()),
            admitted = state.session_queue.acquire(&session_key) => admitted.map_err(|_| {
                ApiError::rate_limited("This session is busy with another turn; retry later", 1)
            }),
        };
        let _permit = match admitted {
            Ok(permit) => permit,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        if state.session_queue.lifecycle_generation(&session_key).await != session_generation {
            let _ = ready.send(Err(ApiError::new(
                StatusCode::CONFLICT,
                "invalid_request_error",
                Some("session_deleted"),
                "The session was deleted while this request waited for it",
            )));
            return;
        }
        // From here on, an abort or a session delete reaches this turn.
        let registration = ws::GatewayCancelTokenRegistration::register(
            state,
            &session_key,
            &self.session_id,
            session_generation,
        );
        let cancel = registration.token();
        let prepared = tokio::select! {
            biased;
            _ = self.client_gone.cancelled() => return,
            _ = cancel.cancelled() => Err(turn_cancelled()),
            _ = tokio::time::sleep_until(self.deadline) => Err(ApiError::timeout()),
            prepared = self.prepare(&session_key) => prepared,
        };
        match prepared {
            Ok(prepared) => {
                let _ = ready.send(Ok(()));
                self.drive(&session_key, prepared, cancel, updates).await;
            }
            Err(error) => {
                let _ = ready.send(Err(error));
            }
        }
    }

    /// Build and narrow the agent, then claim the session and restore its
    /// history. Nothing is claimed until the request is known to be runnable,
    /// and nothing stored is read before the claim proves this agent owns it.
    async fn prepare(&self, session_key: &str) -> Result<PreparedTurn, ApiError> {
        let state = &self.state;
        let config = state.config.read().clone();
        let mut agent = self.build_agent(&config).await?;
        self.narrow_tools(&mut agent)?;
        self.claim_session(session_key)?;
        agent.set_channel_name(CHANNEL_NAME.to_string());
        agent.set_memory_session_id(Some(zeroclaw_api::session_keys::sanitize_session_key(
            &self.session_id,
        )));

        let prompts_enabled = config.channels.session_prompts_enabled;
        match (&self.request.history, state.session_backend.as_deref()) {
            (HistorySource::Request(turns), _) => {
                let messages: Vec<ChatMessage> = turns
                    .iter()
                    .map(|(role, text)| match role.as_str() {
                        "assistant" => ChatMessage::assistant(text),
                        _ => ChatMessage::user(text),
                    })
                    .collect();
                agent.seed_history(&messages);
            }
            (HistorySource::Stored, Some(backend)) => {
                let stored = backend
                    .try_load(session_key)
                    .map_err(|error| session_unavailable(session_key, &error.to_string()))?;
                let restored = ws::restore_agent_history(
                    Some(backend),
                    &mut agent,
                    session_key,
                    &stored,
                    prompts_enabled,
                )
                .map_err(|()| session_unavailable(session_key, "history restore refused"))?;
                if restored.persisted {
                    state.session_queue.advance_generation(session_key);
                }
            }
            (HistorySource::Stored, None) => {}
        }

        let prompts = self.session_prompts(session_key, prompts_enabled, &mut agent)?;
        agent.set_next_turn_context(self.request.context.clone());
        let memory = if state.auto_save {
            // Only consolidation uses this handle; the turn runs without it.
            ws::resolve_ws_memory_handle(&config, &self.agent_alias)
                .await
                .unwrap_or_else(|error| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "agent": &self.agent_alias,
                                "error": format!("{error:#}"),
                            })),
                        "chat completions memory resolution failed; consolidation skipped"
                    );
                    None
                })
        } else {
            None
        };
        Ok(PreparedTurn {
            agent,
            memory,
            prompts,
        })
    }

    /// The same agent `/ws/chat` builds. No approval channel is registered on
    /// it: nobody can answer a prompt on this route, so a tool that needs
    /// approval is denied.
    async fn build_agent(&self, config: &Config) -> Result<Agent, ApiError> {
        let state = &self.state;
        let failed = |error: anyhow::Error| {
            let detail = zeroclaw_providers::sanitize_api_error(&format!("{error:#}"));
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "agent": &self.agent_alias,
                        "error": detail,
                    })),
                "chat completions agent initialization failed"
            );
            ApiError::internal("The agent could not be started; see the gateway log")
        };
        let cwd = ws::resolve_ws_session_cwd(None, config, &self.agent_alias).map_err(failed)?;
        let capability = zeroclaw_runtime::AgentExecutionCapability::from_parts(
            state.config.clone(),
            state.agent_lifecycle.clone(),
        );
        Agent::from_live_config_with_session_cwd_and_mcp_backchannel_with_capability(
            state.config.clone(),
            &self.agent_alias,
            Some(&cwd),
            true,
            false,
            false,
            state.sop_engine.clone().map(Into::into),
            state.sop_audit.clone().map(Into::into),
            Some(state.canvas_store.clone()),
            Some(capability),
        )
        .await
        .map_err(failed)
    }

    /// Restrict the agent to the requested tools: what the model is offered and
    /// what can run are the same narrowed set. Narrowing also removes tools
    /// that could act outside it, such as `delegate`, so naming one of those is
    /// refused like an unknown name rather than silently dropped.
    fn narrow_tools(&self, agent: &mut Agent) -> Result<(), ApiError> {
        let names = match &self.request.tools {
            ToolScope::Configured => return Ok(()),
            ToolScope::Disabled => &[][..],
            ToolScope::Only(names) => names.as_slice(),
        };
        agent.narrow_to_principal_tools(Some(names));
        let held = agent.tool_names();
        let missing: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !held.contains(name))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(ApiError::invalid(
            "tools",
            format!(
                "Not available to this agent in a tool-restricted request: {}",
                missing.join(", ")
            ),
        ))
    }

    /// Prove this agent owns the session, whatever the request carries. The
    /// owner is not named: the caller only learns the key is taken.
    fn claim_session(&self, session_key: &str) -> Result<(), ApiError> {
        let Some(backend) = &self.state.session_backend else {
            return Ok(());
        };
        let refuse = |code, message: &str| {
            Err(ApiError {
                code: Some(code),
                ..ApiError::invalid("x-session-key", message)
            })
        };
        match backend.claim_session_agent_alias(session_key, &self.agent_alias) {
            Ok(ClaimOutcome::Claimed) => Ok(()),
            Ok(ClaimOutcome::Conflict(_)) => refuse(
                "session_owned_by_other_agent",
                "This session belongs to a different agent",
            ),
            Ok(ClaimOutcome::NeedsMigration) => refuse(
                "session_needs_migration",
                "This session has history but no recorded owner; run `zeroclaw migrate \
                 session-ownership` first",
            ),
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
                Err(ApiError::unavailable(
                    "The configured session backend cannot record which agent owns a session; \
                     use the SQLite backend",
                ))
            }
            Err(error) => Err(session_unavailable(session_key, &error.to_string())),
        }
    }

    /// Attach the session's persistent prompts, as a WebSocket turn does.
    fn session_prompts(
        &self,
        session_key: &str,
        enabled: bool,
        agent: &mut Agent,
    ) -> Result<SessionPrompts, ApiError> {
        if !enabled {
            return Ok(SessionPrompts::default());
        }
        let backend = self.state.session_backend.as_deref().ok_or_else(|| {
            ApiError::unavailable(
                "Session prompts are enabled but session storage is not available",
            )
        })?;
        let snapshot =
            zeroclaw_infra::session_prompts::admit_session_prompt_snapshot(backend, session_key)
                .map_err(|error| session_unavailable(session_key, &error.to_string()))?;
        agent.set_session_prompt_attachments(snapshot.rendered);
        let budget = ws::websocket_session_prompt_budget(true, || agent.session_prompt_budget())
            .map_err(|error| session_unavailable(session_key, &error.to_string()))?;
        Ok(SessionPrompts {
            enabled,
            tools_allowed: true,
            budget,
            owner: Some(snapshot.owner),
        })
    }

    async fn drive(
        &self,
        session_key: &str,
        prepared: PreparedTurn,
        cancel: CancellationToken,
        updates: mpsc::UnboundedSender<TurnUpdate>,
    ) {
        use ::zeroclaw_log::Instrument as _;
        use zeroclaw_runtime::agent::cost;

        let PreparedTurn {
            mut agent,
            memory,
            prompts,
        } = prepared;
        let state = &self.state;
        let turn_id = uuid::Uuid::new_v4().to_string();
        let (alias, provider, model) = agent.attribution_fields();
        let _ = state.event_tx.send(serde_json::json!({
            "type": "agent_start",
            "model_provider": provider,
            "model": model,
        }));
        self.record_state(session_key, "running", Some(&turn_id));

        let cost_context = state.cost_tracker.as_ref().map(|tracker| {
            cost::tool_loop_cost_tracking_context_from_tracker(
                &state.config.read(),
                &alias,
                tracker.clone(),
            )
        });
        let turn_usage = state
            .cost_tracker
            .as_ref()
            .map(|_| Arc::new(parking_lot::Mutex::new(cost::TurnUsage::default())));
        let span = ::zeroclaw_log::info_span!(
            target: "zeroclaw_log_internal_scope",
            "zeroclaw_scope",
            session_key = %session_key,
            agent_alias = %alias,
            model_provider = %provider,
            model = %model,
            channel = CHANNEL_NAME,
        );
        let (event_tx, event_rx) = mpsc::channel(64);
        let turn = Box::pin(
            ws::scope_websocket_session_prompt_context(
                prompts.tools_allowed,
                state.session_backend.clone(),
                prompts.budget,
                prompts.owner,
                Some(session_key.to_string()),
                cost::TOOL_LOOP_TURN_USAGE.scope(
                    turn_usage,
                    cost::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                        cost_context,
                        agent.turn_streamed_for_bridge(
                            &self.request.user_message,
                            event_tx,
                            Some(cancel.clone()),
                            None,
                        ),
                    ),
                ),
            )
            .instrument(span),
        );
        let (result, usage) = tokio::join!(turn, self.relay(event_rx, &cancel, &updates));

        let new_messages = match &result {
            Ok(success) => &success.new_messages,
            Err(error) => &error.new_messages,
        };
        let cancelled = result.as_ref().is_err_and(|error| {
            zeroclaw_runtime::agent::loop_::is_tool_loop_cancelled(&error.error)
        });
        self.persist(session_key, &agent, new_messages, prompts.enabled);

        let finished = match result {
            Ok(success) => {
                ws::spawn_turn_consolidation(
                    state,
                    &agent,
                    memory,
                    session_key,
                    &turn_id,
                    &self.request.user_message,
                    &success.response,
                );
                Ok(TurnReply {
                    text: zeroclaw_runtime::agent::append_safeguard_fallback_notice(
                        success.response,
                        success.safeguard_fallback.as_ref(),
                    ),
                    usage: CompletionUsage {
                        prompt_tokens: usage.total_input_tokens.unwrap_or(0),
                        completion_tokens: usage.total_output_tokens.unwrap_or(0),
                        total_tokens: usage.total_tokens().unwrap_or(0),
                    },
                })
            }
            Err(_) if cancelled => Err(turn_cancelled().after_turn_started()),
            Err(error) => {
                let message =
                    zeroclaw_runtime::agent::terminal_completion_error_message(&error.error, None)
                        .unwrap_or_else(|| {
                            zeroclaw_providers::sanitize_api_error(&error.error.to_string())
                        });
                Err(ApiError::internal(message).after_turn_started())
            }
        };

        let failed = finished.is_err() && !cancelled;
        self.record_state(
            session_key,
            if failed { "error" } else { "idle" },
            failed.then_some(turn_id.as_str()),
        );
        let served_model = usage.last_model.as_deref().unwrap_or(&model);
        let served_by = usage.last_provider_ref.as_deref().unwrap_or(&provider);
        let _ = state.event_tx.send(match &finished {
            Err(error) if failed => serde_json::json!({
                "type": "error",
                "component": CHANNEL_NAME,
                "message": error.message,
            }),
            _ => serde_json::json!({
                "type": "agent_end",
                "model_provider": provider,
                "model": served_model,
                "provider_ref": served_by,
            }),
        });
        let attrs = serde_json::json!({
            "model_provider": provider,
            "model": served_model,
            "provider_ref": served_by,
            "session_key": session_key,
            "input_tokens": usage.total_input_tokens,
            "output_tokens": usage.total_output_tokens,
            "cancelled": cancelled,
            "error": finished.as_ref().err().map(|error| error.message.as_str()),
            "trace_id": turn_id,
        });
        if failed {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(attrs),
                "gateway_chat_completions_turn"
            );
        } else {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                    .with_outcome(if cancelled {
                        ::zeroclaw_log::EventOutcome::Failure
                    } else {
                        ::zeroclaw_log::EventOutcome::Success
                    })
                    .with_attrs(attrs),
                "gateway_chat_completions_turn"
            );
        }
        // Last, so a client that has its answer can already read the session.
        let _ = updates.send(TurnUpdate::Finished(finished));
    }

    /// Pass the turn's text on and stop the turn when the client leaves or time
    /// runs out. The queue to the client is unbounded so a client that reads
    /// slowly cannot hold the session: it is limited by the turn's own output,
    /// which this keeps in memory anyway.
    async fn relay(
        &self,
        mut events: mpsc::Receiver<TurnEvent>,
        cancel: &CancellationToken,
        updates: &mpsc::UnboundedSender<TurnUpdate>,
    ) -> UsageFold {
        let mut usage = UsageFold::default();
        let mut stopping = false;
        loop {
            tokio::select! {
                biased;
                _ = self.client_gone.cancelled(), if !stopping => {
                    stopping = true;
                    cancel.cancel();
                }
                _ = tokio::time::sleep_until(self.deadline), if !stopping => {
                    stopping = true;
                    // Answer now; a tool may take a while to notice the cancel.
                    let _ = updates.send(TurnUpdate::Finished(Err(
                        ApiError::timeout().after_turn_started(),
                    )));
                    cancel.cancel();
                }
                event = events.recv() => match event {
                    None => return usage,
                    Some(TurnEvent::Chunk { delta }) => {
                        let _ = updates.send(TurnUpdate::Delta(delta));
                    }
                    Some(event @ TurnEvent::Usage { .. }) => usage.apply(event),
                    // Tools and reasoning stay inside ZeroClaw.
                    Some(_) => {}
                }
            }
        }
    }

    /// Save the turn. A cancelled turn's messages already end with the text the
    /// client saw and the interruption marker.
    fn persist(
        &self,
        session_key: &str,
        agent: &Agent,
        new_messages: &[zeroclaw_providers::ConversationMessage],
        session_prompts_enabled: bool,
    ) {
        let Some(backend) = self.state.session_backend.as_deref() else {
            return;
        };
        let (mut transcript, breadcrumb) = match &self.request.history {
            // The agent holds the whole session, possibly trimmed: keep the
            // store equal to it, as a WebSocket turn does.
            HistorySource::Stored => (
                zeroclaw_providers::durable_chat_messages(agent.history()),
                agent.history_has_trim_breadcrumb(),
            ),
            // The agent holds the client's version of the conversation. Only
            // this exchange is new to the session.
            HistorySource::Request(_) => {
                let stored = backend.try_load(session_key).and_then(|messages| {
                    let breadcrumb = backend.get_session_trim_breadcrumb(session_key)?;
                    Ok((messages, breadcrumb.unwrap_or(false)))
                });
                match stored {
                    Ok((mut messages, breadcrumb)) => {
                        messages.extend(zeroclaw_providers::durable_chat_messages(new_messages));
                        (messages, breadcrumb)
                    }
                    Err(error) => {
                        // Writing now would replace history that is still there.
                        session_unavailable(session_key, &error.to_string());
                        return;
                    }
                }
            }
        };
        if let Some(context) = &self.request.context {
            remove_request_context(&mut transcript, context);
        }
        ws::replace_conversation_state_unless_deleted(
            backend,
            session_key,
            &transcript,
            breadcrumb,
            session_prompts_enabled,
        );
        // An open WebSocket on this session reloads before its next turn.
        self.state.session_queue.advance_generation(session_key);
    }

    fn record_state(&self, session_key: &str, value: &str, turn_id: Option<&str>) {
        if let Some(backend) = &self.state.session_backend
            && backend.session_exists(session_key)
        {
            let _ = backend.record_session_state(session_key, value, turn_id);
        }
    }
}

fn turn_cancelled() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "server_error",
        Some("turn_cancelled"),
        "The turn was cancelled",
    )
}

/// Log a session storage failure and return what the client is told about it.
fn session_unavailable(session_key: &str, error: &str) -> ApiError {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"session_key": session_key, "error": error})),
        "chat completions session storage failed"
    );
    ApiError::internal("The session could not be read or claimed; see the gateway log")
}

/// Take the client's `system`/`developer` text back out of the turn it was sent
/// with, so later turns do not replay it as something the user said.
fn remove_request_context(transcript: &mut [ChatMessage], context: &str) {
    if let Some(message) = transcript
        .iter_mut()
        .rev()
        .find(|message| message.role == "user" && message.content.contains(context))
    {
        message.content = message.content.replacen(context, "", 1);
    }
}

#[cfg(test)]
#[path = "api_chat_completions_tests.rs"]
mod tests;

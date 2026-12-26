//! Bounded one-shot ACP client for CLI agents that speak ACP over stdio.
//!
//! The wire sequence is initialize → authenticate → session/new →
//! session/prompt. Matching-session updates cross the existing capture port
//! before the one-shot visible-text projection. Authentication frames do not.
//! Every input frame and aggregate byte count is bounded before allocation
//! grows. Server permission requests follow the explicit per-alias policy
//! supplied by the provider and otherwise select reject-once so the tool fails
//! closed. Authentication method selection is provider-owned: the caller
//! supplies a selector that maps the `initialize` result to `authenticate`
//! params.

use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::time::timeout;
use zeroclaw_api::jsonrpc::{
    ACP_PROTOCOL_VERSION, JSONRPC_VERSION, JsonRpcError, JsonRpcRequest, JsonRpcResponse,
    error_codes::METHOD_NOT_FOUND, field,
};
use zeroclaw_api::model_provider::{ChatResponse, ProviderOutputBlock, StreamEvent};

/// Maximum size of one newline-delimited JSON-RPC frame.
///
/// Bounded independently of any agent's published CLI limits so a single
/// oversized NDJSON line cannot grow without bound.
const MAX_ACP_FRAME_BYTES: usize = 1_048_576;

/// Default aggregate stdout budget consumed during one ACP request (4 MiB).
///
/// Caps protocol frames plus native-tool updates for one one-shot turn. Alias
/// `max_acp_stdout_bytes` may raise this up to [`MAX_ACP_STDOUT_LIMIT_BYTES`].
pub(crate) const DEFAULT_ACP_STDOUT_LIMIT_BYTES: usize = 4_194_304;

/// The aggregate stdout budget must admit at least one valid ACP frame.
pub(crate) const MIN_ACP_STDOUT_LIMIT_BYTES: usize = MAX_ACP_FRAME_BYTES;

/// Keep a configured transport budget bounded even for tool-heavy aliases (64 MiB).
pub(crate) const MAX_ACP_STDOUT_LIMIT_BYTES: usize = 64 * 1024 * 1024;

/// How the headless ACP client answers interactive permission requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcpPermissionPolicy {
    RejectOnce,
    AllowOnce,
}

impl AcpPermissionPolicy {
    fn option_kind(self) -> &'static str {
        match self {
            Self::RejectOnce => "reject_once",
            Self::AllowOnce => "allow_once",
        }
    }
}

/// Maximum assistant text returned to the channel/runtime.
const MAX_ACP_ASSISTANT_BYTES: usize = 1_048_576;

/// Wait for two stable 150 ms intervals after the prompt response so trailing
/// `session/update` chunks are not lost (the shape of Grok Build's published
/// ACP example).
const OUTPUT_SETTLE_INTERVAL: Duration = Duration::from_millis(150);
const OUTPUT_SETTLE_INTERVALS: usize = 2;

/// One content block sent to the agent's ACP `session/prompt` endpoint.
///
/// Keep this representation typed until the JSON-RPC boundary so image bytes
/// cannot accidentally be embedded in a text block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AcpPromptContent {
    Text(String),
    Image { data: String, mime_type: String },
}

impl AcpPromptContent {
    pub(crate) fn image_from_data_uri(data_uri: &str) -> Option<Self> {
        let (header, data) = data_uri.trim().split_once(',')?;
        let mime_type = header
            .strip_prefix("data:")?
            .strip_suffix(";base64")?
            .trim();
        let data = data.trim();
        if !mime_type.starts_with("image/") || data.is_empty() {
            return None;
        }
        Some(Self::Image {
            data: data.to_string(),
            mime_type: mime_type.to_string(),
        })
    }

    fn as_json(&self) -> Value {
        match self {
            Self::Text(text) => json!({ "type": "text", "text": text }),
            Self::Image { data, mime_type } => {
                json!({ "type": "image", "data": data, "mimeType": mime_type })
            }
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum AcpError {
    #[error("ACP request timed out")]
    Timeout {
        #[source]
        source: crate::traits::StreamError,
    },
    #[error("ACP session capture failed")]
    Capture {
        #[source]
        source: anyhow::Error,
    },
    #[error("ACP transport failed while writing {phase}")]
    Write {
        phase: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("ACP transport failed while reading {phase}")]
    Read {
        phase: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("ACP process closed before {phase} completed")]
    Closed { phase: &'static str },
    #[error("ACP stdout frame exceeded {limit} bytes")]
    FrameLimit { limit: usize },
    #[error("ACP outbound frame exceeded {limit} bytes")]
    OutboundFrameLimit { limit: usize },
    #[error("ACP stdout exceeded {limit} bytes")]
    StdoutLimit { limit: usize },
    #[error("ACP assistant output exceeded {limit} bytes")]
    AssistantLimit { limit: usize },
    #[error("ACP returned invalid JSON during {phase}")]
    InvalidJson {
        phase: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// Classified child details remain available for capture, while public
    /// text and the source chain keep their existing phase-only contract.
    #[error("ACP returned an error during {phase}{code}", code = public_remote_error_code(.failure))]
    Remote {
        phase: &'static str,
        // Deliberately not an Error source: child-controlled details do not
        // belong in public error chains.
        failure: Box<crate::dispatch::ProviderProtocolFailure>,
    },
    #[error("ACP {phase} response was incomplete")]
    Incomplete { phase: &'static str },
    #[error("ACP initialize returned no usable authentication method")]
    NoAuthenticationMethod,
    #[error("ACP initialize protocolVersion mismatch")]
    ProtocolVersion,
    #[error("ACP session/prompt completed without agent message text")]
    EmptyOutput,
    #[error("ACP session/prompt ended with a non-success stopReason")]
    StopReason,
    #[error("ACP could not encode an internal request")]
    Encode,
    /// The provider's session policy refused the created session. `reason`
    /// is provider-owned static text, never child-controlled.
    #[error("ACP session rejected: {reason}")]
    SessionPolicy { reason: &'static str },
}

impl AcpError {
    pub(crate) fn protocol_failure(&self) -> Option<&crate::dispatch::ProviderProtocolFailure> {
        match self {
            Self::Remote { failure, .. } => Some(failure),
            _ => None,
        }
    }

    pub(crate) fn error_key(&self) -> &'static str {
        match self {
            Self::Timeout { .. } => "timeout",
            Self::Capture { .. } => "capture_failed",
            Self::Write { .. } => "acp_write_failed",
            Self::Read { .. } => "acp_read_failed",
            Self::Closed { .. } => "acp_closed",
            Self::FrameLimit { .. } => "acp_frame_limit",
            Self::OutboundFrameLimit { .. } => "acp_outbound_frame_limit",
            Self::StdoutLimit { .. } => "acp_stdout_limit",
            Self::AssistantLimit { .. } => "acp_assistant_limit",
            Self::InvalidJson { .. } => "acp_invalid_json",
            Self::Remote { .. } => "acp_remote_error",
            Self::Incomplete { .. } => "acp_incomplete_response",
            Self::NoAuthenticationMethod => "acp_auth_unavailable",
            Self::ProtocolVersion => "acp_protocol_version",
            Self::EmptyOutput => "acp_empty_output",
            Self::StopReason => "acp_stop_reason",
            Self::Encode => "acp_encode_failed",
            Self::SessionPolicy { .. } => "acp_session_policy",
        }
    }
}

tokio::task_local! {
    static REQUEST_DEADLINE: tokio::time::Instant;
}

pub(crate) async fn scope_deadline<F: std::future::Future>(
    duration: std::time::Duration,
    future: F,
) -> F::Output {
    // Production callers clamp this budget to at most one hour in their
    // builders; it cannot overflow Instant. Persistence is outside the race.
    REQUEST_DEADLINE
        .scope(tokio::time::Instant::now() + duration, future)
        .await
}

async fn deadline_io<F: std::future::Future>(future: F) -> Result<F::Output, AcpError> {
    let Ok(deadline) = REQUEST_DEADLINE.try_with(|deadline| *deadline) else {
        return Ok(future.await);
    };
    let elapsed = || AcpError::Timeout {
        source: crate::traits::StreamError::ResponseTimeout("ACP deadline elapsed".into()),
    };
    // A durable observation may finish after the deadline. Settle it before
    // checking the budget for another read or permission response.
    if tokio::time::Instant::now() >= deadline {
        return Err(elapsed());
    }
    tokio::time::timeout_at(deadline, future)
        .await
        .map_err(|_| elapsed())
}

/// Provider identity used to label public ACP errors and stable log keys.
///
/// `label` prefixes public error text (for example `"Grok"` yields
/// `"Grok ACP ..."`); `key_prefix` prefixes stable error keys (for example
/// `"grok_cli"` yields `"grok_cli_acp_..."`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AcpCliFlavor {
    pub(crate) label: &'static str,
    pub(crate) key_prefix: &'static str,
}

impl AcpCliFlavor {
    /// Stable log key for a provider-scoped event suffix.
    pub(crate) fn error_key(self, suffix: &str) -> String {
        format!("{}_{}", self.key_prefix, suffix)
    }
}

/// An [`AcpError`] carrying the provider label for public display.
#[derive(Debug, Error)]
#[error("{} {error}", flavor.label)]
pub(crate) struct LabeledAcpError {
    pub(crate) flavor: AcpCliFlavor,
    #[source]
    pub(crate) error: AcpError,
}

impl LabeledAcpError {
    pub(crate) fn error_key(&self) -> String {
        self.flavor.error_key(self.error.error_key())
    }
}

/// Provider check applied to the `session/new` result before any prompt is
/// sent. Must return [`AcpError::SessionPolicy`] to refuse the session.
pub(crate) type SessionCheck<'a> = &'a (dyn Fn(&Value) -> Result<(), AcpError> + Send + Sync);

/// Inputs for one bounded ACP prompt against an already-spawned child.
pub(crate) struct OneshotPrompt<'a> {
    pub(crate) prompt: &'a [AcpPromptContent],
    pub(crate) cwd: &'a Path,
    pub(crate) permission_policy: AcpPermissionPolicy,
    pub(crate) max_stdout_bytes: usize,
    /// Optional `_meta` object sent with `session/new`.
    pub(crate) session_meta: Option<&'a Value>,
    /// Optional model selected with `session/set_model` after `session/new`.
    pub(crate) model: Option<&'a str>,
    /// Optional policy check on the `session/new` result.
    pub(crate) session_check: Option<SessionCheck<'a>>,
    /// Text an agent puts at the start of a message chunk to report a failed
    /// turn in band. When a chunk begins with it (after leading whitespace),
    /// the reply starts there and any partial answer before it is dropped, so
    /// the provider classifies the failure instead of returning a truncated
    /// answer. The marker may span chunks; it is matched only at a chunk start.
    pub(crate) failure_marker: Option<&'a str>,
}

/// Agent message text for the current turn plus the byte offset where each
/// `agent_message_chunk` began, so a failure marker is recognized only at a
/// chunk boundary and never inside the model's own text.
#[derive(Debug, Default)]
struct AssistantOutput {
    text: String,
    chunk_starts: Vec<usize>,
}

impl AssistantOutput {
    fn clear(&mut self) {
        self.text.clear();
        self.chunk_starts.clear();
    }

    fn push_chunk(&mut self, chunk: &str) -> Result<(), AcpError> {
        let next_len =
            self.text
                .len()
                .checked_add(chunk.len())
                .ok_or(AcpError::AssistantLimit {
                    limit: MAX_ACP_ASSISTANT_BYTES,
                })?;
        if next_len > MAX_ACP_ASSISTANT_BYTES {
            return Err(AcpError::AssistantLimit {
                limit: MAX_ACP_ASSISTANT_BYTES,
            });
        }
        self.chunk_starts.push(self.text.len());
        self.text.push_str(chunk);
        Ok(())
    }

    /// The trimmed reply, starting at the first chunk that opens with
    /// `failure_marker` when one is declared and present.
    fn reply(&self, failure_marker: Option<&str>) -> &str {
        // Each chunk start is the length `text` had before that chunk was
        // appended, so `get` always finds it.
        let failure_reply = failure_marker.and_then(|marker| {
            self.chunk_starts.iter().find_map(|&start| {
                self.text
                    .get(start..)
                    .filter(|rest| rest.trim_start().starts_with(marker))
            })
        });
        failure_reply.unwrap_or(self.text.as_str()).trim()
    }
}

/// Map a small set of well-known integer JSON-RPC codes to fixed public
/// suffixes. Unknown or non-integer codes stay empty so hostile strings never
/// escape into provider errors.
fn public_remote_error_code(failure: &crate::dispatch::ProviderProtocolFailure) -> &'static str {
    failure
        .error()
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|code| match code {
            -32700 => Some(" (code -32700)"),
            -32600 => Some(" (code -32600)"),
            -32601 => Some(" (code -32601)"),
            -32602 => Some(" (code -32602)"),
            -32603 => Some(" (code -32603)"),
            _ => None,
        })
        .unwrap_or("")
}

fn remote_error(phase: &'static str, message: &Value) -> AcpError {
    AcpError::Remote {
        phase,
        failure: Box::new(crate::dispatch::ProviderProtocolFailure::new(json!({
            "error": message.get("error"),
        }))),
    }
}

/// Exact request/response ID equality for this client.
///
/// Accepts only integer JSON numbers equal to `expected`, or a string whose
/// entire content is the decimal form of `expected`. Fractional numbers (e.g.
/// `1.9`) must not match, per JSON-RPC 2.0's guidance against fractional IDs.
fn json_rpc_id_matches(value: Option<&Value>, expected: u64) -> bool {
    let Some(value) = value else {
        return false;
    };
    match value {
        Value::Number(number) => {
            if let Some(as_u64) = number.as_u64() {
                return as_u64 == expected;
            }
            // Reject values that only fit as f64 (including 1.9 -> 1 casts).
            false
        }
        Value::String(text) => text.as_str() == expected.to_string(),
        _ => false,
    }
}

fn message_session_id(message: &Value) -> Option<&str> {
    message
        .pointer("/params/sessionId")
        .or_else(|| message.pointer("/params/session_id"))
        .and_then(Value::as_str)
}

/// Drop notifications and server requests that do not target the one-shot
/// session this client created. Missing sessionId is treated as non-matching
/// once a session exists.
fn session_matches(message: &Value, session_id: Option<&str>) -> bool {
    let Some(expected) = session_id else {
        return true;
    };
    message_session_id(message) == Some(expected)
}

/// Run one prompt against an already-spawned ACP stdio child.
///
/// `select_auth` maps the `initialize` result to the complete `authenticate`
/// params, or `None` to skip `authenticate` and use the agent's cached
/// sign-in. It must fail with [`AcpError::NoAuthenticationMethod`] rather
/// than guess when no acceptable method is advertised.
pub(crate) async fn run_oneshot_prompt<W, R, A>(
    stdin: &mut W,
    stdout: R,
    request: &OneshotPrompt<'_>,
    select_auth: A,
) -> Result<String, AcpError>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    A: FnOnce(&Value) -> Result<Option<Value>, AcpError>,
{
    let OneshotPrompt {
        prompt,
        cwd,
        permission_policy,
        max_stdout_bytes,
        session_meta,
        model,
        session_check,
        failure_marker,
    } = *request;
    let mut reader = AcpReader::new(stdout, max_stdout_bytes);
    let mut next_id = 1_u64;
    let mut assistant = AssistantOutput::default();

    let initialize = rpc_request(
        stdin,
        &mut reader,
        &mut next_id,
        "initialize",
        json!({
            "protocolVersion": ACP_PROTOCOL_VERSION,
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false
            }
        }),
        &mut assistant,
        permission_policy,
        None,
    )
    .await?;
    validate_protocol_version(&initialize)?;

    if let Some(authenticate) = select_auth(&initialize)? {
        rpc_request(
            stdin,
            &mut reader,
            &mut next_id,
            "authenticate",
            authenticate,
            &mut assistant,
            permission_policy,
            None,
        )
        .await?;
    }

    let mut session_params = json!({
        "cwd": cwd,
        "mcpServers": []
    });
    if let Some(meta) = session_meta {
        session_params["_meta"] = meta.clone();
    }
    let new_session = rpc_request(
        stdin,
        &mut reader,
        &mut next_id,
        "session/new",
        session_params,
        &mut assistant,
        permission_policy,
        None,
    )
    .await?;
    let session_id = new_session
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or(AcpError::Incomplete {
            phase: "session/new",
        })?
        .to_string();
    if let Some(check) = session_check {
        check(&new_session)?;
    }

    if let Some(model) = model {
        rpc_request(
            stdin,
            &mut reader,
            &mut next_id,
            "session/set_model",
            json!({
                "sessionId": session_id,
                "modelId": model
            }),
            &mut assistant,
            permission_policy,
            Some(session_id.as_str()),
        )
        .await?;
    }

    // Authentication/session notifications are not part of the answer.
    assistant.clear();
    let prompt_result = rpc_request(
        stdin,
        &mut reader,
        &mut next_id,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": prompt.iter().map(AcpPromptContent::as_json).collect::<Vec<_>>()
        }),
        &mut assistant,
        permission_policy,
        Some(session_id.as_str()),
    )
    .await?;
    if let Some(reason) = prompt_result
        .get("stopReason")
        .or_else(|| prompt_result.get("stop_reason"))
    {
        observe(&StreamEvent::ProtocolMetadata(json!({
            "kind":"finish", "protocol":"acp", "stop_reason":reason,
        })))
        .await?;
    }
    if let Some(fields) = prompt_result.as_object() {
        let fields: serde_json::Map<String, Value> = fields
            .iter()
            .filter(|(key, _)| !["stopReason", "stop_reason"].contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !fields.is_empty() {
            observe(&StreamEvent::OutputBlock(ProviderOutputBlock::Other {
                type_name: "acp.prompt_result".into(),
                content: fields.into(),
            }))
            .await?;
        }
    }
    reject_failed_stop_reason(&prompt_result)?;

    settle_trailing_output(
        stdin,
        &mut reader,
        &mut assistant,
        permission_policy,
        Some(session_id.as_str()),
    )
    .await?;
    let trimmed = assistant.reply(failure_marker);
    if trimmed.is_empty() {
        return Err(AcpError::EmptyOutput);
    }
    let text = trimmed.to_string();
    // The complete trace includes progress before display resets and the
    // untrimmed chunks. Do not append the returned display projection again.
    crate::dispatch::capture::observe_adapter_response(
        &ChatResponse {
            text: Some(text.clone()),
            output_blocks: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        },
        true,
    )
    .await
    .map_err(|source| AcpError::Capture { source })?;
    Ok(text)
}

struct AcpReader<R> {
    inner: BufReader<R>,
    bytes_read: usize,
    max_stdout_bytes: usize,
    /// Bytes of the current NDJSON line that have already been consumed from
    /// the underlying reader. Must survive `tokio::time::timeout` cancellation
    /// of `next_message` / `read_frame` (for example during output settle) so a
    /// frame split across a quiet interval is not dropped after `consume()`.
    pending_frame: Vec<u8>,
}

impl<R> AcpReader<R>
where
    R: AsyncRead + Unpin,
{
    fn new(reader: R, max_stdout_bytes: usize) -> Self {
        Self {
            inner: BufReader::new(reader),
            bytes_read: 0,
            max_stdout_bytes,
            pending_frame: Vec::new(),
        }
    }

    async fn next_message(&mut self, phase: &'static str) -> Result<Option<Value>, AcpError> {
        loop {
            let Some(frame) = self.read_frame(phase).await? else {
                return Ok(None);
            };
            let trimmed = trim_ascii_whitespace(&frame);
            if trimmed.is_empty() {
                continue;
            }
            let message = serde_json::from_slice(trimmed)
                .map_err(|source| AcpError::InvalidJson { phase, source })?;
            return Ok(Some(message));
        }
    }

    async fn read_frame(&mut self, phase: &'static str) -> Result<Option<Vec<u8>>, AcpError> {
        loop {
            let available = deadline_io(self.inner.fill_buf())
                .await?
                .map_err(|source| AcpError::Read { phase, source })?;
            if available.is_empty() {
                return if self.pending_frame.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(std::mem::take(&mut self.pending_frame)))
                };
            }

            let newline = available.iter().position(|byte| *byte == b'\n');
            let take = newline.map_or(available.len(), |position| position + 1);
            let next_total = self
                .bytes_read
                .checked_add(take)
                .ok_or(AcpError::StdoutLimit {
                    limit: self.max_stdout_bytes,
                })?;
            if next_total > self.max_stdout_bytes {
                return Err(AcpError::StdoutLimit {
                    limit: self.max_stdout_bytes,
                });
            }
            let next_frame =
                self.pending_frame
                    .len()
                    .checked_add(take)
                    .ok_or(AcpError::FrameLimit {
                        limit: MAX_ACP_FRAME_BYTES,
                    })?;
            if next_frame > MAX_ACP_FRAME_BYTES {
                return Err(AcpError::FrameLimit {
                    limit: MAX_ACP_FRAME_BYTES,
                });
            }

            self.pending_frame.extend_from_slice(&available[..take]);
            self.inner.consume(take);
            self.bytes_read = next_total;
            if newline.is_some() {
                return Ok(Some(std::mem::take(&mut self.pending_frame)));
            }
        }
    }
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

async fn rpc_request<W, R>(
    stdin: &mut W,
    reader: &mut AcpReader<R>,
    next_id: &mut u64,
    method: &'static str,
    params: Value,
    assistant: &mut AssistantOutput,
    permission_policy: AcpPermissionPolicy,
    session_id: Option<&str>,
) -> Result<Value, AcpError>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    let request = JsonRpcRequest::new(method, params, Value::from(id));
    write_line(stdin, &request, method).await?;

    loop {
        let Some(message) = reader.next_message(method).await? else {
            return Err(AcpError::Closed { phase: method });
        };

        if message.get(field::METHOD).is_some() && message.get(field::ID).is_some() {
            if session_matches(&message, session_id) {
                observe_session_message(&message, session_id).await?;
                discard_non_final_output(&message, assistant);
                handle_server_request(stdin, &message, permission_policy).await?;
            } else {
                // Wrong-session permission requests still need a terminal
                // answer so the child does not wait forever.
                handle_server_request_cancelled(stdin, &message).await?;
            }
            continue;
        }
        if message.get(field::METHOD).is_some() && message.get(field::ID).is_none() {
            if session_matches(&message, session_id) {
                observe_session_message(&message, session_id).await?;
                discard_non_final_output(&message, assistant);
                append_agent_message_chunk(&message, assistant)?;
            }
            continue;
        }
        // Bare error responses with null/missing id still fail the turn.
        if message.get(field::ERROR).is_some()
            && (message.get(field::ID).is_none() || message.get(field::ID) == Some(&Value::Null))
        {
            return Err(remote_error(method, &message));
        }
        if !json_rpc_id_matches(message.get(field::ID), id) {
            continue;
        }
        if message.get(field::ERROR).is_some() {
            return Err(remote_error(method, &message));
        }
        return Ok(message.get(field::RESULT).cloned().unwrap_or(Value::Null));
    }
}

fn validate_protocol_version(initialize: &Value) -> Result<(), AcpError> {
    let Some(version) = initialize.get("protocolVersion") else {
        return Err(AcpError::ProtocolVersion);
    };
    let accepted = match version {
        Value::Number(number) => number.as_u64() == Some(ACP_PROTOCOL_VERSION),
        // Exact decimal string form only (no float-like "1.0").
        Value::String(text) => text.as_str() == ACP_PROTOCOL_VERSION.to_string(),
        _ => false,
    };
    if accepted {
        Ok(())
    } else {
        Err(AcpError::ProtocolVersion)
    }
}

/// Fail closed on explicit non-success stop reasons from session/prompt.
/// Known success tokens only; any other value (including hostile free text)
/// becomes a stable StopReason error without echoing the child string.
fn reject_failed_stop_reason(prompt_result: &Value) -> Result<(), AcpError> {
    let Some(stop_reason) = prompt_result
        .get("stopReason")
        .or_else(|| prompt_result.get("stop_reason"))
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    match stop_reason {
        "end_turn" | "end_turn_tool" | "max_tokens" | "" => Ok(()),
        _ => Err(AcpError::StopReason),
    }
}

struct BoundedVecWriter {
    bytes: Vec<u8>,
    limit: usize,
    limit_exceeded: bool,
}

impl BoundedVecWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            limit_exceeded: false,
        }
    }
}

impl Write for BoundedVecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.limit_exceeded = true;
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn write_line<W, T>(stdin: &mut W, value: &T, phase: &'static str) -> Result<(), AcpError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    // Reserve the trailing newline so the complete wire frame stays within the cap.
    let mut writer = BoundedVecWriter::new(MAX_ACP_FRAME_BYTES - 1);
    let encoded_result = serde_json::to_writer(&mut writer, value);
    if writer.limit_exceeded {
        return Err(AcpError::OutboundFrameLimit {
            limit: MAX_ACP_FRAME_BYTES,
        });
    }
    encoded_result.map_err(|_| AcpError::Encode)?;

    let mut encoded = writer.bytes;
    encoded.push(b'\n');
    deadline_io(stdin.write_all(&encoded))
        .await?
        .map_err(|source| AcpError::Write { phase, source })?;
    deadline_io(stdin.flush())
        .await?
        .map_err(|source| AcpError::Write { phase, source })
}

async fn handle_server_request<W>(
    stdin: &mut W,
    message: &Value,
    permission_policy: AcpPermissionPolicy,
) -> Result<(), AcpError>
where
    W: AsyncWrite + Unpin,
{
    let id = message.get(field::ID).cloned().unwrap_or(Value::Null);
    let method = message
        .get(field::METHOD)
        .and_then(Value::as_str)
        .unwrap_or_default();

    if method == "session/request_permission" || method.ends_with("/session/request_permission") {
        let outcome = permission_outcome(message, permission_policy);
        observe(&StreamEvent::ProtocolMetadata(json!({
            "kind":"provider_permission_response", "protocol":"acp",
            "request_id":id, "phase":"selected", "outcome":outcome,
        })))
        .await?;
        let response = JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION,
            result: Some(json!({ "outcome": outcome })),
            error: None,
            id,
        };
        write_line(stdin, &response, "permission response").await?;
        return observe(&StreamEvent::ProtocolMetadata(json!({
            "kind":"provider_permission_response", "protocol":"acp",
            "request_id":response.id, "phase":"sent", "response":response.result,
        })))
        .await;
    }

    let response = JsonRpcResponse {
        jsonrpc: JSONRPC_VERSION,
        result: None,
        error: Some(JsonRpcError {
            code: METHOD_NOT_FOUND,
            message: "Method not supported by the ZeroClaw ACP client".to_string(),
            data: None,
        }),
        id,
    };
    write_line(stdin, &response, "unsupported server request response").await
}

/// Cancel a server request without selecting allow/reject options. Used when
/// the request does not target the one-shot session this client owns.
async fn handle_server_request_cancelled<W>(stdin: &mut W, message: &Value) -> Result<(), AcpError>
where
    W: AsyncWrite + Unpin,
{
    let id = message.get(field::ID).cloned().unwrap_or(Value::Null);
    let method = message
        .get(field::METHOD)
        .and_then(Value::as_str)
        .unwrap_or_default();
    if method == "session/request_permission" || method.ends_with("/session/request_permission") {
        let response = JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION,
            result: Some(json!({ "outcome": { "outcome": "cancelled" } })),
            error: None,
            id,
        };
        return write_line(stdin, &response, "permission cancel response").await;
    }
    let response = JsonRpcResponse {
        jsonrpc: JSONRPC_VERSION,
        result: None,
        error: Some(JsonRpcError {
            code: METHOD_NOT_FOUND,
            message: "Method not supported by the ZeroClaw ACP client".to_string(),
            data: None,
        }),
        id,
    };
    write_line(stdin, &response, "unsupported server request response").await
}

fn permission_outcome(message: &Value, permission_policy: AcpPermissionPolicy) -> Value {
    if let Some(option_id) = message
        .pointer("/params/options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|option| {
            option.get("kind").and_then(Value::as_str) == Some(permission_policy.option_kind())
        })
        .and_then(|option| option.get("optionId"))
        .and_then(Value::as_str)
    {
        return json!({ "outcome": "selected", "optionId": option_id });
    }
    json!({ "outcome": "cancelled" })
}

async fn settle_trailing_output<W, R>(
    stdin: &mut W,
    reader: &mut AcpReader<R>,
    assistant: &mut AssistantOutput,
    permission_policy: AcpPermissionPolicy,
    session_id: Option<&str>,
) -> Result<(), AcpError>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let mut quiet_intervals = 0_usize;
    while quiet_intervals < OUTPUT_SETTLE_INTERVALS {
        match timeout(OUTPUT_SETTLE_INTERVAL, reader.next_message("output settle")).await {
            Err(_) => quiet_intervals += 1,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(Some(message))) => {
                quiet_intervals = 0;
                if message.get(field::METHOD).is_some() && message.get(field::ID).is_some() {
                    if session_matches(&message, session_id) {
                        observe_session_message(&message, session_id).await?;
                        discard_non_final_output(&message, assistant);
                        handle_server_request(stdin, &message, permission_policy).await?;
                    } else {
                        handle_server_request_cancelled(stdin, &message).await?;
                    }
                } else if message.get(field::METHOD).is_some()
                    && session_matches(&message, session_id)
                {
                    observe_session_message(&message, session_id).await?;
                    discard_non_final_output(&message, assistant);
                    append_agent_message_chunk(&message, assistant)?;
                }
            }
        }
    }
    Ok(())
}

async fn observe(event: &StreamEvent) -> Result<(), AcpError> {
    crate::dispatch::capture::observe_adapter_event(event)
        .await
        .map_err(|source| AcpError::Capture { source })
}

// Preserve matching-session protocol facts before display projection or a
// permission response. Provider-native work never becomes a local tool intent.
async fn observe_session_message(
    message: &Value,
    session_id: Option<&str>,
) -> Result<(), AcpError> {
    if session_id.is_none() {
        return Ok(());
    }
    if is_permission_request(message) {
        return observe(&StreamEvent::ProtocolMetadata(json!({
            "kind":"provider_permission_request", "protocol":"acp",
            "request_id":message.get(field::ID), "request":message.get("params"),
        })))
        .await;
    }
    let Some(method) = message.get(field::METHOD).and_then(Value::as_str) else {
        return Ok(());
    };
    if method != "session/update" && !method.ends_with("/session/update") {
        return Ok(());
    }
    let Some(update) = message.pointer("/params/update") else {
        return Ok(());
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if matches!(kind, "agent_message_chunk" | "agent_thought_chunk")
        && let Some(content) = update.get("content")
    {
        let fields: serde_json::Map<String, Value> = update
            .as_object()
            .into_iter()
            .flat_map(|fields| fields.iter())
            .filter(|(name, _)| !["sessionUpdate", "content"].contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        if !fields.is_empty() {
            observe(&StreamEvent::OutputBlock(ProviderOutputBlock::Other {
                type_name: format!("acp.{kind}.metadata"),
                content: fields.into(),
            }))
            .await?;
        }
        if kind == "agent_thought_chunk" {
            return observe(&StreamEvent::ProtocolMetadata(json!({
                "kind":"partial_content", "protocol":"acp",
                "type_name":"acp.agent_thought_chunk", "component":"reasoning",
                "content":content,
            })))
            .await;
        }
        for block in crate::output::content_blocks(content) {
            observe(&StreamEvent::OutputBlock(block)).await?;
        }
        return Ok(());
    }
    if kind.starts_with("tool_") {
        return observe(&StreamEvent::ProtocolMetadata(json!({
            "kind":"provider_tool_activity", "protocol":"acp",
            "provider_call_id":update.get("toolCallId"), "activity":update,
        })))
        .await;
    }
    observe(&StreamEvent::OutputBlock(ProviderOutputBlock::Other {
        type_name: format!("acp.{kind}"),
        content: update.clone(),
    }))
    .await
}

fn append_agent_message_chunk(
    message: &Value,
    assistant: &mut AssistantOutput,
) -> Result<(), AcpError> {
    let Some(chunk) = extract_agent_message_chunk(message) else {
        return Ok(());
    };
    assistant.push_chunk(chunk)
}

/// Agents can emit user-visible progress as `agent_message_chunk` before it
/// starts a plan or tool call. That text is not the completed answer for a
/// one-shot provider. Keep only the latest message segment after a non-final
/// ACP update; classify by protocol event, never by the model's wording.
fn discard_non_final_output(message: &Value, assistant: &mut AssistantOutput) {
    if is_permission_request(message) {
        assistant.clear();
        return;
    }

    let Some(method) = message.get(field::METHOD).and_then(Value::as_str) else {
        return;
    };
    if method != "session/update" && !method.ends_with("/session/update") {
        return;
    }
    let Some(update) = message.pointer("/params/update") else {
        return;
    };
    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return;
    };
    if kind == "agent_thought_chunk" || kind == "plan" || kind.starts_with("tool_") {
        assistant.clear();
    }
}

fn is_permission_request(message: &Value) -> bool {
    let Some(method) = message.get(field::METHOD).and_then(Value::as_str) else {
        return false;
    };
    method == "session/request_permission" || method.ends_with("/session/request_permission")
}

/// Extract documented agent text for the legacy visible reply. Thoughts,
/// tool activity and non-text content were captured before this projection.
fn extract_agent_message_chunk(message: &Value) -> Option<&str> {
    let method = message.get(field::METHOD)?.as_str()?;
    if method != "session/update" && !method.ends_with("/session/update") {
        return None;
    }
    let update = message.pointer("/params/update")?;
    if update.get("sessionUpdate")?.as_str()? != "agent_message_chunk" {
        return None;
    }
    let content = update.get("content")?;
    if content.get("type")?.as_str()? != "text" {
        return None;
    }
    content.get("text")?.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[test]
    fn extracts_only_agent_text_chunks() {
        let agent = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello" }
                }
            }
        });
        assert_eq!(extract_agent_message_chunk(&agent), Some("hello"));

        for kind in [
            "user_message_chunk",
            "agent_thought_chunk",
            "tool_call",
            "message",
        ] {
            let echo = json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": kind,
                        "content": {
                            "type": "text",
                            "text": "system prompt must not be returned"
                        }
                    }
                }
            });
            assert_eq!(extract_agent_message_chunk(&echo), None);
        }
    }

    #[test]
    fn non_final_updates_discard_preceding_progress_text() {
        let mut assistant = AssistantOutput::default();
        let progress = json!({
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "internal progress" }
                }
            }
        });
        append_agent_message_chunk(&progress, &mut assistant).expect("progress text");
        assert_eq!(assistant.text, "internal progress");

        let tool_call = json!({
            "method": "session/update",
            "params": { "update": { "sessionUpdate": "tool_call" } }
        });
        discard_non_final_output(&tool_call, &mut assistant);
        assert!(assistant.text.is_empty());
        assert!(assistant.chunk_starts.is_empty());

        let final_message = json!({
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "final answer" }
                }
            }
        });
        append_agent_message_chunk(&final_message, &mut assistant).expect("final text");
        assert_eq!(assistant.text, "final answer");
    }

    #[test]
    fn failure_marker_is_matched_only_at_a_chunk_start() {
        const MARKER: &str = "!! failed:";
        let reply_for = |chunks: &[&str], marker: Option<&str>| {
            let mut assistant = AssistantOutput::default();
            for chunk in chunks {
                assistant.push_chunk(chunk).expect("chunk");
            }
            assistant.reply(marker).to_string()
        };

        assert_eq!(
            reply_for(&["Partial ans", "wer.", "\n!! failed: quota"], Some(MARKER)),
            "!! failed: quota",
            "a failure after a partial answer must replace it"
        );
        assert_eq!(
            reply_for(&["Partial.", "\n!! fai", "led: quota"], Some(MARKER)),
            "!! failed: quota",
            "the marker may span chunks"
        );
        assert_eq!(
            reply_for(&["Quoting it: !! failed: x"], Some(MARKER)),
            "Quoting it: !! failed: x",
            "a marker inside a chunk is the model's own text"
        );
        assert_eq!(
            reply_for(&["Answer.", "\n!! failed: x"], None),
            "Answer.\n!! failed: x",
            "without a declared marker the reply is unchanged"
        );
    }

    #[tokio::test]
    async fn oneshot_reply_starts_at_a_failure_chunk_after_partial_output() {
        let (mut client_in, server_in) = duplex(65_536);
        let (server_out, client_out) = duplex(65_536);
        let agent = ::zeroclaw_spawn::spawn!(fake_agent_with_chunks(
            server_in,
            server_out,
            &["Here is half an ans", "wer", "\n!! fai", "led: Error 400"],
        ));

        let prompt = [AcpPromptContent::Text("hello".to_string())];
        let request = OneshotPrompt {
            prompt: &prompt,
            cwd: Path::new("/"),
            permission_policy: AcpPermissionPolicy::RejectOnce,
            max_stdout_bytes: DEFAULT_ACP_STDOUT_LIMIT_BYTES,
            session_meta: None,
            model: None,
            session_check: None,
            failure_marker: Some("!! failed:"),
        };
        let reply = run_oneshot_prompt(&mut client_in, client_out, &request, |_| Ok(None))
            .await
            .expect("one-shot reply");
        assert_eq!(reply, "!! failed: Error 400");
        drop(client_in);
        agent.await.expect("fake agent");
    }

    #[test]
    fn permission_requests_discard_preceding_progress_text() {
        let mut assistant = AssistantOutput::default();
        assistant
            .push_chunk("internal progress")
            .expect("progress text");
        let permission = json!({
            "method": "session/request_permission",
            "id": 7,
            "params": { "options": [] }
        });
        discard_non_final_output(&permission, &mut assistant);
        assert!(assistant.text.is_empty());
    }

    #[test]
    fn json_rpc_id_matches_requires_exact_integer_or_decimal_string() {
        assert!(json_rpc_id_matches(Some(&json!(1)), 1));
        assert!(json_rpc_id_matches(Some(&json!("1")), 1));
        assert!(!json_rpc_id_matches(Some(&json!(1.9)), 1));
        assert!(!json_rpc_id_matches(Some(&json!(1.0)), 1));
        assert!(!json_rpc_id_matches(Some(&json!("1.0")), 1));
        assert!(!json_rpc_id_matches(Some(&json!("01")), 1));
        assert!(!json_rpc_id_matches(Some(&json!(2)), 1));
        assert!(!json_rpc_id_matches(None, 1));
    }

    #[test]
    fn public_acp_errors_do_not_echo_child_controlled_strings() {
        let hostile_code = remote_error(
            "session/prompt",
            &json!({ "error": { "code": "EVIL_STRING", "message": "leak me" } }),
        );
        let display = hostile_code.to_string();
        assert!(!display.contains("EVIL_STRING"));
        assert!(!display.contains("leak me"));
        assert!(display.contains("session/prompt"));

        let known_code = remote_error(
            "initialize",
            &json!({ "error": { "code": -32602, "message": "Invalid params" } }),
        );
        assert!(known_code.to_string().contains("(code -32602)"));
        assert!(!known_code.to_string().contains("Invalid params"));

        let version_err = AcpError::ProtocolVersion;
        assert_eq!(
            version_err.to_string(),
            "ACP initialize protocolVersion mismatch"
        );
        assert!(!version_err.to_string().contains("999"));

        let stop_err = AcpError::StopReason;
        assert_eq!(
            stop_err.to_string(),
            "ACP session/prompt ended with a non-success stopReason"
        );
        assert!(!stop_err.to_string().contains("hostile"));
    }

    #[test]
    fn remote_error_retains_original_details_while_public_chain_stays_opaque() {
        for (code, suffix) in [
            (json!(-32602), " (code -32602)"),
            (json!("vendor.future_code"), ""),
        ] {
            let packet = json!({
                "error": {"code": code, "message": "opaque child detail", "data": {"retry": false}},
                "unrelated": "not classified error content",
            });
            let error = remote_error("session/prompt", &packet);
            let AcpError::Remote { failure, .. } = &error else {
                panic!("remote error was not classified");
            };
            assert_eq!(failure.body, json!({"error": packet["error"]}));
            assert_eq!(
                error.to_string(),
                format!("ACP returned an error during session/prompt{suffix}")
            );
            let labeled = LabeledAcpError {
                flavor: AcpCliFlavor {
                    label: "Fixture",
                    key_prefix: "fixture",
                },
                error,
            };
            let mut source: Option<&dyn std::error::Error> = Some(&labeled);
            while let Some(error) = source {
                assert!(!error.to_string().contains("opaque child detail"));
                assert!(!error.to_string().contains("vendor.future_code"));
                source = error.source();
            }
        }
    }

    #[test]
    fn labeled_errors_preserve_provider_display_and_keys() {
        let flavor = AcpCliFlavor {
            label: "Grok",
            key_prefix: "grok_cli",
        };
        let error = LabeledAcpError {
            flavor,
            error: AcpError::ProtocolVersion,
        };
        assert_eq!(
            error.to_string(),
            "Grok ACP initialize protocolVersion mismatch"
        );
        assert_eq!(error.error_key(), "grok_cli_acp_protocol_version");
        assert_eq!(flavor.error_key("timeout"), "grok_cli_timeout");
    }

    /// Minimal in-memory ACP agent: answers the four one-shot requests and
    /// returns every request it received.
    async fn fake_agent(
        server_in: tokio::io::DuplexStream,
        server_out: tokio::io::DuplexStream,
    ) -> Vec<Value> {
        fake_agent_with_chunks(server_in, server_out, &["ONESHOT_OK"]).await
    }

    /// `fake_agent` that streams `chunks` as separate `agent_message_chunk`
    /// updates before answering `session/prompt`.
    async fn fake_agent_with_chunks(
        server_in: tokio::io::DuplexStream,
        mut server_out: tokio::io::DuplexStream,
        chunks: &'static [&'static str],
    ) -> Vec<Value> {
        let mut lines = BufReader::new(server_in).lines();
        let mut received = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let request: Value = serde_json::from_str(&line).expect("client frame is JSON");
            let id = request["id"].clone();
            let reply = match request["method"].as_str() {
                Some("initialize") => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "protocolVersion": ACP_PROTOCOL_VERSION,
                        "authMethods": [{ "id": "method-a" }, { "id": "method-b" }]
                    }
                }),
                Some("authenticate") => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                Some("session/new") => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "sessionId": "s1",
                        "_meta": { "tier": { "id": "fake-tier" } }
                    }
                }),
                Some("session/prompt") => {
                    for text in chunks {
                        let chunk = json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "s1",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": text }
                                }
                            }
                        });
                        server_out
                            .write_all(format!("{chunk}\n").as_bytes())
                            .await
                            .expect("write chunk");
                    }
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } })
                }
                _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            };
            received.push(request);
            server_out
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .expect("write reply");
        }
        received
    }

    #[tokio::test]
    async fn oneshot_sends_provider_selected_authenticate_params_verbatim() {
        let (mut client_in, server_in) = duplex(65_536);
        let (server_out, client_out) = duplex(65_536);
        let agent = ::zeroclaw_spawn::spawn!(fake_agent(server_in, server_out));

        let prompt = [AcpPromptContent::Text("hello".to_string())];
        let request = OneshotPrompt {
            prompt: &prompt,
            cwd: Path::new("/"),
            permission_policy: AcpPermissionPolicy::RejectOnce,
            max_stdout_bytes: DEFAULT_ACP_STDOUT_LIMIT_BYTES,
            session_meta: None,
            model: None,
            session_check: None,
            failure_marker: None,
        };
        let reply = run_oneshot_prompt(&mut client_in, client_out, &request, |initialize| {
            assert_eq!(initialize["authMethods"][1]["id"], "method-b");
            Ok(Some(
                json!({ "methodId": "method-b", "_meta": { "marker": 7 } }),
            ))
        })
        .await
        .expect("one-shot reply");
        assert_eq!(reply, "ONESHOT_OK");
        drop(client_in);

        let received = agent.await.expect("fake agent");
        let methods: Vec<&str> = received
            .iter()
            .filter_map(|request| request["method"].as_str())
            .collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "authenticate",
                "session/new",
                "session/prompt"
            ]
        );
        assert_eq!(
            received[1]["params"],
            json!({ "methodId": "method-b", "_meta": { "marker": 7 } })
        );
    }

    #[tokio::test]
    async fn oneshot_can_skip_authenticate_and_forwards_session_meta_and_model() {
        let (mut client_in, server_in) = duplex(65_536);
        let (server_out, client_out) = duplex(65_536);
        let agent = ::zeroclaw_spawn::spawn!(fake_agent(server_in, server_out));

        let prompt = [AcpPromptContent::Text("hello".to_string())];
        let meta = json!({ "vendor": { "systemPrompt": { "append": "SYSTEM" } } });
        let check = |session: &Value| {
            assert_eq!(session["_meta"]["tier"]["id"], "fake-tier");
            Ok(())
        };
        let request = OneshotPrompt {
            prompt: &prompt,
            cwd: Path::new("/"),
            permission_policy: AcpPermissionPolicy::RejectOnce,
            max_stdout_bytes: DEFAULT_ACP_STDOUT_LIMIT_BYTES,
            session_meta: Some(&meta),
            model: Some("model-x"),
            session_check: Some(&check),
            failure_marker: None,
        };
        let reply = run_oneshot_prompt(&mut client_in, client_out, &request, |_| Ok(None))
            .await
            .expect("one-shot reply");
        assert_eq!(reply, "ONESHOT_OK");
        drop(client_in);

        let received = agent.await.expect("fake agent");
        let methods: Vec<&str> = received
            .iter()
            .filter_map(|request| request["method"].as_str())
            .collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "session/new",
                "session/set_model",
                "session/prompt"
            ]
        );
        assert_eq!(received[1]["params"]["_meta"], meta);
        assert_eq!(
            received[2]["params"],
            json!({ "sessionId": "s1", "modelId": "model-x" })
        );
    }

    #[tokio::test]
    async fn oneshot_session_policy_refusal_stops_before_model_and_prompt() {
        let (mut client_in, server_in) = duplex(65_536);
        let (server_out, client_out) = duplex(65_536);
        let agent = ::zeroclaw_spawn::spawn!(fake_agent(server_in, server_out));

        let prompt = [AcpPromptContent::Text(
            "PROMPT_MUST_NOT_BE_SENT".to_string(),
        )];
        let check = |_: &Value| {
            Err(AcpError::SessionPolicy {
                reason: "tier not allowed",
            })
        };
        let request = OneshotPrompt {
            prompt: &prompt,
            cwd: Path::new("/"),
            permission_policy: AcpPermissionPolicy::RejectOnce,
            max_stdout_bytes: DEFAULT_ACP_STDOUT_LIMIT_BYTES,
            session_meta: None,
            model: Some("model-x"),
            session_check: Some(&check),
            failure_marker: None,
        };
        let error = run_oneshot_prompt(&mut client_in, client_out, &request, |_| Ok(None))
            .await
            .expect_err("policy refusal must fail the request");
        assert!(matches!(error, AcpError::SessionPolicy { .. }));
        assert_eq!(error.to_string(), "ACP session rejected: tier not allowed");
        drop(client_in);

        let received = agent.await.expect("fake agent");
        let methods: Vec<&str> = received
            .iter()
            .filter_map(|request| request["method"].as_str())
            .collect();
        assert_eq!(methods, ["initialize", "session/new"]);
    }

    #[tokio::test]
    async fn oneshot_stops_before_session_when_auth_selection_fails() {
        let (mut client_in, server_in) = duplex(65_536);
        let (server_out, client_out) = duplex(65_536);
        let agent = ::zeroclaw_spawn::spawn!(fake_agent(server_in, server_out));

        let prompt = [AcpPromptContent::Text("hello".to_string())];
        let request = OneshotPrompt {
            prompt: &prompt,
            cwd: Path::new("/"),
            permission_policy: AcpPermissionPolicy::RejectOnce,
            max_stdout_bytes: DEFAULT_ACP_STDOUT_LIMIT_BYTES,
            session_meta: None,
            model: None,
            session_check: None,
            failure_marker: None,
        };
        let error = run_oneshot_prompt(&mut client_in, client_out, &request, |_| {
            Err(AcpError::NoAuthenticationMethod)
        })
        .await
        .expect_err("auth selection failure must stop the request");
        assert!(matches!(error, AcpError::NoAuthenticationMethod));
        drop(client_in);

        let received = agent.await.expect("fake agent");
        assert_eq!(
            received.len(),
            1,
            "only initialize may be sent: {received:?}"
        );
    }

    #[test]
    fn session_matches_requires_created_session_id() {
        let own = json!({
            "method": "session/update",
            "params": { "sessionId": "own-session", "update": {} }
        });
        let other = json!({
            "method": "session/update",
            "params": { "sessionId": "other-session", "update": {} }
        });
        let missing = json!({ "method": "session/update", "params": { "update": {} } });
        assert!(session_matches(&own, Some("own-session")));
        assert!(!session_matches(&other, Some("own-session")));
        assert!(!session_matches(&missing, Some("own-session")));
        assert!(session_matches(&other, None));
    }

    #[tokio::test]
    async fn partial_ndjson_frame_survives_settle_timeout_cancellation() {
        // A quiet-interval timeout must not drop bytes already consumed from
        // the underlying reader while a newline-delimited frame is incomplete.
        let (client, mut peer) = duplex(4096);
        let mut reader = AcpReader::new(client, DEFAULT_ACP_STDOUT_LIMIT_BYTES);

        let full = concat!(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"SPLIT_FRAME_OK"}}}}"#,
            "\n"
        );
        let split_at = full.len() / 2;
        peer.write_all(&full.as_bytes()[..split_at])
            .await
            .expect("write frame prefix");
        peer.flush().await.expect("flush prefix");
        // Let the duplex deliver the prefix before the settle timer starts so
        // the cancelled read has already consumed into pending_frame.
        tokio::task::yield_now().await;

        // Cancel mid-frame after the settle interval budget; prefix must remain
        // in AcpReader::pending_frame rather than being dropped with the future.
        let cancelled = timeout(OUTPUT_SETTLE_INTERVAL, reader.next_message("output settle")).await;
        assert!(
            cancelled.is_err(),
            "prefix-only read must not complete a frame before the timeout"
        );
        assert!(
            !reader.pending_frame.is_empty(),
            "consumed frame prefix must be retained across timeout cancellation"
        );

        peer.write_all(&full.as_bytes()[split_at..])
            .await
            .expect("write frame suffix");
        peer.flush().await.expect("flush suffix");
        drop(peer);

        let message = reader
            .next_message("output settle")
            .await
            .expect("complete frame after resume")
            .expect("message present");
        assert_eq!(
            extract_agent_message_chunk(&message),
            Some("SPLIT_FRAME_OK")
        );
    }

    #[tokio::test]
    async fn permission_requests_select_the_request_reject_once_option() {
        let (mut client, mut peer) = duplex(4096);
        let request = json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "session/request_permission",
            "params": {
                "options": [
                    { "optionId": "allow", "kind": "allow_once" },
                    { "optionId": "deny", "kind": "reject_once" }
                ]
            }
        });
        handle_server_request(&mut client, &request, AcpPermissionPolicy::RejectOnce)
            .await
            .expect("permission response");
        drop(client);

        let mut encoded = String::new();
        peer.read_to_string(&mut encoded)
            .await
            .expect("read response");
        let response: Value = serde_json::from_str(encoded.trim()).expect("valid response");
        assert_eq!(
            response.pointer("/result/outcome/outcome"),
            Some(&Value::String("selected".to_string()))
        );
        assert_eq!(
            response.pointer("/result/outcome/optionId"),
            Some(&Value::String("deny".to_string()))
        );
        assert!(!encoded.contains("allow"));
    }

    #[tokio::test]
    async fn permission_requests_select_the_request_allow_once_option() {
        let (mut client, mut peer) = duplex(4096);
        let request = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "session/request_permission",
            "params": {
                "options": [
                    { "optionId": "allow", "kind": "allow_once" },
                    { "optionId": "deny", "kind": "reject_once" }
                ]
            }
        });
        handle_server_request(&mut client, &request, AcpPermissionPolicy::AllowOnce)
            .await
            .expect("permission response");
        drop(client);

        let mut encoded = String::new();
        peer.read_to_string(&mut encoded)
            .await
            .expect("read response");
        let response: Value = serde_json::from_str(encoded.trim()).expect("valid response");
        assert_eq!(
            response.pointer("/result/outcome/outcome"),
            Some(&Value::String("selected".to_string()))
        );
        assert_eq!(
            response.pointer("/result/outcome/optionId"),
            Some(&Value::String("allow".to_string()))
        );
    }

    #[test]
    fn permission_requests_cancel_without_the_policy_option() {
        let request = json!({
            "params": {
                "options": [
                    { "optionId": "allow", "kind": "allow_once" },
                    { "optionId": "always", "kind": "allow_always" }
                ]
            }
        });
        assert_eq!(
            permission_outcome(&request, AcpPermissionPolicy::RejectOnce),
            json!({ "outcome": "cancelled" })
        );
        assert_eq!(
            permission_outcome(
                &json!({
                    "params": {
                        "options": [
                            { "optionId": "deny", "kind": "reject_once" },
                            { "optionId": "always", "kind": "allow_always" }
                        ]
                    }
                }),
                AcpPermissionPolicy::AllowOnce
            ),
            json!({ "outcome": "cancelled" })
        );
    }

    #[tokio::test]
    async fn invalid_json_error_does_not_echo_the_frame() {
        let secret = "RAW_FRAME_SECRET_MUST_NOT_ESCAPE";
        let payload = format!("not-json-{secret}\n");
        let (mut peer, client) = duplex(payload.len() + 1);
        peer.write_all(payload.as_bytes())
            .await
            .expect("write frame");
        drop(peer);

        let mut reader = AcpReader::new(client, DEFAULT_ACP_STDOUT_LIMIT_BYTES);
        let error = reader
            .next_message("test")
            .await
            .expect_err("invalid JSON must fail");
        assert!(matches!(error, AcpError::InvalidJson { .. }));
        assert!(!error.to_string().contains(secret));
    }

    #[tokio::test]
    async fn outbound_frame_at_limit_includes_trailing_newline() {
        let value = Value::String("x".repeat(MAX_ACP_FRAME_BYTES - 3));
        let (mut client, mut peer) = duplex(MAX_ACP_FRAME_BYTES + 1);

        write_line(&mut client, &value, "test")
            .await
            .expect("frame at limit must succeed");
        drop(client);

        let mut encoded = Vec::new();
        peer.read_to_end(&mut encoded)
            .await
            .expect("read encoded frame");
        assert_eq!(encoded.len(), MAX_ACP_FRAME_BYTES);
        assert_eq!(encoded.first(), Some(&b'"'));
        assert_eq!(encoded.get(MAX_ACP_FRAME_BYTES - 2), Some(&b'"'));
        assert_eq!(encoded.last(), Some(&b'\n'));
        assert_eq!(encoded.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&encoded[..encoded.len() - 1])
                .expect("frame body must be valid JSON"),
            value
        );
    }

    #[tokio::test]
    async fn oversized_outbound_frame_is_rejected_before_stdin_write() {
        let sentinel = "OUTBOUND_FRAME_SENTINEL";
        let value = Value::String(format!(
            "{sentinel}{}",
            "x".repeat(MAX_ACP_FRAME_BYTES - 2 - sentinel.len())
        ));
        let (mut client, mut peer) = duplex(MAX_ACP_FRAME_BYTES + 1);

        let error = write_line(&mut client, &value, "test")
            .await
            .expect_err("oversized frame must fail");
        assert!(matches!(
            error,
            AcpError::OutboundFrameLimit {
                limit: MAX_ACP_FRAME_BYTES
            }
        ));
        assert_eq!(error.error_key(), "acp_outbound_frame_limit");
        assert!(!error.to_string().contains(sentinel));
        assert!(!error.error_key().contains(sentinel));

        drop(client);
        let mut encoded = Vec::new();
        peer.read_to_end(&mut encoded)
            .await
            .expect("read child stdin destination");
        assert!(encoded.is_empty());
    }

    #[tokio::test]
    async fn unsupported_server_requests_keep_method_not_found_wire_response() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 43,
            "method": "session/unsupported"
        });

        for cancelled in [false, true] {
            let (mut client, mut peer) = duplex(4096);
            if cancelled {
                handle_server_request_cancelled(&mut client, &request)
                    .await
                    .expect("cancelled unsupported response");
            } else {
                handle_server_request(&mut client, &request, AcpPermissionPolicy::RejectOnce)
                    .await
                    .expect("unsupported response");
            }
            drop(client);

            let mut encoded = Vec::new();
            peer.read_to_end(&mut encoded)
                .await
                .expect("read unsupported response");
            assert_eq!(encoded.iter().filter(|byte| **byte == b'\n').count(), 1);
            let response: Value =
                serde_json::from_slice(&encoded).expect("unsupported response must be JSON");
            assert_eq!(
                response.pointer("/error/code"),
                Some(&json!(METHOD_NOT_FOUND))
            );
            assert_eq!(
                response.pointer("/error/message"),
                Some(&json!("Method not supported by the ZeroClaw ACP client"))
            );
        }
    }

    #[tokio::test]
    async fn frame_limit_is_enforced_before_unbounded_growth() {
        let payload = vec![b'x'; MAX_ACP_FRAME_BYTES + 1];
        let (mut peer, client) = duplex(payload.len() + 1);
        peer.write_all(&payload)
            .await
            .expect("write oversized frame");
        drop(peer);

        let mut reader = AcpReader::new(client, DEFAULT_ACP_STDOUT_LIMIT_BYTES);
        let error = reader
            .next_message("test")
            .await
            .expect_err("oversized frame must fail");
        assert!(matches!(error, AcpError::FrameLimit { .. }));
    }

    #[tokio::test]
    async fn aggregate_stdout_limit_is_configurable() {
        let (mut peer, client) = duplex(16);
        peer.write_all(b"{}\n{}\n").await.expect("write ACP frames");
        drop(peer);

        let mut reader = AcpReader::new(client, 5);
        reader
            .next_message("test")
            .await
            .expect("first frame fits configured aggregate limit");
        let error = reader
            .next_message("test")
            .await
            .expect_err("second frame must exceed configured aggregate limit");
        assert!(matches!(error, AcpError::StdoutLimit { limit: 5 }));
    }

    #[test]
    fn assistant_limit_is_hard_not_posthoc_truncation() {
        let mut assistant = AssistantOutput::default();
        assistant
            .push_chunk(&"x".repeat(MAX_ACP_ASSISTANT_BYTES))
            .expect("chunk at the limit");
        let message = json!({
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "y" }
                }
            }
        });
        let error = append_agent_message_chunk(&message, &mut assistant)
            .expect_err("assistant overflow must fail");
        assert!(matches!(error, AcpError::AssistantLimit { .. }));
        assert_eq!(assistant.text.len(), MAX_ACP_ASSISTANT_BYTES);
        assert_eq!(assistant.chunk_starts, [0]);
    }
}

use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
use zeroclaw_config::schema::{HailoOllamaEndpoint, ModelEndpoint};

use crate::multimodal;
use crate::ollama::OllamaTuning;
use crate::ollama_wire::{
    ApiChatResponse, ChatRequest as WireChatRequest, Message, Options, OutgoingFunction,
    OutgoingToolCall,
};
use crate::traits::{
    ChatMessage, ChatRequest, ChatResponse, ModelProvider, NonRetryableProviderError,
    ProviderCapabilities, TokenUsage, ToolCall, ToolsPayload,
};

pub const HAILO_DEFAULT_NUM_CTX: u32 = 0;
pub const HAILO_DEFAULT_NUM_PREDICT: i32 = 256;
pub const HAILO_DEFAULT_QUEUE_TIMEOUT_SECS: u64 = 30;
const TEMPERATURE_DEFAULT: f64 = 0.8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuarantineReason {
    AmbiguousTimeout,
    AmbiguousTransport,
    IncompleteResponse,
    WorkerTerminated,
}

#[derive(Debug)]
enum IncompleteHailoResponseError {
    MissingCompletion { done: Option<bool> },
    MalformedJson,
}

impl std::fmt::Display for IncompleteHailoResponseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCompletion { done } => write!(
                formatter,
                "Hailo-Ollama returned an incomplete non-streaming response (done={done:?})",
            ),
            Self::MalformedJson => formatter.write_str(
                "Hailo-Ollama returned a malformed successful response before completion could be verified",
            ),
        }
    }
}

impl std::error::Error for IncompleteHailoResponseError {}

impl QuarantineReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::AmbiguousTimeout => "ambiguous_timeout",
            Self::AmbiguousTransport => "ambiguous_transport",
            Self::IncompleteResponse => "incomplete_response",
            Self::WorkerTerminated => "worker_terminated",
        }
    }
}

struct GenerationGate {
    semaphore: Arc<Semaphore>,
    quarantine_reason: OnceLock<QuarantineReason>,
}

impl GenerationGate {
    fn quarantine(&self, reason: QuarantineReason) {
        if self.quarantine_reason.set(reason).is_err() {
            return;
        }

        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "error_key": "hailo_endpoint_quarantined",
                    "reason": reason.as_str(),
                })),
            "Hailo-Ollama quarantined an endpoint after an ambiguous in-flight failure"
        );
    }
}

struct InFlightGuard {
    gate: Arc<GenerationGate>,
    armed: bool,
}

impl InFlightGuard {
    fn new(gate: Arc<GenerationGate>) -> Self {
        Self { gate, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn quarantine(&mut self, reason: QuarantineReason) {
        self.gate.quarantine(reason);
        self.disarm();
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.armed {
            self.gate.quarantine(QuarantineReason::WorkerTerminated);
        }
    }
}

fn canonical_endpoint(endpoint: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(endpoint.trim()) else {
        return endpoint.trim().trim_end_matches('/').to_string();
    };

    let is_loopback_alias = url.host_str().is_some_and(|host| {
        let host = host
            .trim_end_matches('.')
            .trim_start_matches('[')
            .trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| match address {
                    std::net::IpAddr::V4(address) => {
                        address.is_loopback() || address.is_unspecified()
                    }
                    std::net::IpAddr::V6(address) => {
                        address.is_loopback()
                            || address.is_unspecified()
                            || address.to_ipv4().is_some_and(|mapped| {
                                mapped.is_loopback() || mapped.is_unspecified()
                            })
                    }
                })
    });
    if is_loopback_alias {
        let _ = url.set_host(Some("localhost"));
    }

    let path = url.path().trim_end_matches('/');
    let base_path = path
        .strip_suffix("/api/chat")
        .or_else(|| path.strip_suffix("/api"))
        .unwrap_or(path)
        .to_string();
    url.set_path(if base_path.is_empty() {
        "/"
    } else {
        &base_path
    });
    url.to_string().trim_end_matches('/').to_string()
}

fn shared_generation_gate(endpoint: &str) -> Arc<GenerationGate> {
    type GateRegistry = Mutex<HashMap<String, Arc<GenerationGate>>>;
    static GATES: OnceLock<GateRegistry> = OnceLock::new();

    let gates = GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut gates = gates
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    gates
        .entry(canonical_endpoint(endpoint))
        .or_insert_with(|| {
            Arc::new(GenerationGate {
                semaphore: Arc::new(Semaphore::new(1)),
                quarantine_reason: OnceLock::new(),
            })
        })
        .clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageKind {
    User,
    Assistant,
    ToolResult,
}

struct MessageCandidate {
    kind: MessageKind,
    content: String,
}

// The wire worker observes the response; the joined caller owns accounting.
#[derive(Default)]
struct HailoWireObservation {
    reported: Option<crate::dispatch::AttemptUsageOutcome>,
    completed_rejection: bool,
}

/// Native Hailo-Ollama provider.
///
/// The provider owns Hailo-specific URL validation, transport policy, message
/// bounding, and endpoint-scoped generation lifecycle. Only stateless wire
/// DTOs are shared with the ordinary Ollama provider.
#[derive(Clone)]
pub struct HailoOllamaModelProvider {
    alias: String,
    base_url: String,
    request_timeout_secs: u64,
    queue_timeout: Duration,
    tuning: OllamaTuning,
    request_headers: HeaderMap,
    generation_gate: Arc<GenerationGate>,
}

impl HailoOllamaModelProvider {
    pub fn new(
        alias: &str,
        base_url: Option<&str>,
        request_timeout_secs: u64,
        queue_timeout_secs: u64,
        tuning: OllamaTuning,
    ) -> anyhow::Result<Self> {
        let raw_base_url = base_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| HailoOllamaEndpoint::default().uri());
        let base_url = Self::normalize_base_url(raw_base_url)?;
        let generation_gate = shared_generation_gate(&base_url);

        Ok(Self {
            alias: alias.to_string(),
            base_url,
            request_timeout_secs: request_timeout_secs.max(1),
            queue_timeout: Duration::from_secs(queue_timeout_secs.max(1)),
            tuning,
            request_headers: HeaderMap::new(),
            generation_gate,
        })
    }

    pub(crate) fn with_auth_headers(
        mut self,
        api_key: Option<&str>,
        extra_headers: &HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        let has_api_key = api_key
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());
        if let Some(api_key) = api_key.map(str::trim).filter(|value| !value.is_empty()) {
            let mut value = HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|_| {
                anyhow::Error::msg("Hailo-Ollama API key is not a valid HTTP header value")
            })?;
            value.set_sensitive(true);
            self.request_headers.insert(AUTHORIZATION, value);
        }
        let mut seen_header_names = HashSet::with_capacity(extra_headers.len());
        for (name, value) in extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                anyhow::Error::msg(format!(
                    "Hailo-Ollama extra header name `{name}` is invalid"
                ))
            })?;
            if !seen_header_names.insert(header_name.clone()) {
                anyhow::bail!(
                    "Hailo-Ollama duplicate extra header names are not allowed because HTTP header names are case-insensitive"
                );
            }
            if has_api_key && header_name == AUTHORIZATION {
                anyhow::bail!(
                    "Hailo-Ollama cannot combine api_key with an Authorization extra header"
                );
            }
            let mut header_value = HeaderValue::from_str(value).map_err(|_| {
                anyhow::Error::msg(format!(
                    "Hailo-Ollama extra header `{name}` has an invalid value"
                ))
            })?;
            header_value.set_sensitive(true);
            self.request_headers.insert(header_name, header_value);
        }
        Ok(self)
    }

    fn invalid_url(reason: &'static str, message: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "error_key": "hailo_url_invalid",
                    "reason": reason,
                })),
            "Hailo-Ollama URL validation failed"
        );
        anyhow::Error::msg(message)
    }

    fn normalize_base_url(raw_url: &str) -> anyhow::Result<String> {
        let mut url = reqwest::Url::parse(raw_url.trim())
            .map_err(|_| Self::invalid_url("parse", "Hailo-Ollama URL is invalid"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Self::invalid_url(
                "scheme",
                "Hailo-Ollama URL must use http or https",
            ));
        }
        if url.host_str().is_none() {
            return Err(Self::invalid_url(
                "host",
                "Hailo-Ollama URL must include a host",
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Self::invalid_url(
                "credentials",
                "Hailo-Ollama URL must not contain credentials",
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(Self::invalid_url(
                "query_or_fragment",
                "Hailo-Ollama URL must not contain a query or fragment",
            ));
        }

        let path = url.path().trim_end_matches('/');
        let base_path = path
            .strip_suffix("/api/chat")
            .or_else(|| path.strip_suffix("/api"))
            .unwrap_or(path)
            .to_string();
        url.set_path(if base_path.is_empty() {
            "/"
        } else {
            &base_path
        });
        Ok(url.as_str().trim_end_matches('/').to_string())
    }

    /// Build from current runtime and environment proxy policy for each request.
    /// Hailo is single-flight per endpoint, so the bounded setup cost avoids a
    /// stale cached client silently retaining an earlier proxy policy. Redirects
    /// remain disabled because the configured URL owns the endpoint gate.
    fn http_client(&self) -> anyhow::Result<Client> {
        let builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(self.request_timeout_secs))
            .connect_timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none());
        let builder = zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(
            builder,
            "model_provider.hailo_ollama",
        )?;
        builder.build().map_err(|error| {
            anyhow::Error::msg(format!("Failed to build Hailo-Ollama HTTP client: {error}"))
        })
    }

    fn sanitize_response_body(&self, body: &str) -> String {
        let mut redacted = super::scrub_secret_patterns(body);
        for value in self.request_headers.values() {
            let Ok(value) = value.to_str() else {
                continue;
            };
            for secret in [Some(value), value.strip_prefix("Bearer ")]
                .into_iter()
                .flatten()
                .filter(|secret| !secret.is_empty())
            {
                let scrubbed_secret = super::scrub_secret_patterns(secret);
                redacted = redacted.replace(secret, "[REDACTED]");
                if scrubbed_secret != secret {
                    redacted = redacted.replace(&scrubbed_secret, "[REDACTED]");
                }
            }
        }
        super::truncate_api_error(&redacted)
    }

    fn ensure_gate_ready(&self, gate: &GenerationGate) -> anyhow::Result<()> {
        let Some(reason) = gate.quarantine_reason.get().copied() else {
            return Ok(());
        };

        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "error_key": "hailo_endpoint_quarantined",
                    "model_provider": self.alias,
                    "reason": reason.as_str(),
                })),
            "Hailo-Ollama rejected a request because the endpoint is quarantined"
        );
        let detail = match reason {
            QuarantineReason::AmbiguousTimeout => "an ambiguous request timeout",
            QuarantineReason::AmbiguousTransport => "an ambiguous post-connect transport failure",
            QuarantineReason::IncompleteResponse => "an incomplete non-streaming response",
            QuarantineReason::WorkerTerminated => "an in-flight request worker failure",
        };
        Err(anyhow::Error::new(NonRetryableProviderError::new(format!(
            "Hailo-Ollama provider is quarantined after {detail}; restart ZeroClaw after \
             confirming the backend is idle"
        ))))
    }

    fn quarantine_reason(error: &anyhow::Error) -> Option<QuarantineReason> {
        if error
            .chain()
            .any(|source| source.is::<IncompleteHailoResponseError>())
        {
            return Some(QuarantineReason::IncompleteResponse);
        }
        error.chain().find_map(|source| {
            let error = source.downcast_ref::<reqwest::Error>()?;
            if error.is_connect() || error.is_builder() {
                None
            } else if error.is_timeout() {
                Some(QuarantineReason::AmbiguousTimeout)
            } else {
                Some(QuarantineReason::AmbiguousTransport)
            }
        })
    }

    fn redact_transport_error(&self, error: anyhow::Error) -> anyhow::Error {
        let quarantine = Self::quarantine_reason(&error).is_some();
        let Some(request_error) = error
            .chain()
            .find_map(|source| source.downcast_ref::<reqwest::Error>())
        else {
            return error;
        };

        let (transport_kind, message) = if request_error.is_connect() {
            ("connect", "Hailo-Ollama connection failed".to_string())
        } else if request_error.is_timeout() {
            ("timeout", "Hailo-Ollama request timed out".to_string())
        } else if request_error.is_builder() {
            (
                "builder",
                "Hailo-Ollama request could not be built".to_string(),
            )
        } else if let Some(status) = request_error.status() {
            (
                "http_status",
                format!("Hailo-Ollama API request failed with HTTP {status}"),
            )
        } else if request_error.is_decode() {
            (
                "decode",
                "Hailo-Ollama response decoding failed".to_string(),
            )
        } else if request_error.is_body() {
            (
                "body",
                "Hailo-Ollama response body transfer failed".to_string(),
            )
        } else {
            ("other", "Hailo-Ollama transport request failed".to_string())
        };

        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "error_key": "hailo_transport_error",
                    "model_provider": self.alias,
                    "transport_kind": transport_kind,
                    "status": request_error.status().map(|status| status.as_u16()),
                })),
            "Hailo-Ollama transport request failed"
        );

        if quarantine {
            anyhow::Error::new(NonRetryableProviderError::new(message))
        } else {
            anyhow::Error::msg(message)
        }
    }
}

/// Observed with Hailo-Ollama 0.5.1: literal non-ASCII UTF-8 could wedge a
/// request while semantically equivalent ASCII-escaped JSON completed.
struct AsciiJsonFormatter;

impl serde_json::ser::Formatter for AsciiJsonFormatter {
    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        const HEX: &[u8; 16] = b"0123456789abcdef";

        let fragment_bytes = fragment.as_bytes();
        let mut ascii_start = 0;
        for (index, character) in fragment.char_indices() {
            if character.is_ascii() {
                continue;
            }

            std::io::Write::write_all(writer, &fragment_bytes[ascii_start..index])?;
            let mut utf16 = [0_u16; 2];
            for code_unit in character.encode_utf16(&mut utf16) {
                let escaped = [
                    b'\\',
                    b'u',
                    HEX[(((*code_unit) >> 12) & 0x0f) as usize],
                    HEX[(((*code_unit) >> 8) & 0x0f) as usize],
                    HEX[(((*code_unit) >> 4) & 0x0f) as usize],
                    HEX[((*code_unit) & 0x0f) as usize],
                ];
                std::io::Write::write_all(writer, &escaped)?;
            }
            ascii_start = index + character.len_utf8();
        }

        std::io::Write::write_all(writer, &fragment_bytes[ascii_start..])
    }
}

fn serialize_request(request: &WireChatRequest) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut body, AsciiJsonFormatter);
    request.serialize(&mut serializer).map_err(|error| {
        anyhow::Error::msg(format!("Failed to serialize Hailo-Ollama request: {error}"))
    })?;
    Ok(body)
}

impl HailoOllamaModelProvider {
    fn parse_tool_arguments(arguments: &str) -> serde_json::Value {
        serde_json::from_str(arguments).unwrap_or_else(|_| serde_json::json!({}))
    }

    fn convert_user_message_content(content: &str) -> (Option<String>, Option<Vec<String>>) {
        let (cleaned, image_refs) = multimodal::parse_user_message_image_refs(content);
        if image_refs.is_empty() {
            return (Some(content.to_string()), None);
        }

        let images: Vec<String> = image_refs
            .iter()
            .map(|reference| {
                multimodal::extract_ollama_image_payload(reference)
                    .unwrap_or_else(|| reference.clone())
            })
            .collect();

        let cleaned = cleaned.trim();
        let content = (!cleaned.is_empty()).then(|| cleaned.to_string());
        (content, Some(images))
    }

    fn convert_messages(&self, messages: &[ChatMessage]) -> Vec<Message> {
        let mut tool_name_by_id: HashMap<String, String> = HashMap::new();

        messages
            .iter()
            .map(|message| {
                if message.role == "assistant"
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(&message.content)
                    && let Some(tool_calls_value) = value.get("tool_calls")
                    && let Ok(parsed_calls) =
                        serde_json::from_value::<Vec<ToolCall>>(tool_calls_value.clone())
                {
                    let outgoing_calls = parsed_calls
                        .into_iter()
                        .map(|call| {
                            tool_name_by_id.insert(call.id.clone(), call.name.clone());
                            OutgoingToolCall {
                                kind: "function".to_string(),
                                function: OutgoingFunction {
                                    name: call.name,
                                    arguments: Self::parse_tool_arguments(&call.arguments),
                                },
                            }
                        })
                        .collect();
                    let content = value
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string);
                    return Message {
                        role: "assistant".to_string(),
                        content,
                        images: None,
                        tool_calls: Some(outgoing_calls),
                        tool_name: None,
                    };
                }

                if message.role == "tool"
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(&message.content)
                {
                    let tool_name = value
                        .get("tool_name")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| {
                            value
                                .get("tool_call_id")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|id| tool_name_by_id.get(id))
                                .cloned()
                        });
                    let content = value
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| {
                            (!message.content.trim().is_empty()).then(|| message.content.clone())
                        });
                    return Message {
                        role: "tool".to_string(),
                        content,
                        images: None,
                        tool_calls: None,
                        tool_name,
                    };
                }

                if message.role == "user" {
                    let (content, images) = Self::convert_user_message_content(&message.content);
                    return Message {
                        role: "user".to_string(),
                        content,
                        images,
                        tool_calls: None,
                        tool_name: None,
                    };
                }

                Message {
                    role: message.role.clone(),
                    content: Some(message.content.clone()),
                    images: None,
                    tool_calls: None,
                    tool_name: None,
                }
            })
            .collect()
    }

    fn normalize_content(content: &str) -> String {
        content
            .chars()
            .filter(|character| !character.is_control() || matches!(character, '\r' | '\n' | '\t'))
            .collect()
    }

    /// Hailo-Ollama 0.5.1 parses the decoded `content` string as JSON again
    /// while rendering the prompt. Preserve literal backslashes and layout
    /// controls through that second parse by escaping them once more in the
    /// API value.
    fn encode_content_for_native_prompt(content: &str) -> String {
        let mut encoded = String::with_capacity(content.len());
        for character in content.chars() {
            match character {
                '\\' => encoded.push_str(r"\\"),
                '\r' => encoded.push_str(r"\r"),
                '\n' => encoded.push_str(r"\n"),
                '\t' => encoded.push_str(r"\t"),
                _ => encoded.push(character),
            }
        }
        encoded
    }

    fn fold_system(&self, system: &str, user: &str) -> anyhow::Result<String> {
        Ok(format!("Instructions: {system} Request: {user}"))
    }

    fn push_message(&self, messages: &mut Vec<Message>, role: String, content: String) {
        if content.is_empty() {
            return;
        }
        if let Some(previous) = messages.last_mut()
            && previous.role == role
        {
            let previous_content = previous.content.take().unwrap_or_default();
            previous.content = Some(format!("{previous_content} {content}"));
            return;
        }

        messages.push(Message {
            role,
            content: Some(content),
            images: None,
            tool_calls: None,
            tool_name: None,
        });
    }

    fn normalize_messages(&self, messages: Vec<Message>) -> anyhow::Result<Vec<Message>> {
        let mut system_parts = Vec::new();
        let mut candidates = Vec::new();

        for message in messages {
            // System prompts legitimately document the marker syntax. Only
            // non-system content can carry image residue into this provider.
            if message
                .images
                .as_ref()
                .is_some_and(|images| !images.is_empty())
                || (message.role != "system"
                    && message
                        .content
                        .as_deref()
                        .is_some_and(multimodal::carries_image_marker))
            {
                return Err(anyhow::Error::new(NonRetryableProviderError::new(
                    "Hailo-Ollama does not support image inputs",
                )));
            }
            let mut content = Self::normalize_content(message.content.as_deref().unwrap_or(""));
            if message.role == "system" {
                if !content.is_empty() {
                    system_parts.push(Self::encode_content_for_native_prompt(&content));
                }
                continue;
            }

            if message.role == "assistant"
                && let Some(tool_calls) = message
                    .tool_calls
                    .as_ref()
                    .filter(|tool_calls| !tool_calls.is_empty())
            {
                let rendered = serde_json::to_string(tool_calls).map_err(|error| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "error_key": "hailo_tool_history_serialize",
                                "model_provider": self.alias,
                                "error": error.to_string(),
                            })),
                        "Hailo-Ollama failed to render tool history"
                    );
                    anyhow::Error::msg(format!("failed to render Hailo tool history: {error}"))
                })?;
                content = if content.is_empty() {
                    format!("Tool calls: {rendered}")
                } else {
                    format!("{content} Tool calls: {rendered}")
                };
            }

            let (kind, content) = match message.role.as_str() {
                "user" if zeroclaw_api::tool_carrier::is_tool_result_carrier("user", &content) => {
                    (MessageKind::ToolResult, content)
                }
                "user" => (MessageKind::User, content),
                "assistant" => (MessageKind::Assistant, content),
                "tool" => {
                    let source = message
                        .tool_name
                        .as_deref()
                        .map_or_else(String::new, |name| format!(" from {name}"));
                    (
                        MessageKind::ToolResult,
                        format!("Tool result{source}: {content}"),
                    )
                }
                _ => continue,
            };
            let content = Self::encode_content_for_native_prompt(&content);
            if !content.is_empty() {
                candidates.push(MessageCandidate { kind, content });
            }
        }

        let first_user = candidates
            .iter()
            .position(|candidate| candidate.kind == MessageKind::User)
            .unwrap_or(candidates.len());
        if first_user == candidates.len() && !candidates.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "error_key": "hailo_history_missing_user_anchor",
                        "model_provider": self.alias,
                        "orphaned_messages": candidates.len(),
                    })),
                "Hailo-Ollama rejected history without a user anchor"
            );
            return Err(anyhow::Error::new(NonRetryableProviderError::new(
                "Hailo-Ollama history does not contain a user-anchored turn",
            )));
        }
        if first_user > 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "error_key": "hailo_orphan_history_dropped",
                        "model_provider": self.alias,
                        "dropped_messages": first_user,
                    })),
                "Hailo-Ollama dropped orphaned leading history"
            );
            candidates.drain(..first_user);
        }

        let next_user_turn = |candidates: &[MessageCandidate]| {
            candidates
                .iter()
                .enumerate()
                .skip(1)
                .find_map(|(index, candidate)| {
                    (candidate.kind == MessageKind::User).then_some(index)
                })
        };

        // `num_ctx` is a local budgeting input for Hailo. Hailo-Ollama does
        // not understand the native wire option, so reserve the configured
        // output budget and bound the retained history before serialization.
        // Four UTF-8 characters per token is an approximate heuristic here.
        let history_char_budget = if self.tuning.num_ctx == 0 {
            usize::MAX
        } else {
            self.tuning
                .num_ctx
                .saturating_sub(self.tuning.num_predict.max(0) as u32)
                .saturating_mul(4) as usize
        };
        let original_candidate_count = candidates.len();
        let system = system_parts.join(" ");
        // The fallback request is part of the wire contract, so it must enter
        // local context projection before we accept a request as in-budget.
        if candidates.is_empty() {
            candidates.push(MessageCandidate {
                kind: MessageKind::User,
                content: "hello".to_string(),
            });
        }
        let projected_chars = |candidates: &[MessageCandidate]| -> anyhow::Result<usize> {
            let mut total_chars = 0usize;
            let mut current_message_chars = 0usize;
            let mut previous_role = None;

            for (index, candidate) in candidates.iter().enumerate() {
                let role = match candidate.kind {
                    MessageKind::User | MessageKind::ToolResult => "user",
                    MessageKind::Assistant => "assistant",
                };
                let content_chars = if index == 0 && !system.is_empty() {
                    self.fold_system(&system, &candidate.content)?
                        .chars()
                        .count()
                } else {
                    candidate.content.chars().count()
                };

                if previous_role == Some(role) {
                    current_message_chars = current_message_chars
                        .saturating_add(1)
                        .saturating_add(content_chars);
                } else {
                    total_chars = total_chars.saturating_add(current_message_chars);
                    current_message_chars = content_chars;
                    previous_role = Some(role);
                }
            }

            Ok(total_chars.saturating_add(current_message_chars))
        };
        let retained_chars = loop {
            match projected_chars(&candidates) {
                Ok(chars) if chars <= history_char_budget => break chars,
                result => {
                    let Some(next_user) = next_user_turn(&candidates) else {
                        break result?;
                    };
                    candidates.drain(..next_user);
                }
            }
        };
        if candidates.len() < original_candidate_count {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "error_key": "hailo_context_budget_bounded",
                        "model_provider": self.alias,
                        "history_messages": original_candidate_count,
                        "retained_messages": candidates.len(),
                        "history_char_budget": history_char_budget,
                    })),
                "Hailo-Ollama applied local context budget"
            );
        }
        if retained_chars > history_char_budget && !candidates.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "error_key": "hailo_latest_turn_exceeds_context_budget",
                        "model_provider": self.alias,
                        "retained_messages": candidates.len(),
                        "retained_chars": retained_chars,
                        "history_char_budget": history_char_budget,
                    })),
                "Hailo-Ollama rejected a current prompt that exceeds its local context budget"
            );
            return Err(anyhow::Error::new(NonRetryableProviderError::new(format!(
                "Hailo-Ollama current prompt exceeds the local context budget \
                     ({retained_chars} chars > {history_char_budget}); increase context_window \
                     or reduce max_tokens"
            ))));
        }

        let mut converted = Vec::new();
        for candidate in candidates {
            let role = match candidate.kind {
                MessageKind::User | MessageKind::ToolResult => "user",
                MessageKind::Assistant => "assistant",
            };
            self.push_message(&mut converted, role.to_string(), candidate.content);
        }

        if !system.is_empty() {
            let first_user = &mut converted[0];
            let user = first_user.content.take().unwrap_or_default();
            first_user.content = Some(self.fold_system(&system, &user)?);
        }

        Ok(converted)
    }

    fn with_prompt_guided_tool_instructions(
        &self,
        messages: &[ChatMessage],
        tools: Option<&[zeroclaw_api::tool::ToolSpec]>,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        let Some(tools) = tools.filter(|items| !items.is_empty()) else {
            return Ok(messages.to_vec());
        };

        let ToolsPayload::PromptGuided { instructions } = self.convert_tools(tools) else {
            anyhow::bail!(
                "Hailo-Ollama returned a native tools payload while native tools are disabled"
            );
        };
        let mut modified_messages = messages.to_vec();
        if let Some(system_message) = modified_messages
            .iter_mut()
            .find(|message| message.role == "system")
        {
            if !system_message.content.is_empty() {
                system_message.content.push_str("\n\n");
            }
            system_message.content.push_str(&instructions);
        } else {
            modified_messages.insert(0, ChatMessage::system(instructions));
        }
        Ok(modified_messages)
    }

    fn build_request(
        &self,
        messages: Vec<Message>,
        model: &str,
        temperature: Option<f64>,
    ) -> WireChatRequest {
        WireChatRequest {
            model: model.to_string(),
            messages,
            stream: false,
            options: Options {
                temperature: self.tuning.temperature_override.or(temperature),
                // Hailo-Ollama 0.5.1 does not define or apply num_ctx. The
                // provider's context budgeting remains local to ZeroClaw; it
                // must not be represented as an unsupported native option.
                num_ctx: None,
                // num_predict is the supported generation-length option.
                num_predict: Some(self.tuning.num_predict),
            },
            think: None,
            tools: None,
        }
    }

    async fn send_request_inner(
        &self,
        messages: &[Message],
        model: &str,
        temperature: Option<f64>,
        usage_observation: Option<&mut HailoWireObservation>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ApiChatResponse> {
        let request = self.build_request(messages.to_vec(), model, temperature);
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "model_provider": self.alias,
                    "model": model,
                    "message_count": request.messages.len(),
                    "temperature": temperature,
                })
            ),
            "Hailo-Ollama request"
        );

        let url = format!("{}/api/chat", self.base_url);
        let client = match budget {
            Some(_) => crate::bounded::client(
                Client::builder()
                    .timeout(std::time::Duration::from_secs(self.request_timeout_secs))
                    .connect_timeout(std::time::Duration::from_secs(10)),
                Some("model_provider.hailo_ollama"),
            )?,
            None => self.http_client()?,
        };
        let request = client
            .post(url)
            .headers(self.request_headers.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::CONNECTION, "close")
            .body(serialize_request(&request)?);
        let response = crate::bounded::send(request, budget, None).await?;
        let status = response.status();
        let body = response.bytes().await?;

        if !status.is_success() {
            if let Some(observation) = usage_observation {
                observation.reported = serde_json::from_slice(&body)
                    .ok()
                    .as_ref()
                    .and_then(ApiChatResponse::rejected_string_usage);
                observation.completed_rejection = true;
            }
            let raw = String::from_utf8_lossy(&body);
            let sanitized = self.sanitize_response_body(&raw);
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "error_key": "hailo_api_error",
                        "model_provider": self.alias,
                        "status": status.as_u16(),
                        "body_excerpt": sanitized,
                    })),
                "Hailo-Ollama API error response"
            );
            anyhow::bail!(
                "Hailo-Ollama API error ({}): {}. Check that Hailo-Ollama is running and the \
                 model is loaded",
                status,
                sanitized
            );
        }

        let parsed = serde_json::from_slice::<ApiChatResponse>(&body);
        if let Some(observation) = usage_observation {
            observation.reported = match &parsed {
                Ok(response) => Some(crate::dispatch::accounting::classify_usage(Some(
                    TokenUsage {
                        input_tokens: response.prompt_eval_count,
                        output_tokens: response.eval_count,
                        ..Default::default()
                    },
                ))),
                Err(_) => serde_json::from_slice(&body)
                    .ok()
                    .as_ref()
                    .and_then(ApiChatResponse::rejected_string_usage),
            };
        }
        let parsed = parsed.map_err(|error| {
            let raw = String::from_utf8_lossy(&body);
            let sanitized = self.sanitize_response_body(&raw);
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "error_key": "hailo_response_deserialize",
                        "model_provider": self.alias,
                        "error": error.to_string(),
                        "body_excerpt": sanitized,
                    })),
                "Hailo-Ollama response deserialization failed"
            );
            anyhow::Error::new(NonRetryableProviderError::with_source(
                format!("Failed to parse Hailo-Ollama response: {error}"),
                IncompleteHailoResponseError::MalformedJson,
            ))
        })?;
        if parsed.done != Some(true) {
            let incomplete = IncompleteHailoResponseError::MissingCompletion { done: parsed.done };
            return Err(anyhow::Error::new(NonRetryableProviderError::with_source(
                format!(
                    "Hailo-Ollama rejected an incomplete non-streaming response (done={:?})",
                    parsed.done
                ),
                incomplete,
            )));
        }
        Ok(parsed)
    }

    fn request_worker_failure(
        &self,
        gate: &GenerationGate,
        error: &tokio::task::JoinError,
    ) -> anyhow::Error {
        gate.quarantine(QuarantineReason::WorkerTerminated);
        let worker_failure = if error.is_panic() {
            "panic"
        } else if error.is_cancelled() {
            "cancelled"
        } else {
            "unknown"
        };
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "error_key": "hailo_request_worker_failed",
                    "model_provider": self.alias,
                    "worker_failure": worker_failure,
                })),
            "Hailo-Ollama request worker failed"
        );
        anyhow::Error::new(NonRetryableProviderError::new(
            "Hailo-Ollama request worker failed",
        ))
    }

    async fn send_request(
        &self,
        messages: Vec<Message>,
        model: &str,
        temperature: Option<f64>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ApiChatResponse> {
        let messages = self.normalize_messages(messages)?;
        let gate = self.generation_gate.clone();

        self.ensure_gate_ready(&gate)?;
        let permit =
            tokio::time::timeout(self.queue_timeout, gate.semaphore.clone().acquire_owned())
                .await
                .map_err(|_| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "error_key": "hailo_queue_timeout",
                                "model_provider": self.alias,
                                "queue_timeout_secs": self.queue_timeout.as_secs(),
                            })),
                        "Hailo-Ollama rejected a request after its queue wait expired"
                    );
                    anyhow::Error::new(NonRetryableProviderError::new(
                        "Hailo-Ollama queue wait timed out at its configured deadline",
                    ))
                })?
                .map_err(|_| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "error_key": "hailo_generation_semaphore_closed",
                                "model_provider": self.alias,
                            })),
                        "Hailo-Ollama generation semaphore closed"
                    );
                    anyhow::Error::new(NonRetryableProviderError::new(
                        "Hailo-Ollama generation semaphore closed",
                    ))
                })?;
        self.ensure_gate_ready(&gate)?;

        let provider = self.clone();
        let model = model.to_string();
        let worker_gate = gate.clone();
        let capture_usage = crate::dispatch::accounting::string_usage_observation_enabled();
        let budget = budget.cloned();
        let worker = zeroclaw_spawn::spawn!(async move {
            let _permit = permit;
            let mut in_flight = InFlightGuard::new(worker_gate);
            let mut observation = HailoWireObservation::default();
            let result = provider
                .send_request_inner(
                    &messages,
                    &model,
                    temperature,
                    capture_usage.then_some(&mut observation),
                    budget.as_ref(),
                )
                .await;
            if let Err(error) = &result
                && let Some(reason) = Self::quarantine_reason(error)
            {
                in_flight.quarantine(reason);
            } else {
                in_flight.disarm();
            }
            (result, observation)
        });

        let (result, observation) = worker
            .await
            .map_err(|error| self.request_worker_failure(&gate, &error))?;
        if let Some(reported) = observation.reported {
            crate::dispatch::accounting::observe_string_outcome(reported);
        }
        if observation.completed_rejection {
            crate::dispatch::accounting::finish_current_string_attempt_after_completed_response();
        }
        result.map_err(|error| self.redact_transport_error(error))
    }

    fn strip_think_tags(content: &str) -> String {
        let mut result = String::new();
        let mut remaining = content;
        while let Some((before, after_start)) = remaining.split_once("<think>") {
            result.push_str(before);
            let Some((_, after_end)) = after_start.split_once("</think>") else {
                return result;
            };
            remaining = after_end;
        }
        result.push_str(remaining);
        result
    }

    fn response_text(response: &ApiChatResponse) -> anyhow::Result<String> {
        // Hailo advertises no extended-thinking capability. The native
        // service can nevertheless place its only non-empty output in the
        // optional `thinking` field, so this compatibility fallback is
        // deliberately returned as ordinary text and not reported as
        // `reasoning_content`.
        let content = Self::strip_think_tags(&response.message.content);
        if !content.trim().is_empty() {
            return Ok(content);
        }
        if let Some(thinking) = response.message.thinking.as_deref() {
            let thinking = Self::strip_think_tags(thinking);
            if !thinking.trim().is_empty() {
                return Ok(thinking);
            }
        }
        anyhow::bail!("Hailo-Ollama returned an empty completed response")
    }

    fn response_to_chat_response(response: ApiChatResponse) -> anyhow::Result<ChatResponse> {
        let usage = if response.prompt_eval_count.is_some() || response.eval_count.is_some() {
            Some(TokenUsage {
                input_tokens: response.prompt_eval_count,
                output_tokens: response.eval_count,
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            })
        } else {
            None
        };
        // Keep a transport-successful empty completion as a ChatResponse so
        // ReliableModelProvider can classify it as semantic-empty and retain
        // any provider-reported usage before retry/fallback.
        let text = Self::response_text(&response).unwrap_or_default();
        Ok(ChatResponse {
            text: Some(text),
            tool_calls: Vec::new(),
            usage,
            reasoning_content: None,
        })
    }

    async fn chat_messages(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ApiChatResponse> {
        let messages = self.convert_messages(messages);
        self.send_request(messages, model, temperature, budget)
            .await
    }
}

impl HailoOllamaModelProvider {
    async fn chat_inner(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ChatResponse> {
        if let Some(budget) = budget {
            budget.ensure_available()?;
        }
        if request.thinking.is_some() {
            return Err(anyhow::Error::new(NonRetryableProviderError::new(
                "Hailo-Ollama does not support call-level thinking",
            )));
        }
        let messages =
            self.with_prompt_guided_tool_instructions(request.messages, request.tools)?;
        let response = self
            .chat_messages(&messages, model, temperature, budget)
            .await?;
        Self::response_to_chat_response(response)
    }
}

#[async_trait]
impl ModelProvider for HailoOllamaModelProvider {
    fn default_temperature(&self) -> f64 {
        TEMPERATURE_DEFAULT
    }

    fn default_timeout_secs(&self) -> u64 {
        self.request_timeout_secs
    }

    fn default_base_url(&self) -> Option<&str> {
        Some(HailoOllamaEndpoint::default().uri())
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            native_tool_calling: false,
            vision: false,
            prompt_caching: false,
            extended_thinking: false,
        }
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let mut messages = Vec::new();
        if let Some(system_prompt) = system_prompt {
            messages.push(ChatMessage::system(system_prompt));
        }
        messages.push(ChatMessage::user(message));
        let response = self
            .chat_messages(&messages, model, temperature, None)
            .await?;
        Self::response_text(&response)
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let response = self
            .chat_messages(messages, model, temperature, None)
            .await?;
        Self::response_text(&response)
    }

    async fn chat_with_tools(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        if !tools.is_empty() {
            return Err(anyhow::Error::new(NonRetryableProviderError::new(
                "Hailo-Ollama does not support native tool calling",
            )));
        }
        let response = self
            .chat_messages(messages, model, temperature, None)
            .await?;
        Self::response_to_chat_response(response)
    }

    fn supports_native_tools(&self) -> bool {
        false
    }

    async fn chat(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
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

    async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Catalog {
            models: Vec<CatalogEntry>,
        }

        #[derive(Deserialize)]
        struct CatalogEntry {
            name: String,
        }

        let response = self
            .http_client()?
            .get(format!("{}/api/tags", self.base_url))
            .headers(self.request_headers.clone())
            .send()
            .await
            .map_err(|error| self.redact_transport_error(error.into()))?
            .error_for_status()
            .map_err(|error| self.redact_transport_error(error.into()))?;
        let catalog: Catalog = response
            .json()
            .await
            .map_err(|error| self.redact_transport_error(error.into()))?;
        Ok(catalog.models.into_iter().map(|entry| entry.name).collect())
    }
}

impl Attributable for HailoOllamaModelProvider {
    fn role(&self) -> Role {
        Role::Provider(ProviderKind::Model(ModelProviderKind::HailoOllama))
    }

    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn goal_string_usage_preserves_hailo_request_and_text() {
        use axum::{Json, Router, routing::post};
        use std::sync::Mutex;
        let captured = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&captured);
        let app = Router::new().route("/api/chat", post(move |Json(body): Json<serde_json::Value>| {
            let capture = Arc::clone(&capture);
            async move {
                let input = if body["messages"][0]["content"].as_str().is_some_and(|text| text.contains("malformed")) {
                    serde_json::json!(-1)
                } else {
                    serde_json::json!(8)
                };
                let rejects = body["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("billed rejection"));
                *capture.lock().unwrap() = Some(body);
                if rejects {
                    (axum::http::StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({
                        "error":"fixture rejection","prompt_eval_count":input,"eval_count":3
                    })))
                } else {
                    (axum::http::StatusCode::OK, Json(serde_json::json!({"message":{"role":"assistant","content":"ok"},"done":true,"prompt_eval_count":input,"eval_count":3})))
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let server = scopeguard::guard(server, |server| server.abort());
        let provider =
            HailoOllamaModelProvider::new("edge", Some(&url), 90, 5, OllamaTuning::default())
                .unwrap();
        let dispatch = crate::dispatch::ProviderDispatch::new(Arc::new(provider));
        let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
        let text = scope
            .scope(dispatch.chat_with_system(Some("system"), "hello", "edge-model", Some(0.4)))
            .await
            .unwrap();
        let report = scope.take();
        assert_eq!(text, "ok");
        assert!(
            matches!(report.attempts()[0].outcome(), crate::dispatch::AttemptUsageOutcome::Complete(usage)
            if usage.input_tokens == Some(8) && usage.output_tokens == Some(3))
        );
        let body = captured.lock().unwrap().take().unwrap();
        assert_eq!(body["model"], "edge-model");
        // Preserve Hailo's existing native-prompt folding, not the generic
        // Ollama wire shape: its backend receives one user-anchored message.
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(
            body["messages"][0]["content"],
            "Instructions: system Request: hello"
        );
        assert_eq!(body["options"]["temperature"], 0.4);

        let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
        let error = scope
            .scope(dispatch.chat_with_system(
                Some("system"),
                "billed rejection",
                "edge-model",
                None,
            ))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("fixture rejection"), "{error:#}");
        let report = scope.take();
        let [attempt] = report.attempts() else {
            panic!("expected exactly one wire request");
        };
        assert!(matches!(
            attempt.outcome(),
            crate::dispatch::AttemptUsageOutcome::Complete(usage)
                if (usage.input_tokens, usage.output_tokens) == (Some(8), Some(3))
        ));
        assert_eq!(report.rejected_attempts().len(), 1);
        assert!(report.accepted_route().is_none());

        let scope = crate::dispatch::AccountedChatScope::new_with_string_usage();
        assert!(
            scope
                .scope(dispatch.chat_with_system(
                    Some("system"),
                    "malformed",
                    "edge-model",
                    Some(0.4)
                ))
                .await
                .is_err()
        );
        let report = scope.take();
        assert!(report.accepted_route().is_none());
        assert!(matches!(
            report.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::Invalid {
                observed: usage, reason: crate::dispatch::InvalidUsageReason::MalformedUsage,
            } if usage.input_tokens.is_none() && usage.output_tokens == Some(3)
        ));
        let server = scopeguard::ScopeGuard::into_inner(server);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn constructor_normalizes_request_and_gate_url_identity() {
        let provider = HailoOllamaModelProvider::new(
            "edge",
            Some("HTTP://LOCALHOST:8000/prefix/api/chat/"),
            90,
            5,
            OllamaTuning::default(),
        )
        .expect("valid Hailo URL");
        let equivalent = HailoOllamaModelProvider::new(
            "edge-equivalent",
            Some("http://127.0.0.1:8000/prefix"),
            90,
            5,
            OllamaTuning::default(),
        )
        .expect("equivalent valid Hailo URL");

        assert_eq!(provider.base_url, "http://localhost:8000/prefix");
        assert!(Arc::ptr_eq(
            &provider.generation_gate,
            &equivalent.generation_gate
        ));
    }

    #[test]
    fn response_sanitizer_redacts_long_configured_values_before_truncation() {
        let secret = "sensitive-fragment-".repeat(180);
        let headers = [
            ("X-Long-Secret".to_string(), secret.clone()),
            ("Origin".to_string(), "https://client.example".to_string()),
            (
                "X-Pattern-Secret".to_string(),
                "private-prefix-sk-abc".to_string(),
            ),
        ]
        .into_iter()
        .collect();
        let provider = HailoOllamaModelProvider::new(
            "edge",
            Some("http://127.0.0.1:8000"),
            90,
            5,
            OllamaTuning::default(),
        )
        .expect("valid Hailo URL")
        .with_auth_headers(None, &headers)
        .expect("configured headers should build");

        let sanitized = provider.sanitize_response_body(&format!("reflected {secret}"));
        assert!(!sanitized.contains("sensitive-fragment-"));
        assert!(sanitized.contains("[REDACTED]"));

        let sanitized =
            provider.sanitize_response_body("https://client.example/cb?access_token=hunter2");
        assert!(!sanitized.contains("access_token"));
        assert!(!sanitized.contains("hunter2"));

        let sanitized = provider.sanitize_response_body("reflected private-prefix-sk-abc");
        assert!(!sanitized.contains("private-prefix-"));
    }

    #[test]
    fn system_only_history_respects_local_context_budget() {
        let provider = HailoOllamaModelProvider::new(
            "edge",
            None,
            90,
            5,
            OllamaTuning {
                num_ctx: 1,
                num_predict: 0,
                temperature_override: None,
            },
        )
        .expect("typed default Hailo URL must be valid");
        let error = provider
            .normalize_messages(vec![Message {
                role: "system".to_string(),
                content: Some("system instruction".to_string()),
                images: None,
                tool_calls: None,
                tool_name: None,
            }])
            .expect_err("fallback user turn must be counted against the local context budget");
        assert!(error.to_string().contains("local context budget"));
    }

    #[test]
    fn system_only_history_without_budget_uses_fallback_user_turn() {
        let provider = HailoOllamaModelProvider::new("edge", None, 90, 5, OllamaTuning::default())
            .expect("typed default Hailo URL must be valid");
        let messages = provider
            .normalize_messages(vec![Message {
                role: "system".to_string(),
                content: Some("system instruction".to_string()),
                images: None,
                tool_calls: None,
                tool_name: None,
            }])
            .expect("zero local context budget must not reject the fallback user turn");
        assert_eq!(
            messages.last().map(|message| message.role.as_str()),
            Some("user")
        );
        assert!(
            messages
                .last()
                .and_then(|message| message.content.as_deref())
                .is_some_and(|content| content.contains("Request: hello"))
        );
    }

    #[test]
    fn constructor_uses_typed_default_endpoint() {
        let provider = HailoOllamaModelProvider::new("edge", None, 90, 5, OllamaTuning::default())
            .expect("typed default Hailo URL must be valid");
        assert_eq!(provider.base_url, HailoOllamaEndpoint::default().uri());
    }

    #[test]
    fn constructor_rejects_ambiguous_or_authenticated_urls() {
        for url in [
            "http://user:placeholder@localhost:8000",
            "http://localhost:8000?route=canary",
            "http://localhost:8000#fragment",
            "ftp://localhost:8000",
        ] {
            let error = match HailoOllamaModelProvider::new(
                "edge",
                Some(url),
                90,
                5,
                OllamaTuning::default(),
            ) {
                Ok(_) => panic!("unsafe Hailo URL must be rejected"),
                Err(error) => error,
            }
            .to_string();
            assert!(
                error.contains("Hailo-Ollama URL"),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn gate_key_canonicalizes_loopback_aliases() {
        assert_eq!(
            canonical_endpoint("http://localhost:8000/api/chat"),
            canonical_endpoint("http://127.0.0.1:8000")
        );
        assert_eq!(
            canonical_endpoint("http://localhost:8000"),
            canonical_endpoint("http://[::1]:8000/api")
        );
        assert_eq!(
            canonical_endpoint("http://localhost.:8000"),
            canonical_endpoint("http://127.0.0.2:8000")
        );
        assert_eq!(
            canonical_endpoint("http://localhost:8000"),
            canonical_endpoint("http://[::ffff:127.0.0.1]:8000")
        );
        assert_eq!(
            canonical_endpoint("http://localhost:8000"),
            canonical_endpoint("http://[::]:8000")
        );
    }

    #[test]
    fn request_keeps_model_identifier_opaque() {
        let provider = HailoOllamaModelProvider::new("edge", None, 90, 5, OllamaTuning::default())
            .expect("typed default Hailo URL must be valid");
        let request = provider.build_request(Vec::new(), "local-model:cloud", None);

        assert_eq!(request.model, "local-model:cloud");
    }

    #[test]
    fn ascii_serialization_preserves_decoded_content_exactly() {
        let content = "  first line\r\n\tindented näyttö 🧪\nlast line  ";
        let request = WireChatRequest {
            model: "edge".to_string(),
            messages: vec![Message {
                role: "user".to_string(),
                content: Some(content.to_string()),
                images: None,
                tool_calls: None,
                tool_name: None,
            }],
            stream: false,
            options: Options {
                temperature: None,
                num_ctx: Some(2048),
                num_predict: Some(64),
            },
            think: Some(false),
            tools: None,
        };

        let serialized = serialize_request(&request).expect("Hailo request serializes");
        assert!(serialized.is_ascii());
        let decoded: serde_json::Value =
            serde_json::from_slice(&serialized).expect("serialized request is valid JSON");
        assert_eq!(decoded["messages"][0]["content"], content);
    }

    #[test]
    fn content_normalization_preserves_layout_controls() {
        let content = "  first line\r\n\tindented\nlast line  \0";
        assert_eq!(
            HailoOllamaModelProvider::normalize_content(content),
            "  first line\r\n\tindented\nlast line  "
        );
    }

    #[test]
    fn native_prompt_content_escapes_backslashes_and_layout_controls() {
        assert_eq!(
            HailoOllamaModelProvider::encode_content_for_native_prompt(
                "regex \\d first\r\n\tindented\nlast"
            ),
            r"regex \\d first\r\n\tindented\nlast"
        );
    }

    #[tokio::test]
    async fn closed_generation_semaphore_is_non_retryable() {
        let provider = HailoOllamaModelProvider::new(
            "closed-gate",
            Some("http://127.0.0.1:65531/closed-gate-test"),
            90,
            5,
            OllamaTuning::default(),
        )
        .expect("valid isolated Hailo URL");
        provider.generation_gate.semaphore.close();

        let error = provider
            .send_request(Vec::new(), "qwen3:1.7b", None, None)
            .await
            .expect_err("a closed generation semaphore must reject before transport");

        assert!(
            error
                .chain()
                .any(|source| source.is::<NonRetryableProviderError>()),
            "a permanently closed gate must suppress generic retries: {error:#}"
        );
    }

    #[tokio::test]
    async fn worker_failure_is_non_retryable_and_quarantines_gate() {
        let provider = HailoOllamaModelProvider::new(
            "worker-failure",
            Some("http://127.0.0.1:65532/worker-failure-test"),
            90,
            5,
            OllamaTuning::default(),
        )
        .expect("valid isolated Hailo URL");
        let worker = zeroclaw_spawn::spawn!(async move {
            panic!("synthetic request worker panic");
        });
        let join_error = worker.await.expect_err("synthetic worker must panic");

        let error = provider.request_worker_failure(&provider.generation_gate, &join_error);

        assert!(
            error
                .chain()
                .any(|source| source.is::<NonRetryableProviderError>()),
            "a failed request worker must suppress generic retries: {error:#}"
        );
        assert_eq!(
            provider.generation_gate.quarantine_reason.get(),
            Some(&QuarantineReason::WorkerTerminated)
        );
    }

    #[tokio::test]
    async fn panic_guard_quarantines_before_releasing_gate() {
        let gate = Arc::new(GenerationGate {
            semaphore: Arc::new(Semaphore::new(1)),
            quarantine_reason: OnceLock::new(),
        });
        let permit = gate
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("test gate remains open");
        let worker_gate = gate.clone();
        let worker = zeroclaw_spawn::spawn!(async move {
            let _permit = permit;
            let _guard = InFlightGuard::new(worker_gate);
            panic!("synthetic Hailo worker panic");
        });

        let _ = worker.await;
        let _next = gate
            .semaphore
            .acquire()
            .await
            .expect("test gate remains open");
        assert!(
            gate.quarantine_reason.get().is_some(),
            "the endpoint must be quarantined before a panic releases its permit"
        );
    }
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;
    use crate::bounded::tests as fixture;

    #[tokio::test]
    async fn hailo_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::HAILO_OK),
            fixture::Reply::json(200, fixture::HAILO_OK),
        ])
        .await;
        let provider = HailoOllamaModelProvider::new(
            "fixture",
            Some(&server.url),
            90,
            5,
            OllamaTuning::default(),
        )
        .unwrap();
        fixture::assert_two_requests(&provider, &server).await;
    }

    #[tokio::test]
    async fn cancellation_after_send_does_not_refund_the_worker_budget() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::HAILO_OK).held(),
            fixture::Reply::json(200, fixture::HAILO_OK),
        ])
        .await;
        let provider = Arc::new(
            HailoOllamaModelProvider::new(
                "fixture",
                Some(&server.url),
                90,
                5,
                OllamaTuning::default(),
            )
            .unwrap(),
        );
        let budget = crate::traits::GenerationAttemptBudget::new(2);
        let child_provider = provider.clone();
        let child_budget = budget.clone();
        let caller = ::zeroclaw_spawn::spawn!(async move {
            fixture::call(&child_provider, &child_budget, None).await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            server.received.notified(),
        )
        .await
        .unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert_eq!(budget.remaining(), 1);
        server.release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fixture::call(&provider, &budget, None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            fixture::call(&provider, &budget, None)
                .await
                .unwrap_err()
                .is::<crate::traits::GenerationAttemptBudgetExhausted>()
        );
        assert_eq!(server.requests.lock().len(), 2);
        assert_eq!(budget.remaining(), 0);
    }

    #[tokio::test]
    async fn cancelled_queue_wait_spends_nothing() {
        let server = fixture::server(vec![fixture::Reply::json(200, fixture::HAILO_OK)]).await;
        let provider = HailoOllamaModelProvider::new(
            "fixture",
            Some(&server.url),
            90,
            5,
            OllamaTuning::default(),
        )
        .unwrap();
        let permit = provider.generation_gate.semaphore.acquire().await.unwrap();
        let budget = crate::traits::GenerationAttemptBudget::new(2);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                fixture::call(&provider, &budget, None)
            )
            .await
            .is_err()
        );
        assert_eq!(budget.remaining(), 2);
        assert!(server.requests.lock().is_empty());
        drop(permit);
        fixture::call(&provider, &budget, None).await.unwrap();
        assert_eq!(server.requests.lock().len(), 1);
        assert_eq!(budget.remaining(), 1);
    }
}

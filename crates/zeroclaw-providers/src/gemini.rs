//! Google Gemini model_provider with support for:
//! - Direct API key (`x-goog-api-key`) on `generateContent` or the modern Interactions API
//! - Personal OAuth (`per_user_quota`) with PKCE + RFC 9449 DPoP routed to
//!   `POST /v1beta/interactions:createPerUserQuota`
//! - Enterprise Code Assist OAuth (`code_assist`) via `cloudcode-pa.googleapis.com/v1internal`
//! - Native function calling (with Gemini 3/4 `thoughtSignature` round-tripping)
//! - Native SSE streaming (`:streamGenerateContent?alt=sse` and Interactions `stream: true`)
//! - Extended thinking (`thinkingConfig`: `thinkingLevel`, `thinkingBudget`, `includeThoughts`;
//!   Interactions `thinking_level` / `thinking_summaries`)
//! - Implicit prompt caching usage accounting (`cachedContentTokenCount`)
//! - Runtime options (`base_url`, `timeout_secs`, `extra_headers`, `provider_extra`, `vision`, `native_tools`)

pub(crate) mod interactions;
pub(crate) mod sse;

use crate::auth::dpop::{DPOP_HEADER, DpopKeyPair, extract_dpop_nonce};
use crate::auth::{AuthService, GeminiManagedCredentials};
use crate::gemini::interactions::{
    InteractionsBuildParams, InteractionsStreamState, ReplayThoughtBlock,
    build_interactions_request, decode_replay_thoughts, encode_replay_thoughts,
    extract_tool_thought_signature, parse_interactions_response, wrap_tool_thought_signature,
};
use crate::gemini::sse::SseParser;
use crate::stream_guard::{AbortOnDrop, finish_sse_stream};
use crate::traits::{
    ChatMessage, ChatRequest as ProviderChatRequest, ChatResponse as ProviderChatResponse,
    ModelProvider, StreamChunk, StreamError, StreamEvent, StreamOptions, StreamResult, TokenUsage,
    ToolCall as ProviderToolCall, ToolsPayload,
};
use async_trait::async_trait;
use base64::Engine;
use directories::UserDirs;
use futures_util::{StreamExt, stream};
use reqwest::{Client, header::HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::model_provider::{BASELINE_TIMEOUT_SECS, NativeThinkingParams, ThinkingDisplay};
use zeroclaw_api::schema::{CleaningStrategy, SchemaCleanCache};
use zeroclaw_api::tool::ToolSpec;
use zeroclaw_config::schema::{GeminiApiMode, GeminiOAuthMode};

const GOOGLE_API_KEY_HEADER: &str = "x-goog-api-key";
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8192;
const MIN_STREAM_IDLE_TIMEOUT_SECS: u64 = 120;

#[cfg(test)]
tokio::task_local! {
    static GENERATE_CONTENT_TEST_ORIGIN: reqwest::Url;
}

/// Gemini model_provider supporting multiple authentication methods.
pub struct GeminiModelProvider {
    /// `[providers.models.gemini.<alias>]` config-key alias.
    alias: String,
    /// Public Gemini API base URL (defaults to `BASE_URL`).
    base_url: String,
    /// Wire API surface (`generate_content` default or `interactions`).
    api_mode: Option<GeminiApiMode>,
    /// OAuth flow mode (`code_assist` default or `per_user_quota`).
    oauth_mode: GeminiOAuthMode,
    max_output_tokens: u32,
    timeout_secs: u64,
    extra_headers: HashMap<String, String>,
    provider_extra: Option<Value>,
    reasoning_effort: Option<String>,
    think: Option<bool>,
    vision_enabled: bool,
    native_tools_enabled: bool,
    replay_assistant_reasoning: bool,
    schema_cache: Arc<SchemaCleanCache>,
    auth: Option<GeminiAuth>,
    oauth_project: Arc<tokio::sync::Mutex<Option<String>>>,
    oauth_project_seed: Option<String>,
    oauth_cred_paths: Vec<PathBuf>,
    oauth_index: Arc<tokio::sync::Mutex<usize>>,
    /// AuthService for managed profiles (auth-profiles.json).
    auth_service: Option<AuthService>,
    /// Override profile name for managed auth.
    auth_profile_override: Option<String>,
    /// Per-alias OAuth app credentials carried at construction time so
    /// runtime token refreshes via `AuthService::get_valid_gemini_access_token`
    /// can mint new access tokens without dipping back into Config. Set
    /// from `GeminiModelProviderConfig.oauth_client_id` / `oauth_client_secret`.
    oauth_client_id: Option<String>,
    oauth_client_secret: Option<String>,
}

/// Mutable OAuth token state — supports runtime refresh for long-lived processes.
struct OAuthTokenState {
    access_token: String,
    refresh_token: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    /// Expiry as unix millis. `None` means unknown (treat as potentially expired).
    expiry_millis: Option<i64>,
}

/// Resolved credential — the variant determines both the HTTP auth method
/// and the diagnostic label returned by `auth_source()`.
enum GeminiAuth {
    /// Explicit API key from config: sent as `x-goog-api-key`.
    ExplicitKey(String),
    /// OAuth access token from Gemini CLI: sent as `Authorization: Bearer`.
    /// Wrapped in a Mutex to allow runtime token refresh.
    OAuthToken(Arc<tokio::sync::Mutex<OAuthTokenState>>),
    /// OAuth token managed by AuthService (auth-profiles.json).
    /// Token refresh is handled by AuthService, not here.
    ManagedOAuth,
}

impl GeminiAuth {
    /// Whether this credential is an OAuth token (CLI or managed).
    fn is_oauth(&self) -> bool {
        matches!(self, GeminiAuth::OAuthToken(_) | GeminiAuth::ManagedOAuth)
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// API REQUEST/RESPONSE TYPES
// ══════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Serialize, Clone)]
struct GenerateContentRequest {
    contents: Vec<Content>,
    #[serde(rename = "systemInstruction", skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Content>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<GeminiTool>>,
    #[serde(rename = "toolConfig", skip_serializing_if = "Option::is_none")]
    tool_config: Option<GeminiToolConfig>,
    #[serde(rename = "generationConfig")]
    generation_config: GenerationConfig,
}

#[derive(Debug, Serialize, Clone)]
struct GeminiTool {
    #[serde(rename = "functionDeclarations")]
    function_declarations: Vec<Value>,
}

#[derive(Debug, Serialize, Clone)]
struct GeminiToolConfig {
    #[serde(rename = "functionCallingConfig")]
    function_calling_config: GeminiFunctionCallingConfig,
}

#[derive(Debug, Serialize, Clone)]
struct GeminiFunctionCallingConfig {
    mode: &'static str,
}

#[derive(Debug, Serialize)]
struct InternalGenerateContentEnvelope {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_prompt_id: Option<String>,
    request: InternalGenerateContentRequest,
}

/// Nested request payload for cloudcode-pa's code assist APIs.
#[derive(Debug, Serialize)]
struct InternalGenerateContentRequest {
    contents: Vec<Content>,
    #[serde(rename = "systemInstruction", skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Content>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<GeminiTool>>,
    #[serde(rename = "toolConfig", skip_serializing_if = "Option::is_none")]
    tool_config: Option<GeminiToolConfig>,
    #[serde(rename = "generationConfig", skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
}

#[derive(Debug, Serialize, Clone)]
struct Content {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<Part>,
}

#[derive(Debug, Serialize, Clone)]
#[serde(untagged)]
enum Part {
    Text {
        text: String,
    },
    ThoughtText {
        text: String,
        thought: bool,
        #[serde(rename = "thoughtSignature", skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ThoughtSignatureOnly {
        #[serde(rename = "thoughtSignature")]
        thought_signature: String,
    },
    Inline {
        inline_data: InlineData,
    },
    FunctionCall {
        #[serde(rename = "functionCall")]
        function_call: GeminiFunctionCall,
        #[serde(rename = "thoughtSignature", skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    FunctionResponse {
        #[serde(rename = "functionResponse")]
        function_response: GeminiFunctionResponse,
    },
}

impl Part {
    fn text(s: impl Into<String>) -> Self {
        Part::Text { text: s.into() }
    }
}

#[derive(Debug, Serialize, Clone)]
struct GeminiFunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    args: Value,
}

#[derive(Debug, Serialize, Clone)]
struct GeminiFunctionResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    response: Value,
}

#[derive(Debug, Serialize, Clone)]
struct InlineData {
    mime_type: String,
    data: String,
}

/// Build Gemini Parts from a message content string.
/// If the content contains [IMAGE:data:...] markers (already normalized by the
/// multimodal pipeline), they are extracted as inline_data parts. The remaining
/// text becomes a text part. Falls back to a single text part if no markers.
fn build_parts(content: &str) -> Vec<Part> {
    let (text, image_refs) = crate::multimodal::parse_user_message_image_refs(content);
    let mut parts = Vec::new();
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        parts.push(Part::text(trimmed));
    }
    for uri in &image_refs {
        if let Some(rest) = uri.strip_prefix("data:")
            && let Some((mime, after_semi)) = rest.split_once(';')
            && let Some(b64) = after_semi.strip_prefix("base64,")
        {
            parts.push(Part::Inline {
                inline_data: InlineData {
                    mime_type: mime.to_string(),
                    data: b64.to_string(),
                },
            });
        }
    }
    if parts.is_empty() {
        parts.push(Part::text(content));
    }
    parts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeminiThinkingProfile {
    /// Gemini 2.5 models use `thinkingBudget`. Flash / Flash-Lite accept `0`
    /// to disable thinking; Pro requires a positive minimum budget (`128`).
    Budget { min_budget: u32 },
    /// Gemini 3/4+ models use `thinkingLevel`. Only allowlisted Flash /
    /// Flash-Lite variants accept `"minimal"`; models that reject `"minimal"`
    /// (including Gemini 4, `gemini-3.8-flash`, and Gemini 3 Pro) fall back to
    /// `"low"`.
    Level { supports_minimal: bool },
}

impl GeminiThinkingProfile {
    fn for_model(model: &str) -> Self {
        let trimmed = model.trim();
        let bare = trimmed
            .strip_prefix("models/")
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if bare.contains("2.5") {
            let min_budget = if bare.contains("pro") { 128 } else { 0 };
            return Self::Budget { min_budget };
        }
        let supports_minimal = bare.starts_with("gemini-3-flash")
            || bare.starts_with("gemini-3.1-flash")
            || bare.starts_with("gemini-3.5-flash")
            || bare.starts_with("gemini-3.6-flash")
            || bare.starts_with("gemini-3.7-flash");
        Self::Level { supports_minimal }
    }

    fn clamp_level(self, level: &'static str) -> &'static str {
        if level == "minimal" && self.lowest_level() != "minimal" {
            self.lowest_level()
        } else {
            level
        }
    }

    fn lowest_level(self) -> &'static str {
        match self {
            Self::Level {
                supports_minimal: true,
            } => "minimal",
            _ => "low",
        }
    }
}

#[derive(Debug, Serialize, Clone)]
struct ThinkingConfig {
    #[serde(rename = "includeThoughts", skip_serializing_if = "Option::is_none")]
    include_thoughts: Option<bool>,
    #[serde(rename = "thinkingLevel", skip_serializing_if = "Option::is_none")]
    thinking_level: Option<String>,
    #[serde(rename = "thinkingBudget", skip_serializing_if = "Option::is_none")]
    thinking_budget: Option<u32>,
}

#[derive(Debug, Serialize, Clone)]
struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: u32,
    #[serde(rename = "thinkingConfig", skip_serializing_if = "Option::is_none")]
    thinking_config: Option<ThinkingConfig>,
}

#[derive(Debug, Deserialize)]
struct GenerateContentResponse {
    candidates: Option<Vec<Candidate>>,
    error: Option<ApiError>,
    #[serde(default)]
    response: Option<Box<GenerateContentResponse>>,
    #[serde(default, rename = "usageMetadata")]
    usage_metadata: Option<GeminiUsageMetadata>,
}

enum GeminiGenerateReply {
    Completed(ProviderChatResponse),
    Stream(reqwest::Response),
    Rejected(reqwest::StatusCode, String),
}

#[derive(Debug, thiserror::Error)]
#[error("Gemini API error ({status}): {body}")]
struct GeminiHttpRejection {
    status: reqwest::StatusCode,
    body: String,
}

impl crate::dispatch::accounting::ObserveRejectedStringWire for GenerateContentResponse {
    fn observe_rejected_usage(wire: &serde_json::Value) {
        use crate::dispatch::InvalidUsageReason;
        use crate::dispatch::accounting::{observe_invalid_string_usage, observe_string_usage};

        let inner_usage = wire
            .get("error")
            .is_none_or(serde_json::Value::is_null)
            .then(|| wire.get("response")?.get("usageMetadata"))
            .flatten()
            .filter(|usage| !usage.is_null());
        let Some(raw) = inner_usage
            .or_else(|| wire.get("usageMetadata"))
            .filter(|usage| !usage.is_null())
        else {
            return;
        };
        let mut malformed = !raw.is_object();
        let mut counter = |field: &str| {
            raw.get(field).and_then(|value| {
                let count = value.as_u64();
                malformed |= count.is_none();
                count
            })
        };
        // Recover each valid dimension independently, then apply the same
        // Gemini token semantics as on success without accepting bad counters.
        let metadata = GeminiUsageMetadata {
            prompt_token_count: counter("promptTokenCount"),
            candidates_token_count: counter("candidatesTokenCount"),
            cached_content_token_count: counter("cachedContentTokenCount"),
            thoughts_token_count: counter("thoughtsTokenCount"),
            total_token_count: counter("totalTokenCount"),
        };
        let output_overflow = metadata
            .candidates_token_count
            .unwrap_or(0)
            .checked_add(metadata.thoughts_token_count.unwrap_or(0))
            .is_none();
        let usage = GeminiModelProvider::token_usage_from_metadata(metadata);
        if output_overflow {
            let mut observed = usage.unwrap_or_default();
            observed.output_tokens = None;
            observe_invalid_string_usage(observed, InvalidUsageReason::TotalOverflow);
        } else if malformed {
            observe_invalid_string_usage(
                usage.unwrap_or_default(),
                InvalidUsageReason::MalformedUsage,
            );
        } else {
            observe_string_usage(usage);
        }
    }
}

#[derive(Debug, Deserialize)]
struct GeminiUsageMetadata {
    #[serde(default, rename = "promptTokenCount")]
    prompt_token_count: Option<u64>,
    #[serde(default, rename = "candidatesTokenCount")]
    candidates_token_count: Option<u64>,
    #[serde(default, rename = "cachedContentTokenCount")]
    cached_content_token_count: Option<u64>,
    #[serde(default, rename = "thoughtsTokenCount")]
    thoughts_token_count: Option<u64>,
    #[serde(default, rename = "totalTokenCount")]
    total_token_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Candidate {
    #[serde(default)]
    content: Option<CandidateContent>,
    #[serde(default, rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CandidateContent {
    #[serde(default)]
    parts: Vec<ResponsePart>,
}

#[derive(Debug, Deserialize)]
struct GeminiFunctionCallResponse {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    args: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ResponsePart {
    #[serde(default)]
    text: Option<String>,
    /// Thinking models (e.g. gemini-3-pro-preview, gemini-4-*) mark reasoning parts with `thought: true`.
    #[serde(default)]
    thought: bool,
    /// Encrypted reasoning state that must round-trip on follow-up turns and tool calls.
    #[serde(default, rename = "thoughtSignature")]
    thought_signature: Option<String>,
    /// Native function call emitted by Gemini.
    #[serde(default, rename = "functionCall")]
    function_call: Option<GeminiFunctionCallResponse>,
}

struct ParsedCandidateOutput {
    text: Option<String>,
    tool_calls: Vec<ProviderToolCall>,
    reasoning_content: Option<String>,
}

impl CandidateContent {
    #[cfg(test)]
    fn effective_text(self) -> Option<String> {
        let mut answer_parts: Vec<String> = Vec::new();
        let mut first_thinking: Option<String> = None;

        for part in self.parts {
            if let Some(text) = part.text {
                if text.is_empty() {
                    continue;
                }
                if !part.thought {
                    answer_parts.push(text);
                } else if first_thinking.is_none() {
                    first_thinking = Some(text);
                }
            }
        }

        if answer_parts.is_empty() {
            first_thinking
        } else {
            Some(answer_parts.join(""))
        }
    }

    fn into_parsed_output(self) -> ParsedCandidateOutput {
        let mut answer_parts: Vec<String> = Vec::new();
        let mut first_thinking: Option<String> = None;
        let mut tool_calls: Vec<ProviderToolCall> = Vec::new();
        let mut thought_blocks: Vec<ReplayThoughtBlock> = Vec::new();
        let mut last_thought_signature: Option<String> = None;

        for part in self.parts {
            let part_sig = part
                .thought_signature
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            if let Some(fc) = part.function_call {
                let effective_sig = part_sig.or_else(|| last_thought_signature.clone());
                let id = fc
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let args = fc.args.unwrap_or_else(|| Value::Object(Map::new()));
                let arguments = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                tool_calls.push(ProviderToolCall {
                    id,
                    name: fc.name,
                    arguments,
                    extra_content: wrap_tool_thought_signature(effective_sig),
                });
                continue;
            }

            if part.thought {
                if part_sig.is_some() {
                    last_thought_signature.clone_from(&part_sig);
                }
                let text = part.text.filter(|t| !t.is_empty());
                if first_thinking.is_none() {
                    first_thinking.clone_from(&text);
                }
                thought_blocks.push(ReplayThoughtBlock {
                    text,
                    signature: part_sig,
                });
                continue;
            }

            if let Some(sig) = part_sig {
                last_thought_signature = Some(sig.clone());
                thought_blocks.push(ReplayThoughtBlock {
                    text: None,
                    signature: Some(sig),
                });
            }

            if let Some(text) = part.text
                && !text.is_empty()
            {
                answer_parts.push(text);
            }
        }

        let text = if !answer_parts.is_empty() {
            Some(answer_parts.join(""))
        } else if tool_calls.is_empty() {
            first_thinking
        } else {
            None
        };

        ParsedCandidateOutput {
            text,
            tool_calls,
            reasoning_content: encode_replay_thoughts(&thought_blocks),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ApiError {
    message: String,
}

impl GenerateContentResponse {
    /// cloudcode-pa wraps the actual response under `response`.
    fn into_effective_response(self) -> Self {
        match self {
            Self {
                response: Some(mut inner),
                usage_metadata,
                ..
            } => {
                if inner.usage_metadata.is_none() {
                    inner.usage_metadata = usage_metadata;
                }
                *inner
            }
            other => other,
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// GEMINI CLI TOKEN STRUCTURES
// ══════════════════════════════════════════════════════════════════════════════

/// OAuth token stored by Gemini CLI in `~/.gemini/oauth_creds.json`
#[derive(Debug, Deserialize)]
struct GeminiCliOAuthCreds {
    access_token: Option<String>,
    #[serde(alias = "idToken")]
    id_token: Option<String>,
    refresh_token: Option<String>,
    #[serde(alias = "clientId")]
    client_id: Option<String>,
    #[serde(alias = "clientSecret")]
    client_secret: Option<String>,
    /// Unix milliseconds expiry (used by newer Gemini CLI versions).
    #[serde(alias = "expiryDate")]
    expiry_date: Option<i64>,
    /// RFC 3339 expiry string (used by older Gemini CLI versions).
    expiry: Option<String>,
}

// ══════════════════════════════════════════════════════════════════════════════
// GEMINI CLI OAUTH CONSTANTS
// ══════════════════════════════════════════════════════════════════════════════

/// Google OAuth token endpoint.
const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

/// Internal API endpoint used by Gemini CLI for OAuth users.
/// See: <https://github.com/google-gemini/gemini-cli/issues/19200>
const CLOUDCODE_PA_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com/v1internal";

/// loadCodeAssist endpoint for resolving the project ID.
const LOAD_CODE_ASSIST_ENDPOINT: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";

/// A `loadCodeAssist` project reference: a bare id string, or an object
/// carrying `id` / `projectId`. Google returns either shape depending on
/// whether the account already has an onboarded project.
#[derive(Deserialize)]
#[serde(untagged)]
enum ProjectRef {
    Id(String),
    Object {
        #[serde(alias = "projectId")]
        id: Option<String>,
    },
}

impl ProjectRef {
    fn into_id(self) -> Option<String> {
        match self {
            Self::Id(id) => Some(id),
            Self::Object { id } => id,
        }
        .filter(|p| !p.trim().is_empty())
    }
}

#[derive(Deserialize)]
struct LoadCodeAssistResponse {
    #[serde(rename = "cloudaicompanionProject")]
    cloudaicompanion_project: Option<ProjectRef>,
    #[serde(rename = "currentCloudaicompanionProject")]
    current_cloudaicompanion_project: Option<ProjectRef>,
}

impl LoadCodeAssistResponse {
    fn resolve_project_id(self) -> Option<String> {
        self.cloudaicompanion_project
            .and_then(ProjectRef::into_id)
            .or_else(|| {
                self.current_cloudaicompanion_project
                    .and_then(ProjectRef::into_id)
            })
    }
}

/// Google AI Studio's Gemini endpoint.
pub(crate) const BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

// ══════════════════════════════════════════════════════════════════════════════
// TOKEN REFRESH
// ══════════════════════════════════════════════════════════════════════════════

/// Result of a successful token refresh.
struct RefreshedToken {
    access_token: String,
    /// Expiry as unix millis (computed from `expires_in` seconds in the response).
    expiry_millis: Option<i64>,
}

fn refresh_gemini_cli_token(
    refresh_token: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
) -> anyhow::Result<RefreshedToken> {
    crate::run_blocking_http_safely(|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());

        let form = build_oauth_refresh_form(refresh_token, client_id, client_secret);

        let response = client
            .post(GOOGLE_TOKEN_ENDPOINT)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .map_err(|error| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "oauth_provider": "gemini_cli",
                            "phase": "refresh_request",
                            "error": format!("{}", error),
                        })),
                    "gemini: CLI OAuth refresh request failed"
                );
                anyhow::Error::msg(format!("Gemini CLI OAuth refresh request failed: {error}"))
            })?;

        let status = response.status();
        let body = response
            .text()
            .unwrap_or_else(|_| "<failed to read response body>".to_string());

        if !status.is_success() {
            anyhow::bail!("Gemini CLI OAuth refresh failed (HTTP {status}): {body}");
        }

        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: Option<String>,
            expires_in: Option<i64>,
        }

        let parsed: TokenResponse = serde_json::from_str(&body).map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"oauth_provider": "gemini_cli"})),
                "gemini: CLI OAuth refresh response is not valid JSON"
            );
            anyhow::Error::msg("Gemini CLI OAuth refresh response is not valid JSON")
        })?;

        let access_token = parsed
            .access_token
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "oauth_provider": "gemini_cli",
                            "missing": "access_token",
                        })),
                    "gemini: CLI OAuth refresh missing access_token"
                );
                anyhow::Error::msg("Gemini CLI OAuth refresh response missing access_token")
            })?;

        let expiry_millis = parsed.expires_in.and_then(|secs| {
            let now_millis = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())?;
            now_millis.checked_add(secs.checked_mul(1000)?)
        });

        Ok(RefreshedToken {
            access_token,
            expiry_millis,
        })
    })
}

fn build_oauth_refresh_form(
    refresh_token: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut form = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
    ];
    if let Some(id) = client_id.and_then(GeminiModelProvider::normalize_non_empty) {
        form.push(("client_id", id));
    }
    if let Some(secret) = client_secret.and_then(GeminiModelProvider::normalize_non_empty) {
        form.push(("client_secret", secret));
    }
    form
}

fn extract_client_id_from_id_token(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;

    #[derive(Deserialize)]
    struct IdTokenClaims {
        aud: Option<String>,
        azp: Option<String>,
    }

    let claims: IdTokenClaims = serde_json::from_slice(&decoded).ok()?;
    claims
        .aud
        .as_deref()
        .and_then(GeminiModelProvider::normalize_non_empty)
        .or_else(|| {
            claims
                .azp
                .as_deref()
                .and_then(GeminiModelProvider::normalize_non_empty)
        })
}

/// Async version of token refresh for use during runtime (inside tokio context).
async fn refresh_gemini_cli_token_async(
    refresh_token: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
) -> anyhow::Result<RefreshedToken> {
    let refresh_token = refresh_token.to_string();
    let client_id = client_id.map(str::to_string);
    let client_secret = client_secret.map(str::to_string);
    tokio::task::spawn_blocking(move || {
        refresh_gemini_cli_token(
            &refresh_token,
            client_id.as_deref(),
            client_secret.as_deref(),
        )
    })
    .await
    .map_err(|e| {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "oauth_provider": "gemini_cli",
                    "phase": "task_join",
                    "error": format!("{}", e),
                })),
            "gemini: token refresh task panicked"
        );
        anyhow::Error::msg(format!("Token refresh task panicked: {e}"))
    })?
}

/// Typed builder for [`GeminiModelProvider`].
///
/// Only `alias` is required; every credential input is optional and layered
/// at [`Self::build`] time in this order:
///   1. Explicit API key from [`Self::api_key`]
///   2. Managed OAuth via [`Self::managed_auth`] (when wired and the
///      profile exists)
///   3. CLI OAuth tokens from `~/.gemini/oauth_creds.json`
#[must_use]
pub struct GeminiBuilder {
    alias: String,
    base_url: Option<String>,
    api_mode: Option<GeminiApiMode>,
    oauth_mode: GeminiOAuthMode,
    max_output_tokens: u32,
    timeout_secs: Option<u64>,
    extra_headers: HashMap<String, String>,
    provider_extra: Option<Value>,
    reasoning_effort: Option<String>,
    think: Option<bool>,
    vision_enabled: bool,
    native_tools_enabled: bool,
    replay_assistant_reasoning: bool,
    api_key: Option<String>,
    auth_service: Option<AuthService>,
    profile_override: Option<String>,
    oauth_project_seed: Option<String>,
    oauth_client_id: Option<String>,
    oauth_client_secret: Option<String>,
}

impl GeminiBuilder {
    /// Override the public Gemini API base URL (defaults to
    /// `https://generativelanguage.googleapis.com/v1beta`).
    pub fn base_url(mut self, url: Option<&str>) -> Self {
        self.base_url = url
            .and_then(GeminiModelProvider::normalize_non_empty)
            .map(|u| u.trim_end_matches('/').to_string());
        self
    }

    /// Select the wire API surface (`generate_content` default or `interactions`).
    pub fn api_mode(mut self, mode: Option<GeminiApiMode>) -> Self {
        self.api_mode = mode;
        self
    }

    /// Select the OAuth flow mode (`code_assist` default or `per_user_quota`).
    pub fn oauth_mode(mut self, mode: Option<GeminiOAuthMode>) -> Self {
        self.oauth_mode = mode.unwrap_or_default();
        self
    }
    /// Use a positive output token cap, or the Gemini adapter's default.
    pub fn max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_output_tokens = max_tokens
            .filter(|&limit| limit > 0)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        self
    }

    /// Override the HTTP request timeout with a positive number of seconds.
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        if secs > 0 {
            self.timeout_secs = Some(secs);
        }
        self
    }

    /// Extra HTTP headers attached to every outbound Gemini request.
    pub fn extra_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.extra_headers = headers;
        self
    }

    /// Extra top-level JSON parameters merged into outbound request bodies.
    pub fn provider_extra(mut self, extra: Option<Value>) -> Self {
        self.provider_extra = extra;
        self
    }

    /// Default reasoning effort / thinking level (`minimal`, `low`, `medium`, `high`).
    pub fn reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort
            .as_deref()
            .and_then(GeminiModelProvider::normalize_non_empty);
        self
    }

    /// Explicit thinking toggle (`Some(false)` disables thinking).
    pub fn think(mut self, think: Option<bool>) -> Self {
        self.think = think;
        self
    }

    /// Override vision capability advertisement (defaults to `true`).
    pub fn vision_enabled(mut self, enabled: Option<bool>) -> Self {
        if let Some(v) = enabled {
            self.vision_enabled = v;
        }
        self
    }

    /// Override native tool calling capability (defaults to `true`).
    pub fn native_tools_enabled(mut self, enabled: Option<bool>) -> Self {
        if let Some(v) = enabled {
            self.native_tools_enabled = v;
        }
        self
    }

    /// Override whether stored assistant `reasoning_content` thought blocks are
    /// replayed on follow-up turns (defaults to `true`).
    ///
    /// Per-call `thoughtSignature` metadata attached to `functionCall` parts
    /// (`extra_content.google.thought_signature`) is always preserved because
    /// Gemini 3/4+ requires those signatures to continue multi-turn tool calls.
    pub fn replay_assistant_reasoning(mut self, replay: Option<bool>) -> Self {
        if let Some(v) = replay {
            self.replay_assistant_reasoning = v;
        }
        self
    }

    /// Explicit API key (from `[providers.models.gemini.<alias>] api_key`).
    /// When set (and non-empty after trimming), takes precedence over every
    /// OAuth path.
    pub fn api_key(mut self, key: Option<&str>) -> Self {
        self.api_key = key.map(str::to_string);
        self
    }

    /// Wire up managed OAuth via the shared [`AuthService`], with an
    /// optional profile override. When set and no explicit API key is
    /// provided, the builder probes the service at build time; if a
    /// managed profile exists, the resulting provider uses managed OAuth
    /// instead of falling through to the CLI creds.
    pub fn managed_auth(
        mut self,
        auth_service: AuthService,
        profile_override: Option<String>,
    ) -> Self {
        self.auth_service = Some(auth_service);
        self.profile_override = profile_override;
        self
    }

    /// Seed value for the OAuth project resolution cache.
    pub fn oauth_project_seed(mut self, seed: Option<String>) -> Self {
        self.oauth_project_seed = seed;
        self
    }

    /// Override the OAuth client credentials (defaults to the Gemini CLI
    /// public client when unset).
    pub fn oauth_client(
        mut self,
        client_id: Option<String>,
        client_secret: Option<String>,
    ) -> Self {
        self.oauth_client_id = client_id;
        self.oauth_client_secret = client_secret;
        self
    }

    /// Resolve the credential layers and finalize the provider.
    pub fn build(self) -> GeminiModelProvider {
        let oauth_cred_paths = GeminiModelProvider::discover_oauth_cred_paths();

        // Layer 1 — explicit API key.
        let explicit_key = self
            .api_key
            .as_deref()
            .and_then(GeminiModelProvider::normalize_non_empty)
            .map(GeminiAuth::ExplicitKey);

        // Layer 3 — CLI OAuth fallback. Used both when no managed service is
        // wired at all, and when a managed service was wired but no profile
        // was found on disk.
        let load_cli_oauth = || {
            GeminiModelProvider::try_load_gemini_cli_token(oauth_cred_paths.first())
                .map(|state| GeminiAuth::OAuthToken(Arc::new(tokio::sync::Mutex::new(state))))
        };

        // Layer 2 — managed OAuth (only probed when an AuthService is wired
        // and no explicit key beat it).
        let (auth, use_managed) = match (explicit_key, self.auth_service.as_ref()) {
            (Some(a), _) => (Some(a), false),
            (None, Some(service)) => {
                let profile = self.profile_override.clone();
                let has_managed = std::thread::scope(|s| {
                    let service = service.clone();
                    s.spawn(move || {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .ok()?;
                        rt.block_on(async {
                            service
                                .get_gemini_profile(profile.as_deref())
                                .await
                                .ok()
                                .flatten()
                        })
                    })
                    .join()
                    .ok()
                    .flatten()
                    .is_some()
                });
                if has_managed {
                    (Some(GeminiAuth::ManagedOAuth), true)
                } else {
                    (load_cli_oauth(), false)
                }
            }
            (None, None) => (load_cli_oauth(), false),
        };

        GeminiModelProvider {
            alias: self.alias,
            base_url: self.base_url.unwrap_or_else(|| BASE_URL.to_string()),
            api_mode: self.api_mode,
            oauth_mode: self.oauth_mode,
            max_output_tokens: self.max_output_tokens,
            timeout_secs: self.timeout_secs.unwrap_or(BASELINE_TIMEOUT_SECS),
            extra_headers: self.extra_headers,
            provider_extra: self.provider_extra,
            reasoning_effort: self.reasoning_effort,
            think: self.think,
            vision_enabled: self.vision_enabled,
            native_tools_enabled: self.native_tools_enabled,
            replay_assistant_reasoning: self.replay_assistant_reasoning,
            schema_cache: Arc::new(SchemaCleanCache::new()),
            auth,
            oauth_project: Arc::new(tokio::sync::Mutex::new(None)),
            oauth_project_seed: self.oauth_project_seed,
            oauth_cred_paths,
            oauth_index: Arc::new(tokio::sync::Mutex::new(0)),
            auth_service: if use_managed { self.auth_service } else { None },
            auth_profile_override: self.profile_override,
            oauth_client_id: self.oauth_client_id,
            oauth_client_secret: self.oauth_client_secret,
        }
    }
}

impl GeminiModelProvider {
    /// Entry point for constructing a Gemini provider. Only `alias` is
    /// required; layer optional credential inputs onto the returned
    /// [`GeminiBuilder`].
    ///
    /// Authentication priority (evaluated at build time):
    /// 1. Explicit API key ([`GeminiBuilder::api_key`], from
    ///    `[providers.models.gemini.<alias>] api_key`)
    /// 2. Managed OAuth via [`GeminiBuilder::managed_auth`], when wired
    ///    and a profile exists
    /// 3. Gemini CLI OAuth tokens (`~/.gemini/oauth_creds.json`)
    pub fn builder(alias: &str) -> GeminiBuilder {
        GeminiBuilder {
            alias: alias.to_string(),
            base_url: None,
            api_mode: None,
            oauth_mode: GeminiOAuthMode::default(),
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            timeout_secs: None,
            extra_headers: HashMap::new(),
            provider_extra: None,
            reasoning_effort: None,
            think: None,
            vision_enabled: true,
            native_tools_enabled: true,
            replay_assistant_reasoning: true,
            api_key: None,
            auth_service: None,
            profile_override: None,
            oauth_project_seed: None,
            oauth_client_id: None,
            oauth_client_secret: None,
        }
    }

    fn normalize_non_empty(value: &str) -> Option<String> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn load_gemini_cli_creds(creds_path: &PathBuf) -> Option<GeminiCliOAuthCreds> {
        if !creds_path.exists() {
            return None;
        }
        let content = std::fs::read_to_string(creds_path).ok()?;
        serde_json::from_str(&content).ok()
    }

    fn discover_oauth_cred_paths() -> Vec<PathBuf> {
        let home = match UserDirs::new() {
            Some(u) => u.home_dir().to_path_buf(),
            None => return Vec::new(),
        };

        let mut paths = Vec::new();

        let primary = home.join(".gemini").join("oauth_creds.json");
        if primary.exists() {
            paths.push(primary);
        }

        if let Ok(entries) = std::fs::read_dir(&home) {
            let mut extras: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with(".gemini-") && name.ends_with("-home") {
                        let path = e.path().join(".gemini").join("oauth_creds.json");
                        if path.exists() {
                            return Some(path);
                        }
                    }
                    None
                })
                .collect();
            extras.sort();
            paths.extend(extras);
        }

        paths
    }

    /// Try to load OAuth credentials from Gemini CLI's cached credentials.
    /// Location: `~/.gemini/oauth_creds.json`
    /// Returns the full `OAuthTokenState` so the model_provider can refresh at runtime.
    fn try_load_gemini_cli_token(path: Option<&PathBuf>) -> Option<OAuthTokenState> {
        let creds = Self::load_gemini_cli_creds(path?)?;

        // Determine expiry in millis: prefer expiry_date over expiry (RFC 3339)
        let expiry_millis = creds.expiry_date.or_else(|| {
            creds.expiry.as_deref().and_then(|expiry| {
                chrono::DateTime::parse_from_rfc3339(expiry)
                    .ok()
                    .map(|dt| dt.timestamp_millis())
            })
        });

        let access_token = creds
            .access_token
            .and_then(|token| Self::normalize_non_empty(&token))?;

        let id_token_client_id = creds
            .id_token
            .as_deref()
            .and_then(extract_client_id_from_id_token);

        let client_id = creds
            .client_id
            .as_deref()
            .and_then(Self::normalize_non_empty)
            .or(id_token_client_id);
        let client_secret = creds
            .client_secret
            .as_deref()
            .and_then(Self::normalize_non_empty);

        Some(OAuthTokenState {
            access_token,
            refresh_token: creds.refresh_token,
            client_id,
            client_secret,
            expiry_millis,
        })
    }

    /// Check if Gemini CLI is configured and has valid credentials
    pub fn has_cli_credentials() -> bool {
        Self::discover_oauth_cred_paths().iter().any(|path| {
            Self::load_gemini_cli_creds(path)
                .and_then(|creds| {
                    creds
                        .access_token
                        .as_deref()
                        .and_then(Self::normalize_non_empty)
                })
                .is_some()
        })
    }

    /// Check if any Gemini authentication is available via the Gemini CLI
    /// OAuth credential cache. Per-alias config-supplied keys are tracked
    /// separately on the constructed provider, so this helper no longer
    /// reads process env.
    pub fn has_any_auth() -> bool {
        Self::has_cli_credentials()
    }

    /// Get authentication source description for diagnostics.
    /// Uses the stored enum variant — no env var re-reading at call time.
    pub fn auth_source(&self) -> &'static str {
        match self.auth.as_ref() {
            Some(GeminiAuth::ExplicitKey(_)) => "config",
            Some(GeminiAuth::OAuthToken(_)) => "Gemini CLI OAuth",
            Some(GeminiAuth::ManagedOAuth) => "auth-profiles",
            None => "none",
        }
    }

    /// Get a valid OAuth access token, refreshing if expired.
    /// Adds a 60-second buffer before actual expiry to avoid edge-case failures.
    async fn get_valid_oauth_token(
        state: &Arc<tokio::sync::Mutex<OAuthTokenState>>,
    ) -> anyhow::Result<String> {
        let mut guard = state.lock().await;

        let now_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(i64::MAX);

        // Refresh if expiry is unknown, already expired, or within 60s of expiry.
        let needs_refresh = guard
            .expiry_millis
            .is_none_or(|exp| exp <= now_millis.saturating_add(60_000));

        if needs_refresh {
            if let Some(ref refresh_token) = guard.refresh_token {
                let refreshed = refresh_gemini_cli_token_async(
                    refresh_token,
                    guard.client_id.as_deref(),
                    guard.client_secret.as_deref(),
                )
                .await?;
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "Gemini CLI OAuth token refreshed successfully (runtime)"
                );
                guard.access_token = refreshed.access_token;
                guard.expiry_millis = refreshed.expiry_millis;
            } else {
                anyhow::bail!(
                    "Gemini CLI OAuth token expired and no refresh_token available — re-run `gemini` to authenticate"
                );
            }
        }

        Ok(guard.access_token.clone())
    }

    /// Rotate to the next available OAuth credentials file and swap state.
    /// Returns `true` when rotation succeeded.
    async fn rotate_oauth_credential(
        &self,
        state: &Arc<tokio::sync::Mutex<OAuthTokenState>>,
    ) -> bool {
        if self.oauth_cred_paths.len() <= 1 {
            return false;
        }

        let mut idx = self.oauth_index.lock().await;
        let start = *idx;

        loop {
            let next = (*idx + 1) % self.oauth_cred_paths.len();
            *idx = next;

            if next == start {
                return false;
            }

            if let Some(next_state) =
                Self::try_load_gemini_cli_token(self.oauth_cred_paths.get(next))
            {
                {
                    let mut guard = state.lock().await;
                    *guard = next_state;
                }
                {
                    let mut cached_project = self.oauth_project.lock().await;
                    *cached_project = None;
                }
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "Gemini OAuth: rotated credential to {}",
                        self.oauth_cred_paths[next].display()
                    )
                );
                return true;
            }
        }
    }

    fn format_model_name(model: &str) -> String {
        if model.starts_with("models/") {
            model.to_string()
        } else {
            format!("models/{model}")
        }
    }

    fn format_internal_model_name(model: &str) -> String {
        model.strip_prefix("models/").unwrap_or(model).to_string()
    }

    #[cfg(test)]
    fn build_generate_content_url(model: &str, auth: &GeminiAuth) -> String {
        Self::build_generate_content_url_with_base(BASE_URL, model, auth, false)
    }

    fn build_generate_content_url_with_base(
        base_url: &str,
        model: &str,
        auth: &GeminiAuth,
        stream: bool,
    ) -> String {
        let url = match auth {
            GeminiAuth::OAuthToken(_) | GeminiAuth::ManagedOAuth => {
                // OAuth tokens are scoped for the internal Code Assist API.
                // The model is passed in the request body, not the URL path.
                #[cfg(test)]
                if let Ok(url) = tests::TEST_CLOUDCODE_BASE_URL.try_with(|test_base| {
                    if stream {
                        format!("{test_base}:streamGenerateContent?alt=sse")
                    } else {
                        format!("{test_base}:generateContent")
                    }
                }) {
                    return url;
                }
                if stream {
                    format!("{CLOUDCODE_PA_ENDPOINT}:streamGenerateContent?alt=sse")
                } else {
                    format!("{CLOUDCODE_PA_ENDPOINT}:generateContent")
                }
            }
            _ => {
                let base = base_url.trim_end_matches('/');
                let model_name = Self::format_model_name(model);
                #[cfg(test)]
                if let Ok(url) = tests::TEST_BASE_URL.try_with(|test_base| {
                    if stream {
                        format!("{test_base}/{model_name}:streamGenerateContent?alt=sse")
                    } else {
                        format!("{test_base}/{model_name}:generateContent")
                    }
                }) {
                    return url;
                }
                if stream {
                    format!("{base}/{model_name}:streamGenerateContent?alt=sse")
                } else {
                    format!("{base}/{model_name}:generateContent")
                }
            }
        };
        #[cfg(test)]
        if let Ok(origin) = GENERATE_CONTENT_TEST_ORIGIN.try_with(Clone::clone) {
            let mut rewritten = reqwest::Url::parse(&url).expect("canonical Gemini URL");
            rewritten
                .set_scheme(origin.scheme())
                .expect("fixture scheme");
            rewritten.set_host(origin.host_str()).expect("fixture host");
            rewritten.set_port(origin.port()).expect("fixture port");
            return rewritten.into();
        }
        url
    }

    fn build_interactions_url(&self, is_per_user_quota: bool) -> String {
        let base = self.base_url.trim_end_matches('/');
        if is_per_user_quota {
            format!("{base}/interactions:createPerUserQuota")
        } else {
            format!("{base}/interactions")
        }
    }

    /// True when the configured API mode or OAuth mode routes through the
    /// Gemini Interactions API.
    fn uses_interactions_api_by_config(&self) -> bool {
        self.api_mode == Some(GeminiApiMode::Interactions)
            || (self.oauth_mode == GeminiOAuthMode::PerUserQuota
                && matches!(self.auth, Some(GeminiAuth::ManagedOAuth)))
    }

    fn http_client(&self) -> Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
            "model_provider.gemini",
            self.timeout_secs,
            10,
        )
    }

    fn stream_http_client(&self) -> Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_read_timeout(
            "model_provider.gemini",
            self.timeout_secs.max(MIN_STREAM_IDLE_TIMEOUT_SECS),
            10,
        )
    }

    fn apply_extra_headers(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        for (name, value) in &self.extra_headers {
            if let (Ok(hname), Ok(hval)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                req = req.header(hname, hval);
            }
        }
        req
    }

    fn clean_tool_schemas(&self, tools: &[ToolSpec]) -> Vec<Value> {
        tools
            .iter()
            .map(|spec| {
                let cleaned = self
                    .schema_cache
                    .clean_shared(&spec.parameters, CleaningStrategy::Gemini);
                (*cleaned).clone()
            })
            .collect()
    }

    fn resolve_thinking_for_generate_content(
        &self,
        model: &str,
        thinking: Option<NativeThinkingParams>,
    ) -> Option<ThinkingConfig> {
        let profile = GeminiThinkingProfile::for_model(model);

        if self.think == Some(false) {
            return Some(match profile {
                GeminiThinkingProfile::Budget { min_budget } => ThinkingConfig {
                    include_thoughts: Some(false),
                    thinking_level: None,
                    thinking_budget: Some(min_budget),
                },
                GeminiThinkingProfile::Level { .. } => ThinkingConfig {
                    include_thoughts: Some(false),
                    thinking_level: Some(profile.lowest_level().to_string()),
                    thinking_budget: None,
                },
            });
        }

        let effort = self
            .reasoning_effort
            .as_deref()
            .map(Self::normalize_thinking_level);

        if let Some(params) = thinking {
            let include_thoughts = match params.display {
                Some(ThinkingDisplay::Omitted) => Some(false),
                _ => Some(true),
            };
            return Some(match profile {
                GeminiThinkingProfile::Budget { min_budget } => ThinkingConfig {
                    include_thoughts,
                    thinking_level: None,
                    thinking_budget: Some(params.budget_tokens.max(min_budget)),
                },
                GeminiThinkingProfile::Level { .. } => {
                    let level =
                        profile.clamp_level(effort.unwrap_or_else(|| {
                            Self::budget_to_thinking_level(params.budget_tokens)
                        }));
                    ThinkingConfig {
                        include_thoughts,
                        thinking_level: Some(level.to_string()),
                        thinking_budget: None,
                    }
                }
            });
        }

        if let Some(level) = effort {
            return Some(match profile {
                GeminiThinkingProfile::Budget { min_budget } => {
                    let budget = Self::thinking_level_to_budget(level).max(min_budget);
                    ThinkingConfig {
                        include_thoughts: Some(budget > 0),
                        thinking_level: None,
                        thinking_budget: Some(budget),
                    }
                }
                GeminiThinkingProfile::Level { .. } => ThinkingConfig {
                    include_thoughts: Some(true),
                    thinking_level: Some(profile.clamp_level(level).to_string()),
                    thinking_budget: None,
                },
            });
        }

        if self.think == Some(true) {
            return Some(match profile {
                GeminiThinkingProfile::Budget { .. } => ThinkingConfig {
                    include_thoughts: Some(true),
                    thinking_level: None,
                    thinking_budget: None,
                },
                GeminiThinkingProfile::Level { .. } => ThinkingConfig {
                    include_thoughts: Some(true),
                    thinking_level: Some("medium".to_string()),
                    thinking_budget: None,
                },
            });
        }

        None
    }

    fn resolve_thinking_for_interactions(
        &self,
        model: &str,
        thinking: Option<NativeThinkingParams>,
    ) -> (Option<&'static str>, Option<&'static str>) {
        let profile = GeminiThinkingProfile::for_model(model);

        if self.think == Some(false) {
            return (Some(profile.lowest_level()), Some("none"));
        }

        let effort = self
            .reasoning_effort
            .as_deref()
            .map(Self::normalize_thinking_level);

        if let Some(params) = thinking {
            let level = profile.clamp_level(
                effort.unwrap_or_else(|| Self::budget_to_thinking_level(params.budget_tokens)),
            );
            let summaries = match params.display {
                Some(ThinkingDisplay::Omitted) => Some("none"),
                _ => Some("auto"),
            };
            return (Some(level), summaries);
        }

        if let Some(level) = effort {
            return (Some(profile.clamp_level(level)), Some("auto"));
        }

        if self.think == Some(true) {
            return (Some("medium"), Some("auto"));
        }

        (None, None)
    }

    fn normalize_thinking_level(raw: &str) -> &'static str {
        match raw.trim().to_ascii_lowercase().as_str() {
            "minimal" | "none" | "off" => "minimal",
            "low" => "low",
            "high" | "xhigh" | "max" => "high",
            _ => "medium",
        }
    }

    fn budget_to_thinking_level(budget_tokens: u32) -> &'static str {
        if budget_tokens <= 2_048 {
            "low"
        } else if budget_tokens <= 8_192 {
            "medium"
        } else {
            "high"
        }
    }

    fn thinking_level_to_budget(level: &str) -> u32 {
        match level {
            "minimal" => 0,
            "low" => 2_048,
            "high" => 24_576,
            _ => 8_192,
        }
    }

    async fn resolve_managed_credentials(&self) -> anyhow::Result<GeminiManagedCredentials> {
        let auth_service = self.auth_service.as_ref().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing": "auth_service"})),
                "gemini: ManagedOAuth requires auth_service"
            );
            anyhow::Error::msg("ManagedOAuth requires auth_service")
        })?;

        auth_service
            .get_valid_gemini_credentials(
                self.auth_profile_override.as_deref(),
                self.oauth_client_id.as_deref().unwrap_or(""),
                self.oauth_client_secret.as_deref().unwrap_or(""),
            )
            .await?
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"oauth_provider": "gemini"})),
                    "gemini: auth profile not found"
                );
                anyhow::Error::msg(
                    "Gemini auth profile not found. Run `zeroclaw auth login --model-provider gemini`.",
                )
            })
    }

    fn creds_use_per_user_quota(&self, creds: &GeminiManagedCredentials) -> bool {
        self.oauth_mode == GeminiOAuthMode::PerUserQuota
            || creds.is_per_user_quota()
            || creds.dpop_private_key_pkcs8.is_some()
    }

    /// Resolve the GCP project ID for OAuth by calling the loadCodeAssist endpoint.
    /// Caches the result for subsequent calls.
    async fn resolve_oauth_project(&self, token: &str) -> anyhow::Result<String> {
        let project_seed = self.oauth_project_seed.clone();
        let project_seed_for_request = project_seed.clone();
        let duet_project_for_request = project_seed.clone();

        // Check cache first
        {
            let cached = self.oauth_project.lock().await;
            if let Some(ref project) = *cached {
                return Ok(project.clone());
            }
        }

        // Call loadCodeAssist
        let client = self.http_client();
        #[cfg(test)]
        let load_code_assist_url = tests::TEST_CLOUDCODE_BASE_URL
            .try_with(|test_base| format!("{test_base}:loadCodeAssist"))
            .unwrap_or_else(|_| LOAD_CODE_ASSIST_ENDPOINT.to_string());
        #[cfg(not(test))]
        let load_code_assist_url = LOAD_CODE_ASSIST_ENDPOINT;
        let response = client
            .post(load_code_assist_url)
            .bearer_auth(token)
            .json(&serde_json::json!({
                "cloudaicompanionProject": project_seed_for_request,
                "metadata": {
                    "ideType": "GEMINI_CLI",
                    "platform": "PLATFORM_UNSPECIFIED",
                    "pluginType": "GEMINI",
                    "duetProject": duet_project_for_request,
                }
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            if let Some(seed) = project_seed {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"status": status.to_string()})),
                    "loadCodeAssist failed (HTTP ); using oauth_project seed fallback"
                );
                return Ok(seed);
            }
            anyhow::bail!("loadCodeAssist failed (HTTP {status}): {body}");
        }

        let result: LoadCodeAssistResponse = response.json().await?;
        let project = result
            .resolve_project_id()
            .or(project_seed)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "missing": "cloudaicompanionProject",
                        })),
                    "gemini: loadCodeAssist missing project context"
                );
                anyhow::Error::msg("loadCodeAssist response missing project context")
            })?;

        // Cache for future calls
        {
            let mut cached = self.oauth_project.lock().await;
            *cached = Some(project.clone());
        }

        Ok(project)
    }

    fn merge_provider_extra(&self, target: &mut Value) {
        if let Some(extra) = self.provider_extra.as_ref().and_then(Value::as_object)
            && let Some(obj) = target.as_object_mut()
        {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
    }

    /// Build the HTTP request for generateContent / streamGenerateContent.
    /// For OAuth, pass the resolved `oauth_token` and `project`.
    /// For API key, both are `None`.
    #[cfg(test)]
    fn build_generate_content_request(
        &self,
        auth: &GeminiAuth,
        url: &str,
        request: &GenerateContentRequest,
        model: &str,
        include_generation_config: bool,
        project: Option<&str>,
        oauth_token: Option<&str>,
    ) -> anyhow::Result<reqwest::RequestBuilder> {
        self.build_generate_content_request_with_client(
            &self.http_client(),
            auth,
            url,
            request,
            model,
            include_generation_config,
            project,
            oauth_token,
        )
    }

    fn build_generate_content_request_with_client(
        &self,
        client: &Client,
        auth: &GeminiAuth,
        url: &str,
        request: &GenerateContentRequest,
        model: &str,
        include_generation_config: bool,
        project: Option<&str>,
        oauth_token: Option<&str>,
    ) -> anyhow::Result<reqwest::RequestBuilder> {
        let builder = match auth {
            GeminiAuth::ExplicitKey(key) => {
                let mut payload = serde_json::to_value(request)?;
                self.merge_provider_extra(&mut payload);
                client
                    .post(url)
                    .json(&payload)
                    .header(GOOGLE_API_KEY_HEADER, Self::sensitive_api_key_header(key)?)
            }
            GeminiAuth::OAuthToken(_) | GeminiAuth::ManagedOAuth => {
                let token = oauth_token.unwrap_or_default();
                // Internal Code Assist API uses a wrapped payload shape:
                // { model, project?, user_prompt_id?, request: { contents, systemInstruction?, tools?, toolConfig?, generationConfig? } }
                let internal_request = InternalGenerateContentEnvelope {
                    model: Self::format_internal_model_name(model),
                    project: project.map(|value| value.to_string()),
                    user_prompt_id: Some(uuid::Uuid::new_v4().to_string()),
                    request: InternalGenerateContentRequest {
                        contents: request.contents.clone(),
                        system_instruction: request.system_instruction.clone(),
                        tools: request.tools.clone(),
                        tool_config: request.tool_config.clone(),
                        generation_config: if include_generation_config {
                            Some(request.generation_config.clone())
                        } else {
                            None
                        },
                    },
                };
                let mut payload = serde_json::to_value(internal_request)?;
                if let Some(inner_request) = payload.get_mut("request") {
                    self.merge_provider_extra(inner_request);
                    if !include_generation_config && let Some(obj) = inner_request.as_object_mut() {
                        obj.remove("generationConfig");
                    }
                }
                client.post(url).json(&payload).bearer_auth(token)
            }
        };
        Ok(self.apply_extra_headers(builder))
    }

    fn sensitive_api_key_header(key: &str) -> anyhow::Result<HeaderValue> {
        let mut value = HeaderValue::from_str(key)
            .map_err(|_| anyhow::Error::msg("Gemini API key contains invalid header characters"))?;
        value.set_sensitive(true);
        Ok(value)
    }

    fn build_api_key_probe_request(&self, key: &str) -> anyhow::Result<reqwest::RequestBuilder> {
        let base = self.base_url.trim_end_matches('/');
        let req = self
            .http_client()
            .get(format!("{base}/models"))
            .header(GOOGLE_API_KEY_HEADER, Self::sensitive_api_key_header(key)?);
        Ok(self.apply_extra_headers(req))
    }

    fn should_retry_oauth_without_generation_config(
        status: reqwest::StatusCode,
        error_text: &str,
    ) -> bool {
        if status != reqwest::StatusCode::BAD_REQUEST {
            return false;
        }

        error_text.contains("Unknown name \"generationConfig\"")
            || error_text.contains("Unknown name 'generationConfig'")
            || error_text.contains(r#"Unknown name \"generationConfig\""#)
    }

    fn should_rotate_oauth_on_error(status: reqwest::StatusCode, error_text: &str) -> bool {
        status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
            || status.is_server_error()
            || error_text.contains("RESOURCE_EXHAUSTED")
    }
}

impl GeminiModelProvider {
    #[cfg(test)]
    fn build_chat_contents(
        messages: &[ChatMessage],
        tool_instructions: Option<&str>,
    ) -> anyhow::Result<(Vec<Content>, Option<Content>)> {
        Self::build_chat_contents_with_options(messages, tool_instructions, true)
    }

    fn build_chat_contents_with_options(
        messages: &[ChatMessage],
        tool_instructions: Option<&str>,
        replay_assistant_reasoning: bool,
    ) -> anyhow::Result<(Vec<Content>, Option<Content>)> {
        let mut system_parts: Vec<&str> = Vec::new();
        let mut contents: Vec<Content> = Vec::new();
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();

        for msg in messages {
            match msg.role.as_str() {
                "system" => system_parts.push(&msg.content),
                "user" => {
                    let parts = build_parts(&msg.content);
                    Self::push_content_turn(&mut contents, "user", parts);
                }
                "assistant" => {
                    let parts = Self::build_assistant_parts(
                        &msg.content,
                        replay_assistant_reasoning,
                        &mut call_id_to_name,
                    );
                    Self::push_content_turn(&mut contents, "model", parts);
                }
                "tool" => {
                    let parts = Self::build_tool_response_parts(&msg.content, &call_id_to_name);
                    Self::push_content_turn(&mut contents, "user", parts);
                }
                _ => {}
            }
        }
        if let Some(instructions) = tool_instructions {
            system_parts.push(instructions);
        }
        // Gemini rejects a request whose last turn is a model turn. History
        // trims, session restores, and steering continuations can all leave
        // the history ending on the model's own output. Those model turns are
        // the context a continuation must see, so they are kept and a final
        // user continuation turn is appended; a request with no turns at all
        // falls back to a lone user placeholder, and model-only history has
        // nothing to anchor a request on and fails explicitly instead of
        // being silently replaced with a context-free one.
        match contents.last().map(|c| c.role.as_deref()) {
            Some(Some("user")) => {}
            Some(Some("model")) => {
                if contents.iter().any(|c| c.role.as_deref() == Some("user")) {
                    contents.push(Content {
                        role: Some("user".to_string()),
                        parts: vec![Part::text("[continue]")],
                    });
                } else {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({ "turns": contents.len() })),
                        "gemini: model-only history cannot anchor a generateContent request"
                    );
                    return Err(anyhow::Error::msg(
                        "gemini: history ends on model turns but contains no user turn; \
                         refusing to drop the model context or fabricate a context-free request",
                    ));
                }
            }
            // no turns at all (empty or system-only): a request still needs
            // one user turn to anchor on
            _ => {
                contents.push(Content {
                    role: Some("user".to_string()),
                    parts: vec![Part::text("[continue]")],
                });
            }
        }
        let system_instruction = if system_parts.is_empty() {
            None
        } else {
            Some(Content {
                role: None,
                parts: vec![Part::text(system_parts.join("\n\n"))],
            })
        };
        Ok((contents, system_instruction))
    }

    /// Append a turn, coalescing adjacent turns of the same role (required by
    /// Gemini when multiple parallel `functionResponse` tool messages follow
    /// a single model turn).
    fn push_content_turn(contents: &mut Vec<Content>, role: &str, mut parts: Vec<Part>) {
        if parts.is_empty() {
            return;
        }
        if let Some(last) = contents.last_mut()
            && last.role.as_deref() == Some(role)
        {
            last.parts.append(&mut parts);
            return;
        }
        contents.push(Content {
            role: Some(role.to_string()),
            parts,
        });
    }

    fn build_assistant_parts(
        content: &str,
        replay_assistant_reasoning: bool,
        call_id_to_name: &mut HashMap<String, String>,
    ) -> Vec<Part> {
        if let Ok(value) = serde_json::from_str::<Value>(content)
            && let Some(tool_calls_value) = value.get("tool_calls")
            && let Ok(parsed_calls) =
                serde_json::from_value::<Vec<ProviderToolCall>>(tool_calls_value.clone())
        {
            let mut parts = Vec::new();
            if replay_assistant_reasoning
                && let Some(rc) = value.get("reasoning_content").and_then(Value::as_str)
            {
                for block in decode_replay_thoughts(rc) {
                    match (block.text, block.signature) {
                        (Some(text), sig) => parts.push(Part::ThoughtText {
                            text,
                            thought: true,
                            thought_signature: sig,
                        }),
                        (None, Some(sig)) => parts.push(Part::ThoughtSignatureOnly {
                            thought_signature: sig,
                        }),
                        (None, None) => {}
                    }
                }
            }

            if let Some(text) = value
                .get("content")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                parts.push(Part::text(text));
            }

            for tc in parsed_calls {
                call_id_to_name.insert(tc.id.clone(), tc.name.clone());
                let args: Value = serde_json::from_str(&tc.arguments)
                    .unwrap_or_else(|_| Value::Object(Map::new()));
                // Gemini 3/4+ requires per-call thoughtSignature metadata on
                // functionCall parts even when standalone reasoning_content
                // thought blocks are not replayed.
                let thought_signature = extract_tool_thought_signature(tc.extra_content.as_ref());
                parts.push(Part::FunctionCall {
                    function_call: GeminiFunctionCall {
                        id: (!tc.id.trim().is_empty()).then_some(tc.id),
                        name: tc.name,
                        args,
                    },
                    thought_signature,
                });
            }
            return parts;
        }

        vec![Part::text(content)]
    }

    fn build_tool_response_parts(
        content: &str,
        call_id_to_name: &HashMap<String, String>,
    ) -> Vec<Part> {
        if let Ok(value) = serde_json::from_str::<Value>(content)
            && let Some(obj) = value.as_object()
        {
            let tool_call_id = obj
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let name = obj
                .get("tool_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    tool_call_id
                        .as_deref()
                        .and_then(|id| call_id_to_name.get(id).cloned())
                })
                .unwrap_or_else(|| "tool".to_string());
            let raw_body = obj.get("content").and_then(Value::as_str).unwrap_or("");

            let response_payload = if let Ok(parsed_json) = serde_json::from_str::<Value>(raw_body)
                && parsed_json.is_object()
            {
                parsed_json
            } else {
                json!({ "result": raw_body })
            };

            let mut parts = vec![Part::FunctionResponse {
                function_response: GeminiFunctionResponse {
                    id: tool_call_id.filter(|id| !id.trim().is_empty()),
                    name,
                    response: response_payload,
                },
            }];

            if let Some(attachments) =
                zeroclaw_api::tool_carrier::native_attachments(obj.get("attachments"))
            {
                for marker in attachments {
                    if let Some(rest) = marker.target.strip_prefix("data:")
                        && let Some((mime_type, after_semi)) = rest.split_once(';')
                        && let Some(b64) = after_semi.strip_prefix("base64,")
                    {
                        parts.push(Part::Inline {
                            inline_data: InlineData {
                                mime_type: mime_type.to_string(),
                                data: b64.to_string(),
                            },
                        });
                    }
                }
            }
            return parts;
        }

        vec![Part::text(content)]
    }

    async fn chat_with_history_full(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<(String, Option<TokenUsage>)> {
        let resp = self
            .chat(ProviderChatRequest::new(messages), model, temperature)
            .await?;
        let text = resp
            .text
            .ok_or_else(|| anyhow::Error::msg("No response from Gemini"))?;
        Ok((text, resp.usage))
    }

    fn token_usage_from_metadata(usage: GeminiUsageMetadata) -> Option<TokenUsage> {
        let output_tokens = match (usage.candidates_token_count, usage.thoughts_token_count) {
            (Some(c), Some(t)) => Some(c.saturating_add(t)),
            (Some(c), None) => Some(c),
            (None, Some(t)) => Some(t),
            (None, None) => None,
        };
        if usage.prompt_token_count.is_none()
            && output_tokens.is_none()
            && usage.cached_content_token_count.is_none()
            && usage.total_token_count.is_none()
        {
            return None;
        }
        Some(TokenUsage {
            input_tokens: usage.prompt_token_count,
            output_tokens,
            cached_input_tokens: usage.cached_content_token_count,
            cache_creation_input_tokens: None,
            // Already counted in `output_tokens` above, like OpenAI's
            // `completion_tokens_details.reasoning_tokens`.
            reasoning_tokens: usage.thoughts_token_count,
            provider_total_tokens: usage.total_token_count,
            ..Default::default()
        })
    }

    #[cfg(test)]
    fn generate_content_body(
        &self,
        contents: Vec<Content>,
        system_instruction: Option<Content>,
        temperature: Option<f64>,
    ) -> GenerateContentRequest {
        self.generate_content_body_full(contents, system_instruction, None, None, temperature, None)
    }

    fn generate_content_body_full(
        &self,
        contents: Vec<Content>,
        system_instruction: Option<Content>,
        tools: Option<Vec<GeminiTool>>,
        tool_config: Option<GeminiToolConfig>,
        temperature: Option<f64>,
        thinking_config: Option<ThinkingConfig>,
    ) -> GenerateContentRequest {
        GenerateContentRequest {
            contents,
            system_instruction,
            tools,
            tool_config,
            generation_config: GenerationConfig {
                temperature,
                max_output_tokens: self.max_output_tokens,
                thinking_config,
            },
        }
    }

    fn prompt_guided_tool_instructions(&self, tools: Option<&[ToolSpec]>) -> Option<String> {
        let tool_specs = tools.filter(|t| !t.is_empty() && !self.native_tools_enabled)?;
        match self.convert_tools(tool_specs) {
            ToolsPayload::PromptGuided { instructions } => Some(instructions),
            _ => None,
        }
    }

    fn build_native_gemini_tools(&self, tools: Option<&[ToolSpec]>) -> Option<Vec<GeminiTool>> {
        let specs = tools.filter(|t| !t.is_empty())?;
        let cleaned = self.clean_tool_schemas(specs);
        let decls: Vec<Value> = specs
            .iter()
            .zip(cleaned)
            .map(|(spec, schema)| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": schema,
                })
            })
            .collect();
        Some(vec![GeminiTool {
            function_declarations: decls,
        }])
    }

    fn no_auth_error() -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"missing": "auth"})),
            "gemini: no auth configured"
        );
        anyhow::Error::msg(
            "Gemini API key not found. Options:\n\
             1. Set GEMINI_API_KEY env var or alias api_key\n\
             2. Run `zeroclaw auth login --model-provider gemini` (supports `oauth_mode = \"per_user_quota\"` for Google AI Ultra pilot or `code_assist` for Enterprise)\n\
             3. Get an API key from https://aistudio.google.com/app/apikey\n\
             4. Run `zeroclaw quickstart --model-provider gemini --api-key <key>` to configure",
        )
    }

    /// Execute an Interactions API HTTP POST (handling API key, Bearer, or
    /// RFC 9449 DPoP with automatic `DPoP-Nonce` retry).
    async fn send_interactions_http(
        &self,
        client: &Client,
        url: &str,
        body: &Value,
        api_key: Option<&str>,
        oauth_creds: Option<&GeminiManagedCredentials>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<reqwest::Response> {
        let send = async |request: reqwest::RequestBuilder, previous_error| {
            if budget.is_some() {
                crate::bounded::send(request, budget, previous_error).await
            } else {
                Ok(request.send().await?)
            }
        };

        if let Some(key) = api_key {
            let req = self.apply_extra_headers(
                client
                    .post(url)
                    .json(body)
                    .header(GOOGLE_API_KEY_HEADER, Self::sensitive_api_key_header(key)?),
            );
            return send(req, None).await;
        }

        let creds = oauth_creds.ok_or_else(Self::no_auth_error)?;
        let dpop_key = creds
            .dpop_private_key_pkcs8
            .as_deref()
            .map(DpopKeyPair::from_pkcs8_b64)
            .transpose()?;

        let requires_dpop = creds
            .token_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("dpop"));
        if requires_dpop && dpop_key.is_none() {
            anyhow::bail!(
                "Gemini OAuth profile has token_type=DPoP but is missing its DPoP private key; \
                 re-run `zeroclaw auth login --model-provider gemini`"
            );
        }

        let mut nonce: Option<String> = None;
        let mut previous_error: Option<anyhow::Error> = None;
        for attempt in 0..2 {
            let mut req = client.post(url).json(body);
            if let Some(ref kp) = dpop_key {
                let proof =
                    kp.create_proof("POST", url, Some(&creds.access_token), nonce.as_deref())?;
                let mut auth_val = HeaderValue::from_str(&format!("DPoP {}", creds.access_token))
                    .map_err(|_| {
                    anyhow::Error::msg("Gemini OAuth access token is not valid header ASCII")
                })?;
                auth_val.set_sensitive(true);
                req = req
                    .header(reqwest::header::AUTHORIZATION, auth_val)
                    .header(DPOP_HEADER, proof);
            } else {
                req = req.bearer_auth(&creds.access_token);
            }
            req = self.apply_extra_headers(req);
            let response = send(req, previous_error.take()).await?;

            if attempt == 0
                && dpop_key.is_some()
                && (response.status() == reqwest::StatusCode::UNAUTHORIZED
                    || response.status() == reqwest::StatusCode::BAD_REQUEST)
                && let Some(fresh_nonce) = extract_dpop_nonce(response.headers())
            {
                if budget.is_some() {
                    let status = response.status();
                    let err_text = response.text().await.unwrap_or_default();
                    previous_error = Some(anyhow::Error::msg(format!(
                        "Gemini Interactions API error ({status}): {err_text}"
                    )));
                }
                nonce = Some(fresh_nonce);
                continue;
            }
            return Ok(response);
        }

        anyhow::bail!("Gemini Interactions API request exhausted DPoP nonce retries")
    }

    async fn send_interactions_request(
        &self,
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        api_key: Option<&str>,
        oauth_creds: Option<&GeminiManagedCredentials>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ProviderChatResponse> {
        let is_per_user_quota = oauth_creds.is_some();
        let url = self.build_interactions_url(is_per_user_quota);
        let tool_instructions = self.prompt_guided_tool_instructions(request.tools);
        let native_tools = self.native_tools_enabled.then_some(request.tools).flatten();
        let cleaned_schemas = native_tools
            .map(|t| self.clean_tool_schemas(t))
            .unwrap_or_default();
        let (thinking_level, thinking_summaries) =
            self.resolve_thinking_for_interactions(model, request.thinking);

        let body = build_interactions_request(&InteractionsBuildParams {
            model,
            messages: request.messages,
            tools: native_tools,
            cleaned_tool_schemas: &cleaned_schemas,
            temperature,
            max_output_tokens: self.max_output_tokens,
            thinking_level,
            thinking_summaries,
            replay_assistant_reasoning: self.replay_assistant_reasoning,
            stream: false,
            tool_instructions: tool_instructions.as_deref(),
            provider_extra: self.provider_extra.as_ref(),
        })?;

        let client = match budget {
            Some(_) => crate::bounded::timeout_client("model_provider.gemini", self.timeout_secs)?,
            None => self.http_client(),
        };
        let response = self
            .send_interactions_http(&client, &url, &body, api_key, oauth_creds, budget)
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let err_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Gemini Interactions API error ({status}): {err_text}");
        }

        let json_body: Value = response.json().await?;
        parse_interactions_response(&json_body)
    }

    async fn resolve_oauth_token_and_project(
        &self,
        auth: &GeminiAuth,
    ) -> anyhow::Result<(Option<String>, Option<String>)> {
        match auth {
            GeminiAuth::OAuthToken(state) => {
                let token = Self::get_valid_oauth_token(state).await?;
                let proj = self.resolve_oauth_project(&token).await?;
                Ok((Some(token), Some(proj)))
            }
            GeminiAuth::ManagedOAuth => {
                let creds = self.resolve_managed_credentials().await?;
                let proj = self.resolve_oauth_project(&creds.access_token).await?;
                Ok((Some(creds.access_token), Some(proj)))
            }
            _ => Ok((None, None)),
        }
    }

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

        let auth = self.auth.as_ref().ok_or_else(Self::no_auth_error)?;
        match auth {
            GeminiAuth::ExplicitKey(key) if self.api_mode == Some(GeminiApiMode::Interactions) => {
                return self
                    .send_interactions_request(
                        request,
                        model,
                        temperature,
                        Some(key.as_str()),
                        None,
                        budget,
                    )
                    .await;
            }
            GeminiAuth::ManagedOAuth => {
                let creds = self.resolve_managed_credentials().await?;
                if self.creds_use_per_user_quota(&creds) {
                    return self
                        .send_interactions_request(
                            request,
                            model,
                            temperature,
                            None,
                            Some(&creds),
                            budget,
                        )
                        .await;
                }
            }
            _ => {}
        }

        let tool_instructions = if let Some(tools) = request.tools
            && !tools.is_empty()
            && !self.supports_native_tools()
        {
            Some(match self.convert_tools(tools) {
                ToolsPayload::PromptGuided { instructions } => instructions,
                payload => {
                    anyhow::bail!(
                        "Provider returned non-prompt-guided tools payload ({payload:?}) while supports_native_tools() is false"
                    )
                }
            })
        } else {
            None
        };

        let (contents, system_instruction) = Self::build_chat_contents_with_options(
            request.messages,
            tool_instructions.as_deref(),
            self.replay_assistant_reasoning,
        )?;
        let native_tools = if self.supports_native_tools() {
            self.build_native_gemini_tools(request.tools)
        } else {
            None
        };
        let tool_config = native_tools.as_ref().map(|_| GeminiToolConfig {
            function_calling_config: GeminiFunctionCallingConfig { mode: "AUTO" },
        });
        let thinking_config = self.resolve_thinking_for_generate_content(model, request.thinking);

        self.send_generate_content_full(
            contents,
            system_instruction,
            native_tools,
            tool_config,
            model,
            temperature,
            thinking_config,
            budget,
        )
        .await
    }

    async fn send_generate_content_http(
        &self,
        client: &Client,
        auth: &GeminiAuth,
        request: &GenerateContentRequest,
        model: &str,
        stream: bool,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> Result<GeminiGenerateReply, GenerateContentHttpError> {
        let oauth_state = match auth {
            GeminiAuth::OAuthToken(state) => Some(state.clone()),
            _ => None,
        };

        let (mut oauth_token, mut project) = self
            .resolve_oauth_token_and_project(auth)
            .await
            .map_err(GenerateContentHttpError::Other)?;

        let url = Self::build_generate_content_url_with_base(&self.base_url, model, auth, stream);
        // The first physical attempt can displace the original accounting leaf.
        // Its retries still need individual accounting; SSE has its own consumer.
        let capture_string_usage =
            !stream && crate::dispatch::accounting::string_usage_observation_enabled();
        let preceding_rejection = |status, body: &str| {
            budget.map(|_| anyhow::Error::msg(format!("Gemini API error ({status}): {body}")))
        };

        let build = |include_generation_config, project: Option<&str>, token: Option<&str>| {
            self.build_generate_content_request_with_client(
                client,
                auth,
                &url,
                request,
                model,
                include_generation_config,
                project,
                token,
            )
            .map_err(GenerateContentHttpError::Other)
        };
        let mut response = self
            .send_generate_content_attempt(
                build(true, project.as_deref(), oauth_token.as_deref())?,
                model,
                stream,
                capture_string_usage,
                budget,
                None,
            )
            .await?;

        if let GeminiGenerateReply::Rejected(status, error_text) = response {
            if auth.is_oauth() && Self::should_rotate_oauth_on_error(status, &error_text) {
                // For CLI OAuth: rotate credentials and refresh project lookup.
                // For ManagedOAuth: AuthService handles refresh, just retry.
                let can_retry = match auth {
                    GeminiAuth::OAuthToken(_) => {
                        if let Some(state) = oauth_state.as_ref() {
                            self.rotate_oauth_credential(state).await
                        } else {
                            false
                        }
                    }
                    GeminiAuth::ManagedOAuth => true,
                    _ => false,
                };

                if can_retry {
                    let (new_token, new_project) = self
                        .resolve_oauth_token_and_project(auth)
                        .await
                        .map_err(GenerateContentHttpError::Other)?;
                    oauth_token = new_token;
                    project = new_project;
                    response = self
                        .send_generate_content_attempt(
                            build(true, project.as_deref(), oauth_token.as_deref())?,
                            model,
                            stream,
                            capture_string_usage,
                            budget,
                            preceding_rejection(status, &error_text),
                        )
                        .await?;
                } else {
                    return Err(GenerateContentHttpError::HttpStatus {
                        status,
                        body: error_text,
                    });
                }
            } else if auth.is_oauth()
                && Self::should_retry_oauth_without_generation_config(status, &error_text)
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "Gemini OAuth internal endpoint rejected generationConfig; retrying without generationConfig"
                );
                response = self
                    .send_generate_content_attempt(
                        build(false, project.as_deref(), oauth_token.as_deref())?,
                        model,
                        stream,
                        capture_string_usage,
                        budget,
                        preceding_rejection(status, &error_text),
                    )
                    .await?;
            } else {
                return Err(GenerateContentHttpError::HttpStatus {
                    status,
                    body: error_text,
                });
            }
        }

        if let GeminiGenerateReply::Rejected(status, error_text) = response {
            if auth.is_oauth()
                && Self::should_retry_oauth_without_generation_config(status, &error_text)
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "Gemini OAuth internal endpoint rejected generationConfig; retrying without generationConfig"
                );
                response = self
                    .send_generate_content_attempt(
                        build(false, project.as_deref(), oauth_token.as_deref())?,
                        model,
                        stream,
                        capture_string_usage,
                        budget,
                        preceding_rejection(status, &error_text),
                    )
                    .await?;
            } else {
                return Err(GenerateContentHttpError::HttpStatus {
                    status,
                    body: error_text,
                });
            }
        }

        match response {
            GeminiGenerateReply::Rejected(status, body) => {
                Err(GenerateContentHttpError::HttpStatus { status, body })
            }
            reply => Ok(reply),
        }
    }

    async fn send_generate_content_attempt(
        &self,
        request: reqwest::RequestBuilder,
        model: &str,
        stream: bool,
        capture_string_usage: bool,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
        previous_error: Option<anyhow::Error>,
    ) -> Result<GeminiGenerateReply, GenerateContentHttpError> {
        let attempt = async {
            let response = crate::bounded::send(request, budget, previous_error).await?;
            if !response.status().is_success() {
                let status = response.status();
                let body = match response.text().await {
                    Ok(body) => {
                        if capture_string_usage {
                            crate::dispatch::accounting::observe_rejected_string_wire::<
                                GenerateContentResponse,
                            >(body.as_bytes());
                            crate::dispatch::accounting::finish_current_string_attempt_after_completed_response();
                        }
                        body
                    }
                    Err(_) => String::new(),
                };
                return Err(GeminiHttpRejection { status, body }.into());
            }
            if stream {
                return Ok(GeminiGenerateReply::Stream(response));
            }
            Self::decode_generate_content(response).await
        };
        let result = if capture_string_usage {
            crate::dispatch::accounted_string_call(self, model, attempt).await
        } else {
            attempt.await
        };
        match result {
            Err(error) => match error.downcast::<GeminiHttpRejection>() {
                Ok(rejected) => Ok(GeminiGenerateReply::Rejected(
                    rejected.status,
                    rejected.body,
                )),
                Err(error) => match error.downcast::<reqwest::Error>() {
                    Ok(error) => Err(GenerateContentHttpError::Transport(error)),
                    Err(error) => Err(GenerateContentHttpError::Other(error)),
                },
            },
            Ok(reply) => Ok(reply),
        }
    }

    async fn send_generate_content_full(
        &self,
        contents: Vec<Content>,
        system_instruction: Option<Content>,
        tools: Option<Vec<GeminiTool>>,
        tool_config: Option<GeminiToolConfig>,
        model: &str,
        temperature: Option<f64>,
        thinking_config: Option<ThinkingConfig>,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ProviderChatResponse> {
        let auth = self.auth.as_ref().ok_or_else(Self::no_auth_error)?;

        let request = self.generate_content_body_full(
            contents,
            system_instruction,
            tools,
            tool_config,
            temperature,
            thinking_config,
        );

        let client = match budget {
            Some(_) => crate::bounded::timeout_client("model_provider.gemini", self.timeout_secs)?,
            None => self.http_client(),
        };
        match self
            .send_generate_content_http(&client, auth, &request, model, false, budget)
            .await
        {
            Ok(GeminiGenerateReply::Completed(response)) => Ok(response),
            Ok(_) => anyhow::bail!("Gemini buffered request did not return a completed reply"),
            Err(GenerateContentHttpError::HttpStatus { status, body }) => {
                anyhow::bail!("Gemini API error ({status}): {body}");
            }
            Err(GenerateContentHttpError::Transport(err)) => Err(err.into()),
            Err(GenerateContentHttpError::Other(err)) => Err(err),
        }
    }

    async fn decode_generate_content(
        response: reqwest::Response,
    ) -> anyhow::Result<GeminiGenerateReply> {
        let crate::dispatch::accounting::StringWireResponse(result) = response
            .json::<crate::dispatch::accounting::StringWireResponse<GenerateContentResponse>>()
            .await?;
        if let Some(err) = &result.error {
            crate::dispatch::accounting::observe_string_usage(
                result
                    .usage_metadata
                    .and_then(Self::token_usage_from_metadata),
            );
            crate::dispatch::accounting::finish_current_string_attempt_after_completed_response();
            anyhow::bail!("Gemini API error: {}", err.message);
        }
        let result = result.into_effective_response();
        let usage = result
            .usage_metadata
            .and_then(Self::token_usage_from_metadata);
        crate::dispatch::accounting::observe_string_usage(usage.clone());
        if let Some(err) = result.error {
            crate::dispatch::accounting::finish_current_string_attempt_after_completed_response();
            anyhow::bail!("Gemini API error: {}", err.message);
        }

        let parsed = result
            .candidates
            .and_then(|c| c.into_iter().next())
            .and_then(|c| c.content)
            .map(CandidateContent::into_parsed_output);

        match parsed {
            Some(out) if out.text.is_some() || !out.tool_calls.is_empty() => {
                Ok(GeminiGenerateReply::Completed(ProviderChatResponse {
                    text: out.text,
                    tool_calls: out.tool_calls,
                    usage,
                    reasoning_content: out.reasoning_content,
                }))
            }
            _ => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "gemini: empty response text"
                );
                Err(anyhow::Error::msg("No response from Gemini"))
            }
        }
    }

    /// Snapshot an immutable copy of provider configuration for background SSE
    /// streaming tasks.
    fn clone_for_stream(&self) -> Self {
        let auth = self.auth.as_ref().map(|a| match a {
            GeminiAuth::ExplicitKey(k) => GeminiAuth::ExplicitKey(k.clone()),
            GeminiAuth::OAuthToken(s) => GeminiAuth::OAuthToken(Arc::clone(s)),
            GeminiAuth::ManagedOAuth => GeminiAuth::ManagedOAuth,
        });
        Self {
            alias: self.alias.clone(),
            base_url: self.base_url.clone(),
            api_mode: self.api_mode,
            oauth_mode: self.oauth_mode,
            max_output_tokens: self.max_output_tokens,
            timeout_secs: self.timeout_secs,
            extra_headers: self.extra_headers.clone(),
            provider_extra: self.provider_extra.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            think: self.think,
            vision_enabled: self.vision_enabled,
            native_tools_enabled: self.native_tools_enabled,
            replay_assistant_reasoning: self.replay_assistant_reasoning,
            schema_cache: Arc::clone(&self.schema_cache),
            auth,
            oauth_project: Arc::clone(&self.oauth_project),
            oauth_project_seed: self.oauth_project_seed.clone(),
            oauth_cred_paths: self.oauth_cred_paths.clone(),
            oauth_index: Arc::clone(&self.oauth_index),
            auth_service: self.auth_service.clone(),
            auth_profile_override: self.auth_profile_override.clone(),
            oauth_client_id: self.oauth_client_id.clone(),
            oauth_client_secret: self.oauth_client_secret.clone(),
        }
    }

    async fn pump_stream_events(
        self,
        messages: Vec<ChatMessage>,
        tools: Option<Vec<ToolSpec>>,
        thinking: Option<NativeThinkingParams>,
        model: String,
        temperature: Option<f64>,
        options: StreamOptions,
        tx: tokio::sync::mpsc::Sender<StreamResult<StreamEvent>>,
    ) {
        let Some(auth) = self.auth.as_ref() else {
            let _ = tx
                .send(Err(StreamError::ModelProvider(
                    Self::no_auth_error().to_string(),
                )))
                .await;
            return;
        };

        // Determine whether this stream uses the Interactions API (either by
        // explicit api_mode or because ManagedOAuth carries per_user_quota).
        let (use_interactions, managed_creds) = match auth {
            GeminiAuth::ExplicitKey(_) => {
                (self.api_mode == Some(GeminiApiMode::Interactions), None)
            }
            GeminiAuth::ManagedOAuth => match self.resolve_managed_credentials().await {
                Ok(creds) => {
                    let is_puq = self.creds_use_per_user_quota(&creds);
                    (is_puq, Some(creds))
                }
                Err(err) => {
                    let _ = tx
                        .send(Err(StreamError::ModelProvider(err.to_string())))
                        .await;
                    return;
                }
            },
            GeminiAuth::OAuthToken(_) => (false, None),
        };

        let client = self.stream_http_client();
        let idle_timeout = Duration::from_secs(self.timeout_secs.max(MIN_STREAM_IDLE_TIMEOUT_SECS));

        if use_interactions {
            let api_key = match auth {
                GeminiAuth::ExplicitKey(k) => Some(k.as_str()),
                _ => None,
            };
            let is_per_user_quota = managed_creds.is_some();
            let url = self.build_interactions_url(is_per_user_quota);
            let tool_instructions = self.prompt_guided_tool_instructions(tools.as_deref());
            let native_tools = self
                .native_tools_enabled
                .then_some(tools.as_deref())
                .flatten();
            let cleaned_schemas = native_tools
                .map(|t| self.clean_tool_schemas(t))
                .unwrap_or_default();
            let (thinking_level, thinking_summaries) =
                self.resolve_thinking_for_interactions(&model, thinking);
            let body = match build_interactions_request(&InteractionsBuildParams {
                model: &model,
                messages: &messages,
                tools: native_tools,
                cleaned_tool_schemas: &cleaned_schemas,
                temperature,
                max_output_tokens: self.max_output_tokens,
                thinking_level,
                thinking_summaries,
                replay_assistant_reasoning: self.replay_assistant_reasoning,
                stream: true,
                tool_instructions: tool_instructions.as_deref(),
                provider_extra: self.provider_extra.as_ref(),
            }) {
                Ok(b) => b,
                Err(err) => {
                    let _ = tx
                        .send(Err(StreamError::ModelProvider(err.to_string())))
                        .await;
                    return;
                }
            };

            let response = match self
                .send_interactions_http(&client, &url, &body, api_key, managed_creds.as_ref(), None)
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    let _ = tx.send(Err(classify_reqwest_stream_error(err))).await;
                    return;
                }
            };

            if !response.status().is_success() {
                let status = response.status().as_u16();
                let message = response.text().await.unwrap_or_default();
                let _ = tx
                    .send(Err(StreamError::HttpStatus { status, message }))
                    .await;
                return;
            }

            let mut byte_stream = response.bytes_stream();
            let mut parser = SseParser::new();
            let mut state = InteractionsStreamState::default();

            'stream: loop {
                let next_chunk = tokio::time::timeout(idle_timeout, byte_stream.next()).await;
                let chunk_opt = match next_chunk {
                    Ok(opt) => opt,
                    Err(_) => {
                        let _ = tx
                            .send(Err(StreamError::Http(format!(
                                "Gemini Interactions SSE stream idle for >{}s",
                                idle_timeout.as_secs()
                            ))))
                            .await;
                        return;
                    }
                };
                let Some(chunk_res) = chunk_opt else {
                    break;
                };
                let bytes = match chunk_res {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = tx.send(Err(StreamError::Http(err.to_string()))).await;
                        return;
                    }
                };
                for frame in parser.push_bytes(&bytes) {
                    match state.handle_event(
                        frame.event.as_deref(),
                        &frame.data,
                        options.count_tokens,
                    ) {
                        Ok(events) => {
                            for ev in events {
                                if tx.send(Ok(ev)).await.is_err() {
                                    return;
                                }
                            }
                            if state.saw_terminal_signal() {
                                break 'stream;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                            return;
                        }
                    }
                }
            }

            if !state.saw_terminal_signal() {
                for frame in parser.finish() {
                    match state.handle_event(
                        frame.event.as_deref(),
                        &frame.data,
                        options.count_tokens,
                    ) {
                        Ok(events) => {
                            for ev in events {
                                if tx.send(Ok(ev)).await.is_err() {
                                    return;
                                }
                            }
                            if state.saw_terminal_signal() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                            return;
                        }
                    }
                }
            }
            if !state.saw_terminal_signal() {
                finish_sse_stream(&tx, false, "interaction.completed").await;
                return;
            }
            for ev in state.finish() {
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }
            finish_sse_stream(&tx, true, "interaction.completed").await;
            return;
        }

        // Classic `streamGenerateContent?alt=sse` path (API key or Code Assist OAuth).
        let tool_instructions = if let Some(ref tool_specs) = tools
            && !tool_specs.is_empty()
            && !self.native_tools_enabled
        {
            match self.convert_tools(tool_specs) {
                ToolsPayload::PromptGuided { instructions } => Some(instructions),
                _ => None,
            }
        } else {
            None
        };

        let (contents, system_instruction) = match Self::build_chat_contents_with_options(
            &messages,
            tool_instructions.as_deref(),
            self.replay_assistant_reasoning,
        ) {
            Ok(built) => built,
            Err(err) => {
                let _ = tx
                    .send(Err(StreamError::ModelProvider(err.to_string())))
                    .await;
                return;
            }
        };

        let native_tools = if self.native_tools_enabled {
            self.build_native_gemini_tools(tools.as_deref())
        } else {
            None
        };
        let tool_config = native_tools.as_ref().map(|_| GeminiToolConfig {
            function_calling_config: GeminiFunctionCallingConfig { mode: "AUTO" },
        });
        let thinking_config = self.resolve_thinking_for_generate_content(&model, thinking);
        let body = self.generate_content_body_full(
            contents,
            system_instruction,
            native_tools,
            tool_config,
            temperature,
            thinking_config,
        );

        let response = match self
            .send_generate_content_http(&client, auth, &body, &model, true, None)
            .await
        {
            Ok(GeminiGenerateReply::Stream(response)) => response,
            Ok(_) => {
                let _ = tx
                    .send(Err(StreamError::ModelProvider(
                        "Gemini stream request did not return a stream".into(),
                    )))
                    .await;
                return;
            }
            Err(GenerateContentHttpError::HttpStatus { status, body }) => {
                let _ = tx
                    .send(Err(StreamError::HttpStatus {
                        status: status.as_u16(),
                        message: body,
                    }))
                    .await;
                return;
            }
            Err(GenerateContentHttpError::Transport(err)) => {
                let _ = tx
                    .send(Err(classify_reqwest_stream_error(err.into())))
                    .await;
                return;
            }
            Err(GenerateContentHttpError::Other(err)) => {
                let _ = tx
                    .send(Err(StreamError::ModelProvider(err.to_string())))
                    .await;
                return;
            }
        };

        let mut byte_stream = response.bytes_stream();
        let mut parser = SseParser::new();
        let mut state = GenerateContentStreamState::default();

        loop {
            let next_chunk = tokio::time::timeout(idle_timeout, byte_stream.next()).await;
            let chunk_opt = match next_chunk {
                Ok(opt) => opt,
                Err(_) => {
                    let _ = tx
                        .send(Err(StreamError::Http(format!(
                            "Gemini SSE stream idle for >{}s",
                            idle_timeout.as_secs()
                        ))))
                        .await;
                    return;
                }
            };
            let Some(chunk_res) = chunk_opt else {
                break;
            };
            let bytes = match chunk_res {
                Ok(b) => b,
                Err(err) => {
                    let _ = tx.send(Err(StreamError::Http(err.to_string()))).await;
                    return;
                }
            };
            for frame in parser.push_bytes(&bytes) {
                if !state
                    .process_frame(&frame.data, options.count_tokens, &tx)
                    .await
                {
                    return;
                }
            }
        }

        for frame in parser.finish() {
            if !state
                .process_frame(&frame.data, options.count_tokens, &tx)
                .await
            {
                return;
            }
        }

        if !state.saw_terminal_signal {
            finish_sse_stream(&tx, false, "finishReason").await;
            return;
        }

        if !state.flush_thought(&tx).await {
            return;
        }

        if let Some(usage) = state.last_usage
            && tx.send(Ok(StreamEvent::Usage(usage))).await.is_err()
        {
            return;
        }

        finish_sse_stream(&tx, true, "finishReason").await;
    }
}

enum GenerateContentHttpError {
    HttpStatus {
        status: reqwest::StatusCode,
        body: String,
    },
    Transport(reqwest::Error),
    Other(anyhow::Error),
}

fn classify_reqwest_stream_error(err: anyhow::Error) -> StreamError {
    if let Some(req_err) = err.downcast_ref::<reqwest::Error>()
        && req_err.is_connect()
    {
        return StreamError::ConnectFailed(req_err.to_string());
    }
    StreamError::Http(err.to_string())
}

#[derive(Default)]
struct GenerateContentStreamState {
    last_usage: Option<TokenUsage>,
    last_thought_signature: Option<String>,
    pending_thought_text: String,
    pending_thought_sig: Option<String>,
    emitted_reasoning: bool,
    seen_tool_call_ids: HashSet<String>,
    saw_terminal_signal: bool,
}

impl GenerateContentStreamState {
    async fn flush_thought(
        &mut self,
        tx: &tokio::sync::mpsc::Sender<StreamResult<StreamEvent>>,
    ) -> bool {
        if self.pending_thought_text.is_empty() && self.pending_thought_sig.is_none() {
            return true;
        }
        let block = ReplayThoughtBlock {
            text: (!self.pending_thought_text.is_empty())
                .then(|| std::mem::take(&mut self.pending_thought_text)),
            signature: self.pending_thought_sig.take(),
        };
        if let Some(encoded) = encode_replay_thoughts(&[block]) {
            let payload = if self.emitted_reasoning {
                format!("\n{encoded}")
            } else {
                self.emitted_reasoning = true;
                encoded
            };
            return tx
                .send(Ok(StreamEvent::ReasoningFinalized(payload)))
                .await
                .is_ok();
        }
        true
    }

    async fn process_frame(
        &mut self,
        data: &str,
        count_tokens: bool,
        tx: &tokio::sync::mpsc::Sender<StreamResult<StreamEvent>>,
    ) -> bool {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return true;
        }
        if trimmed == "[DONE]" {
            self.saw_terminal_signal = true;
            return true;
        }
        let parsed: GenerateContentResponse = match serde_json::from_str(trimmed) {
            Ok(resp) => resp,
            Err(err) => {
                let _ = tx.send(Err(StreamError::Json(err))).await;
                return false;
            }
        };
        if let Some(err) = parsed.error {
            let _ = tx.send(Err(StreamError::ModelProvider(err.message))).await;
            return false;
        }
        let effective = parsed.into_effective_response();
        if let Some(err) = effective.error {
            let _ = tx.send(Err(StreamError::ModelProvider(err.message))).await;
            return false;
        }

        if let Some(usage) = effective
            .usage_metadata
            .and_then(GeminiModelProvider::token_usage_from_metadata)
        {
            self.last_usage = Some(usage);
        }

        let Some(candidate) = effective.candidates.and_then(|c| c.into_iter().next()) else {
            return true;
        };
        if candidate
            .finish_reason
            .as_deref()
            .map(str::trim)
            .is_some_and(|r| !r.is_empty() && r != "FINISH_REASON_UNSPECIFIED")
        {
            self.saw_terminal_signal = true;
        }
        let Some(parts) = candidate.content.map(|c| c.parts) else {
            return true;
        };

        for part in parts {
            let part_sig = part
                .thought_signature
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            if let Some(fc) = part.function_call {
                if !self.flush_thought(tx).await {
                    return false;
                }
                let sig = part_sig.or_else(|| self.last_thought_signature.clone());
                let id = fc
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                if self.seen_tool_call_ids.insert(id.clone()) {
                    let args = fc.args.unwrap_or_else(|| Value::Object(Map::new()));
                    let arguments = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                    if tx
                        .send(Ok(StreamEvent::ToolCall(ProviderToolCall {
                            id,
                            name: fc.name,
                            arguments,
                            extra_content: wrap_tool_thought_signature(sig),
                        })))
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                continue;
            }

            if part.thought {
                if self.pending_thought_sig.is_some() && !self.flush_thought(tx).await {
                    return false;
                }
                if let Some(sig) = part_sig {
                    self.last_thought_signature = Some(sig.clone());
                    self.pending_thought_sig = Some(sig);
                }
                if let Some(text) = part.text
                    && !text.is_empty()
                {
                    self.pending_thought_text.push_str(&text);
                    if tx.send(Ok(StreamEvent::ThinkingDelta(text))).await.is_err() {
                        return false;
                    }
                }
                continue;
            }

            if let Some(sig) = part_sig {
                if self.pending_thought_sig.is_some() && !self.flush_thought(tx).await {
                    return false;
                }
                self.last_thought_signature = Some(sig.clone());
                self.pending_thought_sig = Some(sig);
            }

            if let Some(text) = part.text
                && !text.is_empty()
            {
                if !self.flush_thought(tx).await {
                    return false;
                }
                let mut chunk = StreamChunk::delta(text);
                if count_tokens {
                    chunk = chunk.with_token_estimate();
                }
                if tx.send(Ok(StreamEvent::TextDelta(chunk))).await.is_err() {
                    return false;
                }
            }
        }

        true
    }
}

#[async_trait]
impl ModelProvider for GeminiModelProvider {
    // ── ModelProvider-family defaults ──
    fn default_base_url(&self) -> Option<&str> {
        Some(&self.base_url)
    }

    fn default_wire_api(&self) -> &str {
        if self.uses_interactions_api_by_config() {
            "interactions"
        } else {
            "generate_content"
        }
    }

    fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
        zeroclaw_api::model_provider::ProviderCapabilities {
            vision: self.vision_enabled,
            native_tool_calling: self.native_tools_enabled,
            prompt_caching: true,
            extended_thinking: true,
        }
    }

    fn supports_native_tools(&self) -> bool {
        self.native_tools_enabled
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_streaming_tool_events(&self) -> bool {
        self.native_tools_enabled
    }

    // Gemini generateContent does not expose a native wire control to disable
    // parallel tool calling, so `supports_single_tool_rounds` inherits the
    // trait default (`false`).

    fn convert_tools(&self, tools: &[ToolSpec]) -> ToolsPayload {
        if !self.native_tools_enabled {
            return ToolsPayload::PromptGuided {
                instructions: zeroclaw_api::model_provider::build_tool_instructions_text(tools),
            };
        }
        let cleaned = self.clean_tool_schemas(tools);
        let function_declarations = tools
            .iter()
            .zip(cleaned)
            .map(|(spec, schema)| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": schema,
                })
            })
            .collect();
        ToolsPayload::Gemini {
            function_declarations,
        }
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let mut messages = Vec::with_capacity(2);
        if let Some(sys) = system_prompt {
            messages.push(ChatMessage::system(sys));
        }
        messages.push(ChatMessage::user(message));
        self.chat_with_history(&messages, model, temperature).await
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        let (text, _usage) = self
            .chat_with_history_full(messages, model, temperature)
            .await?;
        Ok(text)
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
        request: ProviderChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        _policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: &zeroclaw_api::model_provider::GenerationAttemptBudget,
    ) -> anyhow::Result<ProviderChatResponse> {
        self.chat_inner(request, model, temperature, Some(budget))
            .await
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
        if self.auth.is_none() {
            let err = StreamError::ModelProvider(Self::no_auth_error().to_string());
            return stream::once(async move { Err(err) }).boxed();
        }

        let provider = self.clone_for_stream();
        let messages = request.messages.to_vec();
        let tools = request.tools.map(<[ToolSpec]>::to_vec);
        let thinking = request.thinking;
        let model = model.to_string();

        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let handle = ::zeroclaw_spawn::spawn!(async move {
            provider
                .pump_stream_events(messages, tools, thinking, model, temperature, options, tx)
                .await;
        });

        let guard = AbortOnDrop::new(handle.abort_handle());
        stream::unfold((rx, guard), |(mut rx, guard)| async move {
            rx.recv().await.map(|event| (event, (rx, guard)))
        })
        .boxed()
    }

    fn stream_chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
        let mut messages = Vec::with_capacity(2);
        if let Some(sys) = system_prompt {
            messages.push(ChatMessage::system(sys));
        }
        messages.push(ChatMessage::user(message));
        self.stream_chat_with_history(&messages, model, temperature, options)
    }

    fn stream_chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
        let event_stream = self.stream_chat(
            ProviderChatRequest::new(messages),
            model,
            temperature,
            options,
        );
        event_stream
            .filter_map(|event| async move {
                match event {
                    Ok(StreamEvent::TextDelta(chunk)) => Some(Ok(chunk)),
                    Ok(StreamEvent::ThinkingDelta(thought)) => {
                        Some(Ok(StreamChunk::reasoning(thought)))
                    }
                    Ok(StreamEvent::Final) => Some(Ok(StreamChunk::final_chunk())),
                    Ok(
                        StreamEvent::ReasoningFinalized(_)
                        | StreamEvent::ToolCall(_)
                        | StreamEvent::PreExecutedToolCall { .. }
                        | StreamEvent::PreExecutedToolResult { .. }
                        | StreamEvent::Usage(_),
                    ) => None,
                    Err(err) => Some(Err(err)),
                }
            })
            .boxed()
    }

    async fn warmup(&self) -> anyhow::Result<()> {
        if let Some(auth) = self.auth.as_ref() {
            match auth {
                GeminiAuth::ManagedOAuth => {
                    // For ManagedOAuth, verify and refresh the token if needed.
                    // This ensures fallback works even if tokens expired during daemon uptime.
                    let _creds = self.resolve_managed_credentials().await?;
                }
                GeminiAuth::OAuthToken(_) => {
                    // CLI OAuth — cloudcode-pa does not expose a lightweight model-list probe.
                    // Token will be validated on first real request.
                }
                GeminiAuth::ExplicitKey(key) => {
                    // API key path — verify with public API models endpoint.
                    self.build_api_key_probe_request(key)?
                        .send()
                        .await?
                        .error_for_status()?;
                }
            }
        }
        Ok(())
    }

    async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        // Gemini's /v1beta/models requires authentication. Onboard pulls the
        // catalog from models.dev before the user has entered a key.
        crate::models_dev::list_models_for("google").await
    }
}

impl ::zeroclaw_api::attribution::Attributable for GeminiModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Gemini,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use reqwest::{StatusCode, header::AUTHORIZATION};
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Scope the API endpoint override to the chat call under test.
    tokio::task_local! { pub(crate) static TEST_BASE_URL: String; }
    tokio::task_local! { pub(crate) static TEST_CLOUDCODE_BASE_URL: String; }

    pub(crate) async fn delayed_generate_content_server(expected_requests: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/models/test-model:generateContent"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "candidates": [{"content": {"parts": [{"text": "ok"}]}}]
                    }))
                    .set_delay(Duration::from_secs(3)),
            )
            .expect(expected_requests)
            .mount(&server)
            .await;
        server
    }

    // This loopback fixture proves the real request/response and dispatch
    // boundaries, not live TLS, Google authentication, model availability, or billing.
    #[tokio::test]
    async fn goal_string_usage_gemini_actual_dispatch() {
        use crate::dispatch::{
            AccountedChatScope, AttemptUsageOutcome, InvalidUsageReason, ProviderDispatch,
        };
        use axum::{
            Json, Router,
            http::{HeaderMap, Method, Uri},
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
        async fn receive(rx: &mut mpsc::UnboundedReceiver<Capture>) -> Capture {
            tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap()
        }
        fn origin(addr: std::net::SocketAddr) -> reqwest::Url {
            let url = reqwest::Url::parse(&format!("http://{addr}/")).unwrap();
            assert_eq!(url.scheme(), "http");
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            assert_ne!(url.port().unwrap(), 0);
            assert_eq!(url.path(), "/");
            assert_eq!(url.username(), "");
            assert!(url.password().is_none() && url.query().is_none() && url.fragment().is_none());
            url
        }
        const MODEL: &str = "models/gemini-test";
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let local = origin(addr);
        let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_addr = other_listener.local_addr().unwrap();
        let other = origin(other_addr);
        let auth = GeminiAuth::ExplicitKey("synthetic-key".into());
        let canonical =
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-test:generateContent";
        let local_url = format!("http://{addr}/v1beta/models/gemini-test:generateContent");
        let other_url = format!("http://{other_addr}/v1beta/models/gemini-test:generateContent");
        assert_eq!(
            GeminiModelProvider::build_generate_content_url(MODEL, &auth),
            canonical
        );
        assert_eq!(
            GeminiModelProvider::build_generate_content_url("gemini-test", &auth),
            canonical
        );
        assert_eq!(
            GeminiModelProvider::build_generate_content_url(MODEL, &test_oauth_auth("synthetic")),
            "https://cloudcode-pa.googleapis.com/v1internal:generateContent"
        );
        GENERATE_CONTENT_TEST_ORIGIN
            .scope(local.clone(), async {
                assert_eq!(
                    GeminiModelProvider::build_generate_content_url(MODEL, &auth),
                    local_url
                );
                let nested: Result<(), ()> = GENERATE_CONTENT_TEST_ORIGIN
                    .scope(other.clone(), async {
                        assert_eq!(
                            GeminiModelProvider::build_generate_content_url(MODEL, &auth),
                            other_url
                        );
                        Err(())
                    })
                    .await;
                assert!(nested.is_err());
                assert_eq!(
                    GeminiModelProvider::build_generate_content_url(MODEL, &auth),
                    local_url
                );
                {
                    let nested = GENERATE_CONTENT_TEST_ORIGIN.scope(other.clone(), async {
                        assert_eq!(
                            GeminiModelProvider::build_generate_content_url(MODEL, &auth),
                            other_url
                        );
                        std::future::pending::<()>().await;
                    });
                    tokio::pin!(nested);
                    assert!(
                        std::future::poll_fn(|cx| {
                            std::task::Poll::Ready(
                                std::future::Future::poll(nested.as_mut(), cx).is_pending(),
                            )
                        })
                        .await
                    );
                }
                assert_eq!(
                    GeminiModelProvider::build_generate_content_url(MODEL, &auth),
                    local_url
                );
            })
            .await;
        let (first, second) = tokio::join!(
            GENERATE_CONTENT_TEST_ORIGIN.scope(local.clone(), async {
                tokio::task::yield_now().await;
                GeminiModelProvider::build_generate_content_url(MODEL, &auth)
            }),
            GENERATE_CONTENT_TEST_ORIGIN.scope(other, async {
                tokio::task::yield_now().await;
                GeminiModelProvider::build_generate_content_url(MODEL, &auth)
            }),
        );
        assert_eq!(first, local_url);
        assert_eq!(second, other_url);
        assert_eq!(
            GeminiModelProvider::build_generate_content_url(MODEL, &auth),
            canonical
        );
        drop(other_listener);

        let scripts = Arc::new(Mutex::new(VecDeque::<Script>::new()));
        let (capture_tx, mut capture_rx) = mpsc::unbounded_channel();
        let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let app = Router::new().route(
            "/{*path}",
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
                            .expect("unexpected Gemini request");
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
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut server = scopeguard::guard(server, |server| server.abort());
        let _release_on_unwind =
            scopeguard::guard(Arc::clone(&release), |release| release.notify_one());
        let enqueue = |body: Value, status: StatusCode, hold: bool| {
            scripts
                .lock()
                .unwrap()
                .push_back(Script { status, body, hold })
        };
        let provider = test_model_provider(Some(auth));
        let dispatch = ProviderDispatch::from_ref(&provider);
        let valid = json!({"candidates":[{"content":{"parts":[{"text":"first "},{"text":"ignore","thought":true},{"text":"second"}]}}],"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3}});
        let check_api = |capture: Capture, temperature: Option<f64>| {
            assert_eq!(capture.method, Method::POST);
            assert_eq!(
                capture.uri.path_and_query().unwrap().as_str(),
                "/v1beta/models/gemini-test:generateContent"
            );
            assert_eq!(capture.headers["content-type"], "application/json");
            assert_eq!(capture.headers[GOOGLE_API_KEY_HEADER], "synthetic-key");
            assert!(capture.headers.get(AUTHORIZATION).is_none());
            assert_eq!(
                capture.body["systemInstruction"]["parts"],
                json!([{"text":"system\nbytes"}])
            );
            assert_eq!(
                capture.body["contents"],
                json!([{"role":"user","parts":[{"text":"user\nbytes"}]}])
            );
            assert_eq!(capture.body["generationConfig"]["maxOutputTokens"], 8192);
            match temperature {
                Some(value) => assert_eq!(
                    capture.body["generationConfig"]["temperature"],
                    json!(value)
                ),
                None => assert!(
                    capture.body["generationConfig"]
                        .get("temperature")
                        .is_none()
                ),
            }
        };

        enqueue(valid.clone(), StatusCode::OK, false);
        let text = GENERATE_CONTENT_TEST_ORIGIN
            .scope(
                local.clone(),
                dispatch.chat_with_system(Some("system\nbytes"), "user\nbytes", MODEL, Some(0.25)),
            )
            .await
            .unwrap();
        assert_eq!(text, "first second");
        check_api(receive(&mut capture_rx).await, Some(0.25));
        enqueue(valid.clone(), StatusCode::OK, false);
        let (text, report) = GENERATE_CONTENT_TEST_ORIGIN
            .scope(local.clone(), async {
                let scope = AccountedChatScope::new();
                let text = scope
                    .scope(dispatch.chat_with_system(
                        Some("system\nbytes"),
                        "user\nbytes",
                        MODEL,
                        Some(0.25),
                    ))
                    .await
                    .unwrap();
                scope.mark_logical_success();
                (text, scope.take())
            })
            .await;
        assert_eq!(text, "first second");
        assert_eq!(report.attempts().len(), 1);
        assert!(matches!(
            report.attempts()[0].outcome(),
            AttemptUsageOutcome::Missing
        ));
        check_api(receive(&mut capture_rx).await, Some(0.25));

        enum Expected {
            Missing,
            Complete(u64, u64),
            Invalid(InvalidUsageReason, Option<u64>, Option<u64>),
            Reject(InvalidUsageReason, Option<u64>, Option<u64>),
        }
        let cases = vec![
            (None, Expected::Missing),
            (Some(Value::Null), Expected::Missing),
            (Some(json!({})), Expected::Missing),
            (
                Some(json!({"promptTokenCount":8})),
                Expected::Invalid(InvalidUsageReason::MissingOutput, Some(8), None),
            ),
            (
                Some(json!({"candidatesTokenCount":3})),
                Expected::Invalid(InvalidUsageReason::MissingInput, None, Some(3)),
            ),
            (
                Some(json!({"promptTokenCount":8,"candidatesTokenCount":3})),
                Expected::Complete(8, 3),
            ),
            (
                Some(json!({"promptTokenCount":0,"candidatesTokenCount":0})),
                Expected::Complete(0, 0),
            ),
            (
                Some(json!({"promptTokenCount":u64::MAX,"candidatesTokenCount":1})),
                Expected::Invalid(InvalidUsageReason::TotalOverflow, Some(u64::MAX), Some(1)),
            ),
            (
                Some(json!({"promptTokenCount":"8","candidatesTokenCount":3})),
                Expected::Reject(InvalidUsageReason::MalformedUsage, None, Some(3)),
            ),
            (
                Some(json!({"promptTokenCount":-1,"candidatesTokenCount":3})),
                Expected::Reject(InvalidUsageReason::MalformedUsage, None, Some(3)),
            ),
            (
                Some(json!({"promptTokenCount":1.8446744073709552e19,"candidatesTokenCount":3})),
                Expected::Reject(InvalidUsageReason::MalformedUsage, None, Some(3)),
            ),
            (
                Some(
                    json!({"promptTokenCount":8,"candidatesTokenCount":3,"thoughtsTokenCount":-1}),
                ),
                Expected::Reject(InvalidUsageReason::MalformedUsage, Some(8), Some(3)),
            ),
            (
                Some(
                    json!({"promptTokenCount":8,"candidatesTokenCount":u64::MAX,"thoughtsTokenCount":1,"cachedContentTokenCount":"invalid"}),
                ),
                Expected::Reject(InvalidUsageReason::TotalOverflow, Some(8), None),
            ),
        ];
        for (usage, expected) in cases {
            let mut body =
                json!({"candidates":[{"content":{"parts":[{"text":"first "},{"text":"second"}]}}]});
            if let Some(usage) = usage {
                body["usageMetadata"] = usage;
            }
            enqueue(body, StatusCode::OK, false);
            let (result, report) = GENERATE_CONTENT_TEST_ORIGIN
                .scope(local.clone(), async {
                    let scope = AccountedChatScope::new_with_string_usage();
                    let result = scope
                        .scope(dispatch.chat_with_system(
                            Some("system\nbytes"),
                            "user\nbytes",
                            MODEL,
                            Some(0.25),
                        ))
                        .await;
                    if result.is_ok() {
                        scope.mark_logical_success();
                    }
                    (result, scope.take())
                })
                .await;
            assert_eq!(report.attempts().len(), 1);
            let attempt = &report.attempts()[0];
            assert_eq!(attempt.provider_ref(), "test");
            assert_eq!(attempt.model(), MODEL);
            if result.is_ok() {
                let route = report.accepted_route().unwrap();
                assert_eq!(route.provider_ref(), "test");
                assert_eq!(route.model(), MODEL);
            } else {
                assert!(report.accepted_route().is_none());
            }
            match (expected, attempt.outcome()) {
                (Expected::Missing, AttemptUsageOutcome::Missing) => {
                    assert_eq!(result.unwrap(), "first second")
                }
                (Expected::Complete(i, o), AttemptUsageOutcome::Complete(u)) => {
                    assert_eq!(result.unwrap(), "first second");
                    assert_eq!((u.input_tokens, u.output_tokens), (Some(i), Some(o)));
                }
                (
                    Expected::Invalid(reason, i, o),
                    AttemptUsageOutcome::Invalid {
                        observed,
                        reason: actual,
                    },
                ) => {
                    assert_eq!(result.unwrap(), "first second");
                    assert_eq!(*actual, reason);
                    assert_eq!((observed.input_tokens, observed.output_tokens), (i, o));
                }
                (
                    Expected::Reject(reason, i, o),
                    AttemptUsageOutcome::Invalid {
                        observed,
                        reason: actual,
                    },
                ) => {
                    assert!(result.is_err());
                    assert_eq!(*actual, reason);
                    assert_eq!((observed.input_tokens, observed.output_tokens), (i, o));
                }
                (_, actual) => panic!("unexpected Gemini outcome: {actual:?}"),
            }
            check_api(receive(&mut capture_rx).await, Some(0.25));
        }

        enqueue(
            json!({"candidates":[{"content":{"parts":[{"text":"first thought","thought":true},{"text":"later thought","thought":true}]}}],"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3}}),
            StatusCode::OK,
            false,
        );
        let (text, report) = GENERATE_CONTENT_TEST_ORIGIN
            .scope(local.clone(), async {
                let scope = AccountedChatScope::new_with_string_usage();
                let text = scope
                    .scope(dispatch.chat_with_system(
                        Some("system\nbytes"),
                        "user\nbytes",
                        "gemini-test",
                        None,
                    ))
                    .await
                    .unwrap();
                scope.mark_logical_success();
                (text, scope.take())
            })
            .await;
        assert_eq!(text, "first thought");
        assert!(
            matches!(report.attempts()[0].outcome(), AttemptUsageOutcome::Complete(u) if u.input_tokens == Some(8) && u.output_tokens == Some(3))
        );
        check_api(receive(&mut capture_rx).await, None);

        for (body, expected, native_rejection) in [
            (
                json!({"candidates":[{"content":{"parts":[]}}],"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3}}),
                "No response from Gemini",
                false,
            ),
            (
                json!({"error":{"message":"synthetic envelope error"},"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3}}),
                "synthetic envelope error",
                true,
            ),
            (
                json!({"response":{"error":{"message":"nested envelope error"},"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3}}}),
                "nested envelope error",
                true,
            ),
        ] {
            let mut errors = Vec::new();
            for mode in 0..3 {
                enqueue(body.clone(), StatusCode::OK, false);
                let (error, report) = GENERATE_CONTENT_TEST_ORIGIN
                    .scope(local.clone(), async {
                        if mode == 0 {
                            (
                                dispatch
                                    .chat_with_system(
                                        Some("system\nbytes"),
                                        "user\nbytes",
                                        MODEL,
                                        Some(0.25),
                                    )
                                    .await
                                    .unwrap_err(),
                                None,
                            )
                        } else {
                            let scope = if mode == 1 {
                                AccountedChatScope::new()
                            } else {
                                AccountedChatScope::new_with_string_usage()
                            };
                            let error = scope
                                .scope(dispatch.chat_with_system(
                                    Some("system\nbytes"),
                                    "user\nbytes",
                                    MODEL,
                                    Some(0.25),
                                ))
                                .await
                                .unwrap_err();
                            (error, Some(scope.take()))
                        }
                    })
                    .await;
                assert!(
                    error.to_string().contains(expected),
                    "unexpected original error: {error:#}"
                );
                errors.push(error.to_string());
                if let Some(report) = report {
                    assert_eq!(report.attempts().len(), 1);
                    let observed = report.attempts()[0].outcome();
                    if mode == 2 && native_rejection {
                        assert!(
                            matches!(
                                observed,
                                AttemptUsageOutcome::Complete(usage)
                                    if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
                            ),
                            "expected complete native rejection, got {observed:?}"
                        );
                    } else if mode == 2 {
                        assert!(matches!(
                            observed,
                            AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                                if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
                        ));
                    } else {
                        assert!(matches!(
                            observed,
                            AttemptUsageOutcome::OutcomeUnknown { observed: None }
                        ));
                    }
                    assert!(report.accepted_route().is_none());
                }
                check_api(receive(&mut capture_rx).await, Some(0.25));
            }
            assert_eq!(errors[0], errors[1]);
            assert_eq!(errors[1], errors[2]);
        }
        let bad = json!({"error":{"message":"Unknown name \"generationConfig\""}});
        let mut errors = Vec::new();
        for mode in 0..3 {
            enqueue(bad.clone(), StatusCode::BAD_REQUEST, false);
            let (error, report) = GENERATE_CONTENT_TEST_ORIGIN
                .scope(local.clone(), async {
                    if mode == 0 {
                        (
                            dispatch
                                .chat_with_system(
                                    Some("system\nbytes"),
                                    "user\nbytes",
                                    MODEL,
                                    Some(0.25),
                                )
                                .await
                                .unwrap_err()
                                .to_string(),
                            None,
                        )
                    } else {
                        let scope = if mode == 1 {
                            AccountedChatScope::new()
                        } else {
                            AccountedChatScope::new_with_string_usage()
                        };
                        let error = scope
                            .scope(dispatch.chat_with_system(
                                Some("system\nbytes"),
                                "user\nbytes",
                                MODEL,
                                Some(0.25),
                            ))
                            .await
                            .unwrap_err()
                            .to_string();
                        (error, Some(scope.take()))
                    }
                })
                .await;
            if let Some(report) = report {
                assert_eq!(report.attempts().len(), 1);
                let outcome = report.attempts()[0].outcome();
                if mode == 2 {
                    assert!(matches!(outcome, AttemptUsageOutcome::Missing));
                } else {
                    assert!(matches!(
                        outcome,
                        AttemptUsageOutcome::OutcomeUnknown { observed: None }
                    ));
                }
            }
            errors.push(error);
            check_api(receive(&mut capture_rx).await, Some(0.25));
            assert!(
                capture_rx.try_recv().is_err(),
                "API-key HTTP400 must not retry"
            );
        }
        assert_eq!(errors[0], errors[1]);
        assert_eq!(errors[1], errors[2]);

        let malformed = json!({
            "candidates": [{"content": {"parts": [{"text": "unused"}]}}],
            "usageMetadata": {
                "promptTokenCount": "8",
                "candidatesTokenCount": 3,
                "thoughtsTokenCount": 7,
                "cachedContentTokenCount": 2,
            },
        });
        let mut malformed_errors = Vec::new();
        for mode in 0..3 {
            enqueue(malformed.clone(), StatusCode::OK, false);
            let (error, report) = GENERATE_CONTENT_TEST_ORIGIN
                .scope(local.clone(), async {
                    if mode == 0 {
                        (
                            dispatch
                                .chat_with_system(
                                    Some("system\nbytes"),
                                    "user\nbytes",
                                    MODEL,
                                    Some(0.25),
                                )
                                .await
                                .unwrap_err()
                                .to_string(),
                            None,
                        )
                    } else {
                        let scope = if mode == 1 {
                            AccountedChatScope::new()
                        } else {
                            AccountedChatScope::new_with_string_usage()
                        };
                        let error = scope
                            .scope(dispatch.chat_with_system(
                                Some("system\nbytes"),
                                "user\nbytes",
                                MODEL,
                                Some(0.25),
                            ))
                            .await
                            .unwrap_err()
                            .to_string();
                        (error, Some(scope.take()))
                    }
                })
                .await;
            if let Some(report) = report {
                assert_eq!(report.attempts().len(), 1);
                let observed = report.attempts()[0].outcome();
                if mode == 2 {
                    assert!(matches!(
                        observed,
                        AttemptUsageOutcome::Invalid {
                            observed: usage,
                            reason: crate::dispatch::InvalidUsageReason::MalformedUsage,
                        }
                            if usage.input_tokens.is_none()
                                && usage.output_tokens == Some(10)
                                && usage.cached_input_tokens == Some(2)
                    ));
                } else {
                    assert!(matches!(
                        observed,
                        AttemptUsageOutcome::OutcomeUnknown { observed: None }
                    ));
                }
            }
            malformed_errors.push(error);
            check_api(receive(&mut capture_rx).await, Some(0.25));
        }
        assert_eq!(malformed_errors[0], malformed_errors[1]);
        assert_eq!(malformed_errors[1], malformed_errors[2]);

        let oauth = test_model_provider(Some(GeminiAuth::OAuthToken(Arc::new(
            tokio::sync::Mutex::new(OAuthTokenState {
                access_token: "synthetic-oauth".into(),
                refresh_token: None,
                client_id: None,
                client_secret: None,
                expiry_millis: Some(i64::MAX),
            }),
        ))));
        *oauth.oauth_project.lock().await = Some("goal-test-project".into());
        let oauth_dispatch = ProviderDispatch::from_ref(&oauth);
        let check_oauth = |capture: Capture, include_config: bool| {
            assert_eq!(capture.method, Method::POST);
            assert_eq!(
                capture.uri.path_and_query().unwrap().as_str(),
                "/v1internal:generateContent"
            );
            assert_eq!(capture.headers["content-type"], "application/json");
            assert_eq!(capture.headers[AUTHORIZATION], "Bearer synthetic-oauth");
            assert!(capture.headers.get(GOOGLE_API_KEY_HEADER).is_none());
            assert_eq!(capture.body["model"], "gemini-test");
            assert_eq!(capture.body["project"], "goal-test-project");
            assert!(!capture.body["user_prompt_id"].as_str().unwrap().is_empty());
            assert_eq!(
                capture.body["request"]["systemInstruction"]["parts"],
                json!([{"text":"system\nbytes"}])
            );
            assert_eq!(
                capture.body["request"]["contents"],
                json!([{"role":"user","parts":[{"text":"user\nbytes"}]}])
            );
            if include_config {
                assert_eq!(
                    capture.body["request"]["generationConfig"]["maxOutputTokens"],
                    8192
                );
                assert_eq!(
                    capture.body["request"]["generationConfig"]["temperature"],
                    json!(0.25)
                );
            } else {
                assert!(capture.body["request"].get("generationConfig").is_none());
            }
        };
        let wrapped = json!({"response":{"candidates":[{"content":{"parts":[{"text":"oauth answer"}]}}],"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3}},"usageMetadata":{"promptTokenCount":99,"candidatesTokenCount":99}});
        for mode in 0..3 {
            enqueue(wrapped.clone(), StatusCode::OK, false);
            let (text, report) = GENERATE_CONTENT_TEST_ORIGIN
                .scope(local.clone(), async {
                    if mode == 0 {
                        (
                            oauth_dispatch
                                .chat_with_system(
                                    Some("system\nbytes"),
                                    "user\nbytes",
                                    MODEL,
                                    Some(0.25),
                                )
                                .await
                                .unwrap(),
                            None,
                        )
                    } else {
                        let scope = if mode == 1 {
                            AccountedChatScope::new()
                        } else {
                            AccountedChatScope::new_with_string_usage()
                        };
                        let text = scope
                            .scope(oauth_dispatch.chat_with_system(
                                Some("system\nbytes"),
                                "user\nbytes",
                                MODEL,
                                Some(0.25),
                            ))
                            .await
                            .unwrap();
                        scope.mark_logical_success();
                        (text, Some(scope.take()))
                    }
                })
                .await;
            assert_eq!(text, "oauth answer");
            if let Some(report) = report {
                assert_eq!(report.attempts().len(), 1);
                if mode == 1 {
                    assert!(matches!(
                        report.attempts()[0].outcome(),
                        AttemptUsageOutcome::Missing
                    ));
                } else {
                    assert!(
                        matches!(report.attempts()[0].outcome(), AttemptUsageOutcome::Complete(u) if u.input_tokens == Some(8) && u.output_tokens == Some(3))
                    );
                    assert!(report.accepted_route().is_some());
                }
            }
            check_oauth(receive(&mut capture_rx).await, true);
        }
        let fallback = json!({"response":{"candidates":[{"content":{"parts":[{"text":"fallback usage"}]}}]},"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3}});
        enqueue(fallback, StatusCode::OK, false);
        let (text, report) = GENERATE_CONTENT_TEST_ORIGIN
            .scope(local.clone(), async {
                let scope = AccountedChatScope::new_with_string_usage();
                let text = scope
                    .scope(oauth_dispatch.chat_with_system(
                        Some("system\nbytes"),
                        "user\nbytes",
                        MODEL,
                        Some(0.25),
                    ))
                    .await
                    .unwrap();
                scope.mark_logical_success();
                (text, scope.take())
            })
            .await;
        assert_eq!(text, "fallback usage");
        assert!(
            matches!(report.attempts()[0].outcome(), AttemptUsageOutcome::Complete(u) if u.input_tokens == Some(8) && u.output_tokens == Some(3))
        );
        check_oauth(receive(&mut capture_rx).await, true);

        let mut billed_rejection = bad;
        billed_rejection["usageMetadata"] = json!({
            "promptTokenCount": 5,
            "candidatesTokenCount": 0,
            "thoughtsTokenCount": 7,
            "cachedContentTokenCount": 2,
        });
        enqueue(billed_rejection, StatusCode::BAD_REQUEST, false);
        enqueue(wrapped, StatusCode::OK, false);
        let (text, report) = GENERATE_CONTENT_TEST_ORIGIN
            .scope(local.clone(), async {
                let scope = AccountedChatScope::new_with_string_usage();
                let text = scope
                    .scope(oauth_dispatch.chat_with_system(
                        Some("system\nbytes"),
                        "user\nbytes",
                        MODEL,
                        Some(0.25),
                    ))
                    .await
                    .unwrap();
                scope.mark_logical_success();
                (text, scope.take())
            })
            .await;
        assert_eq!(text, "oauth answer");
        assert_eq!(report.attempts().len(), 2);
        let [rejected] = report.rejected_attempts() else {
            panic!("expected exactly one rejected Gemini request");
        };
        assert_eq!(
            (
                rejected.usage().input_tokens,
                rejected.usage().output_tokens,
                rejected.usage().cached_input_tokens,
            ),
            (Some(5), Some(7), Some(2))
        );
        assert!(
            matches!(report.attempts()[0].outcome(), AttemptUsageOutcome::Complete(u) if u.input_tokens == Some(5) && u.output_tokens == Some(7) && u.cached_input_tokens == Some(2))
        );
        assert!(
            matches!(report.attempts()[1].outcome(), AttemptUsageOutcome::Complete(u) if u.input_tokens == Some(8) && u.output_tokens == Some(3))
        );
        assert!(report.accepted_route().is_some());
        let first = receive(&mut capture_rx).await;
        let second = receive(&mut capture_rx).await;
        let mut first_body = first.body.clone();
        let mut second_body = second.body.clone();
        first_body.as_object_mut().unwrap().remove("user_prompt_id");
        second_body
            .as_object_mut()
            .unwrap()
            .remove("user_prompt_id");
        first_body["request"]
            .as_object_mut()
            .unwrap()
            .remove("generationConfig");
        assert_eq!(
            first_body, second_body,
            "OAuth retry must change only generationConfig and generated prompt id"
        );
        check_oauth(first, true);
        check_oauth(second, false);
        assert!(
            capture_rx.try_recv().is_err(),
            "OAuth generationConfig retry must stop after two requests"
        );

        GENERATE_CONTENT_TEST_ORIGIN
            .scope(local.clone(), async {
                let scope = AccountedChatScope::new_with_string_usage();
                let future = scope.scope(dispatch.chat_with_system(
                    Some("system\nbytes"),
                    "user\nbytes",
                    MODEL,
                    Some(0.25),
                ));
                drop(future);
                assert!(scope.take().attempts().is_empty());
            })
            .await;
        assert!(capture_rx.try_recv().is_err());
        enqueue(valid, StatusCode::OK, true);
        GENERATE_CONTENT_TEST_ORIGIN.scope(local, async {
            let scope = AccountedChatScope::new_with_string_usage();
            {
                let future = scope.scope(dispatch.chat_with_system(Some("system\nbytes"), "user\nbytes", MODEL, Some(0.25)));
                tokio::pin!(future);
                tokio::select! {
                    capture = receive(&mut capture_rx) => check_api(capture, Some(0.25)),
                    result = &mut future => panic!("held Gemini request completed early: {result:?}"),
                }
            }
            let report = scope.take();
            assert_eq!(report.attempts().len(), 1);
            assert!(matches!(report.attempts()[0].outcome(), AttemptUsageOutcome::OutcomeUnknown { observed: None }));
        }).await;
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), finished_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(scripts.lock().unwrap().is_empty());
        assert!(capture_rx.try_recv().is_err());
        assert_eq!(
            GeminiModelProvider::build_generate_content_url(
                MODEL,
                &GeminiAuth::ExplicitKey("synthetic-key".into())
            ),
            canonical
        );
        server.abort();
        let _ = (&mut *server).await;
    }

    fn test_oauth_auth(token: &str) -> GeminiAuth {
        GeminiAuth::OAuthToken(Arc::new(tokio::sync::Mutex::new(OAuthTokenState {
            access_token: token.to_string(),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            expiry_millis: None,
        })))
    }

    fn test_model_provider(auth: Option<GeminiAuth>) -> GeminiModelProvider {
        GeminiModelProvider {
            alias: "test".to_string(),
            base_url: BASE_URL.to_string(),
            api_mode: None,
            oauth_mode: GeminiOAuthMode::default(),
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            timeout_secs: BASELINE_TIMEOUT_SECS,
            extra_headers: HashMap::new(),
            provider_extra: None,
            reasoning_effort: None,
            think: None,
            vision_enabled: true,
            native_tools_enabled: true,
            replay_assistant_reasoning: true,
            schema_cache: Arc::new(SchemaCleanCache::new()),
            auth,
            oauth_project: Arc::new(tokio::sync::Mutex::new(None)),
            oauth_project_seed: None,
            oauth_cred_paths: Vec::new(),
            oauth_index: Arc::new(tokio::sync::Mutex::new(0)),
            auth_service: None,
            auth_profile_override: None,
            oauth_client_id: None,
            oauth_client_secret: None,
        }
    }

    #[test]
    fn normalize_non_empty_trims_and_filters() {
        assert_eq!(
            GeminiModelProvider::normalize_non_empty(" value "),
            Some("value".into())
        );
        assert_eq!(GeminiModelProvider::normalize_non_empty(""), None);
        assert_eq!(GeminiModelProvider::normalize_non_empty(" \t\n"), None);
    }

    fn resolve(body: &str) -> Option<String> {
        serde_json::from_str::<LoadCodeAssistResponse>(body)
            .unwrap()
            .resolve_project_id()
    }

    #[test]
    fn load_code_assist_reads_bare_string_project() {
        assert_eq!(
            resolve(r#"{"cloudaicompanionProject":"my-proj"}"#),
            Some("my-proj".into())
        );
    }

    #[test]
    fn load_code_assist_reads_object_id_and_project_id() {
        assert_eq!(
            resolve(r#"{"cloudaicompanionProject":{"id":"obj-proj"}}"#),
            Some("obj-proj".into())
        );
        assert_eq!(
            resolve(r#"{"cloudaicompanionProject":{"projectId":"alias-proj"}}"#),
            Some("alias-proj".into())
        );
    }

    #[test]
    fn load_code_assist_falls_back_to_current_project() {
        assert_eq!(
            resolve(r#"{"currentCloudaicompanionProject":"current-proj"}"#),
            Some("current-proj".into())
        );
        assert_eq!(
            resolve(r#"{"currentCloudaicompanionProject":{"id":"current-obj"}}"#),
            Some("current-obj".into())
        );
        assert_eq!(
            resolve(r#"{"currentCloudaicompanionProject":{"projectId":"current-alias"}}"#),
            Some("current-alias".into())
        );
    }

    #[test]
    fn load_code_assist_prefers_primary_over_current() {
        assert_eq!(
            resolve(
                r#"{"cloudaicompanionProject":"primary","currentCloudaicompanionProject":"current"}"#
            ),
            Some("primary".into())
        );
    }

    #[test]
    fn load_code_assist_skips_blank_primary_for_current() {
        assert_eq!(
            resolve(
                r#"{"cloudaicompanionProject":"  ","currentCloudaicompanionProject":"current"}"#
            ),
            Some("current".into())
        );
    }

    #[test]
    fn load_code_assist_none_when_no_project_context() {
        assert_eq!(resolve(r#"{}"#), None);
        assert_eq!(resolve(r#"{"cloudaicompanionProject":{"id":null}}"#), None);
        assert_eq!(resolve(r#"{"cloudaicompanionProject":""}"#), None);
    }

    #[test]
    fn oauth_refresh_form_uses_provided_client_credentials() {
        let form = build_oauth_refresh_form("refresh-token", Some("client-id"), Some("secret"));
        let map: std::collections::HashMap<_, _> = form.into_iter().collect();
        assert_eq!(map.get("grant_type"), Some(&"refresh_token".to_string()));
        assert_eq!(map.get("refresh_token"), Some(&"refresh-token".to_string()));
        assert_eq!(map.get("client_id"), Some(&"client-id".to_string()));
        assert_eq!(map.get("client_secret"), Some(&"secret".to_string()));
    }

    #[test]
    fn oauth_refresh_form_omits_client_credentials_when_missing() {
        let form = build_oauth_refresh_form("refresh-token", None, None);
        let map: std::collections::HashMap<_, _> = form.into_iter().collect();
        assert!(!map.contains_key("client_id"));
        assert!(!map.contains_key("client_secret"));
    }

    #[test]
    fn extract_client_id_from_id_token_prefers_aud_claim() {
        let payload = serde_json::json!({
            "aud": "aud-client-id",
            "azp": "azp-client-id"
        });
        let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).unwrap());
        let token = format!("header.{payload_b64}.sig");

        assert_eq!(
            extract_client_id_from_id_token(&token),
            Some("aud-client-id".to_string())
        );
    }

    #[test]
    fn extract_client_id_from_id_token_uses_azp_when_aud_missing() {
        let payload = serde_json::json!({
            "azp": "azp-client-id"
        });
        let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).unwrap());
        let token = format!("header.{payload_b64}.sig");

        assert_eq!(
            extract_client_id_from_id_token(&token),
            Some("azp-client-id".to_string())
        );
    }

    #[test]
    fn extract_client_id_from_id_token_returns_none_for_invalid_tokens() {
        assert_eq!(extract_client_id_from_id_token("invalid"), None);
        assert_eq!(extract_client_id_from_id_token("a.b.c"), None);
    }

    #[test]
    fn try_load_cli_token_derives_client_id_from_id_token_when_missing() {
        let payload = serde_json::json!({ "aud": "derived-client-id" });
        let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).unwrap());
        let id_token = format!("header.{payload_b64}.sig");

        let file = tempfile::NamedTempFile::new().unwrap();
        let json = format!(
            r#"{{
                "access_token": "ya29.test-access",
                "refresh_token": "1//test-refresh",
                "id_token": "{id_token}"
            }}"#
        );
        std::fs::write(file.path(), json).unwrap();

        let path = file.path().to_path_buf();
        let state = GeminiModelProvider::try_load_gemini_cli_token(Some(&path)).unwrap();
        assert_eq!(state.client_id.as_deref(), Some("derived-client-id"));
        assert_eq!(state.client_secret, None);
    }

    #[test]
    fn provider_creates_without_key() {
        let model_provider = GeminiModelProvider::builder("test").build();
        // May pick up env vars; just verify it doesn't panic
        let _ = model_provider.auth_source();
    }

    #[test]
    fn provider_creates_with_key() {
        let model_provider = GeminiModelProvider::builder("test")
            .api_key(Some("test-api-key"))
            .build();
        assert!(matches!(
            model_provider.auth,
            Some(GeminiAuth::ExplicitKey(ref key)) if key == "test-api-key"
        ));
    }

    #[test]
    fn builder_defaults_to_baseline_timeout_and_ignores_zero() {
        let builder = || GeminiModelProvider::builder("test").api_key(Some("test-key"));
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
    async fn builder_timeout_applies_to_generate_content() {
        let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
        let server = delayed_generate_content_server(1).await;
        let provider = GeminiModelProvider::builder("test")
            .api_key(Some("test-key"))
            .timeout_secs(1)
            .build();

        let result = TEST_BASE_URL
            .scope(
                server.uri(),
                provider.chat_with_system(None, "hello", "test-model", None),
            )
            .await;

        let error = result.expect_err("configured 1s timeout should reject a slow response");
        assert!(
            error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout),
            "expected an HTTP timeout, got {error:#}"
        );
    }

    #[test]
    fn provider_rejects_empty_key() {
        let model_provider = GeminiModelProvider::builder("test")
            .api_key(Some(""))
            .build();
        assert!(!matches!(
            model_provider.auth,
            Some(GeminiAuth::ExplicitKey(_))
        ));
    }

    #[test]
    fn auth_source_explicit_key() {
        let model_provider = test_model_provider(Some(GeminiAuth::ExplicitKey("key".into())));
        assert_eq!(model_provider.auth_source(), "config");
    }

    #[test]
    fn auth_source_none_without_credentials() {
        let model_provider = test_model_provider(None);
        assert_eq!(model_provider.auth_source(), "none");
    }

    #[test]
    fn auth_source_oauth() {
        let model_provider = test_model_provider(Some(test_oauth_auth("ya29.mock")));
        assert_eq!(model_provider.auth_source(), "Gemini CLI OAuth");
    }

    #[test]
    fn model_name_formatting() {
        assert_eq!(
            GeminiModelProvider::format_model_name("gemini-2.0-flash"),
            "models/gemini-2.0-flash"
        );
        assert_eq!(
            GeminiModelProvider::format_model_name("models/gemini-1.5-pro"),
            "models/gemini-1.5-pro"
        );
        assert_eq!(
            GeminiModelProvider::format_internal_model_name("models/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(
            GeminiModelProvider::format_internal_model_name("gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
    }

    #[test]
    fn api_key_url_excludes_credential() {
        let auth = GeminiAuth::ExplicitKey("api-key-123".into());
        let url = GeminiModelProvider::build_generate_content_url("gemini-2.0-flash", &auth);
        assert!(url.ends_with(":generateContent"));
        assert!(!url.contains("api-key-123"));
        assert!(!url.contains("?key="));
    }

    #[test]
    fn oauth_url_uses_internal_endpoint() {
        let auth = test_oauth_auth("ya29.test-token");
        let url = GeminiModelProvider::build_generate_content_url("gemini-2.0-flash", &auth);
        assert!(url.starts_with("https://cloudcode-pa.googleapis.com/v1internal"));
        assert!(url.ends_with(":generateContent"));
        assert!(!url.contains("generativelanguage.googleapis.com"));
        assert!(!url.contains("?key="));
    }

    #[test]
    fn api_key_url_uses_public_endpoint() {
        let auth = GeminiAuth::ExplicitKey("api-key-123".into());
        let url = GeminiModelProvider::build_generate_content_url("gemini-2.0-flash", &auth);
        assert!(url.contains("generativelanguage.googleapis.com/v1beta"));
        assert!(url.contains("models/gemini-2.0-flash"));
    }

    #[test]
    fn oauth_request_uses_bearer_auth_header() {
        let model_provider = test_model_provider(Some(test_oauth_auth("ya29.mock-token")));
        let auth = test_oauth_auth("ya29.mock-token");
        let url = GeminiModelProvider::build_generate_content_url("gemini-2.0-flash", &auth);
        let body = GenerateContentRequest {
            contents: vec![Content {
                role: Some("user".into()),
                parts: vec![Part::text("hello")],
            }],
            system_instruction: None,
            tools: None,
            tool_config: None,
            generation_config: GenerationConfig {
                temperature: Some(0.7),
                max_output_tokens: 8192,
                thinking_config: None,
            },
        };

        let request = model_provider
            .build_generate_content_request(
                &auth,
                &url,
                &body,
                "gemini-2.0-flash",
                true,
                Some("test-project"),
                Some("ya29.mock-token"),
            )
            .unwrap()
            .build()
            .unwrap();

        assert_eq!(
            request
                .headers()
                .get(AUTHORIZATION)
                .and_then(|h| h.to_str().ok()),
            Some("Bearer ya29.mock-token")
        );
    }

    #[test]
    fn oauth_request_wraps_payload_in_request_envelope() {
        let model_provider = test_model_provider(Some(test_oauth_auth("ya29.mock-token")));
        let auth = test_oauth_auth("ya29.mock-token");
        let url = GeminiModelProvider::build_generate_content_url("gemini-2.0-flash", &auth);
        let body = GenerateContentRequest {
            contents: vec![Content {
                role: Some("user".into()),
                parts: vec![Part::text("hello")],
            }],
            system_instruction: None,
            tools: None,
            tool_config: None,
            generation_config: GenerationConfig {
                temperature: Some(0.7),
                max_output_tokens: 8192,
                thinking_config: None,
            },
        };

        let request = model_provider
            .build_generate_content_request(
                &auth,
                &url,
                &body,
                "models/gemini-2.0-flash",
                true,
                Some("test-project"),
                Some("ya29.mock-token"),
            )
            .unwrap()
            .build()
            .unwrap();

        let payload = request
            .body()
            .and_then(|b| b.as_bytes())
            .expect("json request body should be bytes");
        let json: serde_json::Value = serde_json::from_slice(payload).unwrap();

        assert_eq!(json["model"], "gemini-2.0-flash");
        assert!(json.get("generationConfig").is_none());
        assert!(json.get("request").is_some());
        assert!(json["request"].get("generationConfig").is_some());
    }

    #[test]
    fn generate_content_uses_configured_max_tokens() {
        for (configured, expected) in [(None, 8192), (Some(0), 8192), (Some(1536), 1536)] {
            let provider = GeminiModelProvider::builder("test")
                .api_key(Some("test-key"))
                .max_tokens(configured)
                .build();
            let model = "gemini-2.5-flash";
            let body = provider.generate_content_body(
                vec![Content {
                    role: Some("user".into()),
                    parts: vec![Part::text("hello")],
                }],
                None,
                None,
            );
            let api_key_auth = provider.auth.as_ref().unwrap();
            let oauth_auth = test_oauth_auth("mock-token");
            for (auth, pointer) in [
                (api_key_auth, "/generationConfig/maxOutputTokens"),
                (&oauth_auth, "/request/generationConfig/maxOutputTokens"),
            ] {
                let url = GeminiModelProvider::build_generate_content_url(model, auth);
                let request = provider
                    .build_generate_content_request(auth, &url, &body, model, true, None, None)
                    .unwrap()
                    .build()
                    .unwrap();
                let payload = request.body().and_then(reqwest::Body::as_bytes).unwrap();
                let json: serde_json::Value = serde_json::from_slice(payload).unwrap();
                assert_eq!(
                    json.pointer(pointer).unwrap(),
                    expected,
                    "configured {configured:?} at {pointer}"
                );
            }
        }
    }

    #[test]
    fn api_key_request_uses_header_without_url_credential() {
        let model_provider =
            test_model_provider(Some(GeminiAuth::ExplicitKey("api-key-123".into())));
        let auth = GeminiAuth::ExplicitKey("api-key-123".into());
        let url = GeminiModelProvider::build_generate_content_url("gemini-2.0-flash", &auth);
        let body = GenerateContentRequest {
            contents: vec![Content {
                role: Some("user".into()),
                parts: vec![Part::text("hello")],
            }],
            system_instruction: None,
            tools: None,
            tool_config: None,
            generation_config: GenerationConfig {
                temperature: Some(0.7),
                max_output_tokens: 8192,
                thinking_config: None,
            },
        };

        let request = model_provider
            .build_generate_content_request(
                &auth,
                &url,
                &body,
                "gemini-2.0-flash",
                true,
                None,
                None,
            )
            .unwrap()
            .build()
            .unwrap();

        assert!(request.headers().get(AUTHORIZATION).is_none());
        assert_eq!(
            request
                .headers()
                .get(GOOGLE_API_KEY_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("api-key-123")
        );
        assert!(
            request
                .headers()
                .get(GOOGLE_API_KEY_HEADER)
                .expect("API key header")
                .is_sensitive()
        );
        assert!(!request.url().as_str().contains("api-key-123"));
        assert!(!request.url().query_pairs().any(|(name, _)| name == "key"));
    }

    #[test]
    fn api_key_probe_uses_header_without_url_credential() {
        let model_provider = test_model_provider(None);
        let request = model_provider
            .build_api_key_probe_request("api-key-123")
            .unwrap()
            .build()
            .unwrap();

        assert_eq!(
            request
                .headers()
                .get(GOOGLE_API_KEY_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("api-key-123")
        );
        assert!(
            request
                .headers()
                .get(GOOGLE_API_KEY_HEADER)
                .expect("API key header")
                .is_sensitive()
        );
        assert_eq!(
            request.url().as_str(),
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
    }

    #[test]
    fn api_key_header_rejects_control_characters_without_echoing_credential() {
        let credential = "api-key-123\r\ninjected: value";
        let error = GeminiModelProvider::sensitive_api_key_header(credential)
            .expect_err("control characters must be rejected");

        assert_eq!(
            error.to_string(),
            "Gemini API key contains invalid header characters"
        );
        assert!(!error.to_string().contains(credential));
    }

    #[test]
    fn request_serialization() {
        let request = GenerateContentRequest {
            contents: vec![Content {
                role: Some("user".to_string()),
                parts: vec![Part::text("Hello")],
            }],
            system_instruction: Some(Content {
                role: None,
                parts: vec![Part::text("You are helpful")],
            }),
            tools: None,
            tool_config: None,
            generation_config: GenerationConfig {
                temperature: Some(0.7),
                max_output_tokens: 8192,
                thinking_config: None,
            },
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"role\":\"user\""));
        assert!(json.contains("\"text\":\"Hello\""));
        assert!(json.contains("\"systemInstruction\""));
        assert!(!json.contains("\"system_instruction\""));
        assert!(json.contains("\"temperature\":0.7"));
        assert!(json.contains("\"maxOutputTokens\":8192"));
    }

    #[test]
    fn internal_request_includes_model() {
        let request = InternalGenerateContentEnvelope {
            model: "gemini-3-pro-preview".to_string(),
            project: Some("test-project".to_string()),
            user_prompt_id: Some("prompt-123".to_string()),
            request: InternalGenerateContentRequest {
                contents: vec![Content {
                    role: Some("user".to_string()),
                    parts: vec![Part::text("Hello")],
                }],
                system_instruction: None,
                tools: None,
                tool_config: None,
                generation_config: Some(GenerationConfig {
                    temperature: Some(0.7),
                    max_output_tokens: 8192,
                    thinking_config: None,
                }),
            },
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"model\":\"gemini-3-pro-preview\""));
        assert!(json.contains("\"request\""));
        assert!(json.contains("\"generationConfig\""));
        assert!(json.contains("\"maxOutputTokens\":8192"));
        assert!(json.contains("\"user_prompt_id\":\"prompt-123\""));
        assert!(json.contains("\"project\":\"test-project\""));
        assert!(json.contains("\"role\":\"user\""));
        assert!(json.contains("\"temperature\":0.7"));
    }

    #[test]
    fn internal_request_omits_generation_config_when_none() {
        let request = InternalGenerateContentEnvelope {
            model: "gemini-3-pro-preview".to_string(),
            project: Some("test-project".to_string()),
            user_prompt_id: None,
            request: InternalGenerateContentRequest {
                contents: vec![Content {
                    role: Some("user".to_string()),
                    parts: vec![Part::text("Hello")],
                }],
                system_instruction: None,
                tools: None,
                tool_config: None,
                generation_config: None,
            },
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(!json.contains("generationConfig"));
        assert!(json.contains("\"model\":\"gemini-3-pro-preview\""));
    }

    #[test]
    fn internal_request_includes_project() {
        let request = InternalGenerateContentEnvelope {
            model: "gemini-2.5-flash".to_string(),
            project: Some("my-gcp-project-id".to_string()),
            user_prompt_id: None,
            request: InternalGenerateContentRequest {
                contents: vec![Content {
                    role: Some("user".to_string()),
                    parts: vec![Part::text("Hello")],
                }],
                system_instruction: None,
                tools: None,
                tool_config: None,
                generation_config: None,
            },
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"project\":\"my-gcp-project-id\""));
    }

    #[test]
    fn creds_deserialize_with_expiry_date() {
        let json = r#"{
            "access_token": "ya29.test-token",
            "refresh_token": "1//test-refresh",
            "expiry_date": 4102444800000
        }"#;

        let creds: GeminiCliOAuthCreds = serde_json::from_str(json).unwrap();
        assert_eq!(creds.access_token.as_deref(), Some("ya29.test-token"));
        assert_eq!(creds.refresh_token.as_deref(), Some("1//test-refresh"));
        assert_eq!(creds.expiry_date, Some(4_102_444_800_000));
        assert!(creds.expiry.is_none());
    }

    #[test]
    fn creds_deserialize_accepts_camel_case_fields() {
        let json = r#"{
            "access_token": "ya29.test-token",
            "idToken": "header.payload.sig",
            "refresh_token": "1//test-refresh",
            "clientId": "test-client-id",
            "clientSecret": "test-client-secret",
            "expiryDate": 4102444800000
        }"#;

        let creds: GeminiCliOAuthCreds = serde_json::from_str(json).unwrap();
        assert_eq!(creds.id_token.as_deref(), Some("header.payload.sig"));
        assert_eq!(creds.client_id.as_deref(), Some("test-client-id"));
        assert_eq!(creds.client_secret.as_deref(), Some("test-client-secret"));
        assert_eq!(creds.expiry_date, Some(4_102_444_800_000));
    }

    #[test]
    fn oauth_retry_detection_for_generation_config_rejection() {
        // Bare quotes (e.g. pre-parsed error string)
        let err =
            "Invalid JSON payload received. Unknown name \"generationConfig\": Cannot find field.";
        assert!(
            GeminiModelProvider::should_retry_oauth_without_generation_config(
                StatusCode::BAD_REQUEST,
                err
            )
        );
        // JSON-escaped quotes (raw response body from Google API)
        let err_json = r#"Invalid JSON payload received. Unknown name \"generationConfig\": Cannot find field."#;
        assert!(
            GeminiModelProvider::should_retry_oauth_without_generation_config(
                StatusCode::BAD_REQUEST,
                err_json
            )
        );
        assert!(
            !GeminiModelProvider::should_retry_oauth_without_generation_config(
                StatusCode::UNAUTHORIZED,
                err
            )
        );
        assert!(
            !GeminiModelProvider::should_retry_oauth_without_generation_config(
                StatusCode::BAD_REQUEST,
                "something else"
            )
        );
    }

    #[test]
    fn response_deserialization() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "parts": [{"text": "Hello there!"}]
                }
            }]
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        assert!(response.candidates.is_some());
        let text = response
            .candidates
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .content
            .unwrap()
            .parts
            .into_iter()
            .next()
            .unwrap()
            .text;
        assert_eq!(text, Some("Hello there!".to_string()));
    }

    #[test]
    fn error_response_deserialization() {
        let json = r#"{
            "error": {
                "message": "Invalid API key"
            }
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        assert!(response.error.is_some());
        assert_eq!(response.error.unwrap().message, "Invalid API key");
    }

    #[test]
    fn internal_response_deserialization() {
        let json = r#"{
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [{"text": "Hello from internal"}]
                    }
                }]
            }
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let text = response
            .into_effective_response()
            .candidates
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .content
            .unwrap()
            .parts
            .into_iter()
            .next()
            .unwrap()
            .text;
        assert_eq!(text, Some("Hello from internal".to_string()));
    }

    // ── Thinking model response tests ──────────────────────────────────────

    #[test]
    fn thinking_response_extracts_non_thinking_text() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "parts": [
                        {"thought": true, "text": "Let me think about this..."},
                        {"text": "The answer is 42."},
                        {"thoughtSignature": "c2lnbmF0dXJl"}
                    ]
                }
            }]
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let candidate = response.candidates.unwrap().into_iter().next().unwrap();
        let text = candidate.content.unwrap().effective_text();
        assert_eq!(text, Some("The answer is 42.".to_string()));
    }

    #[test]
    fn non_thinking_response_unaffected() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "parts": [{"text": "Hello there!"}]
                }
            }]
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let candidate = response.candidates.unwrap().into_iter().next().unwrap();
        let text = candidate.content.unwrap().effective_text();
        assert_eq!(text, Some("Hello there!".to_string()));
    }

    #[test]
    fn thinking_only_response_falls_back_to_thinking_text() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "parts": [
                        {"thought": true, "text": "I need more context..."},
                        {"thoughtSignature": "c2lnbmF0dXJl"}
                    ]
                }
            }]
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let candidate = response.candidates.unwrap().into_iter().next().unwrap();
        let text = candidate.content.unwrap().effective_text();
        assert_eq!(text, Some("I need more context...".to_string()));
    }

    #[test]
    fn empty_parts_returns_none() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "parts": []
                }
            }]
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let candidate = response.candidates.unwrap().into_iter().next().unwrap();
        let text = candidate.content.unwrap().effective_text();
        assert_eq!(text, None);
    }

    #[test]
    fn multiple_text_parts_concatenated() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "parts": [
                        {"text": "Part one. "},
                        {"text": "Part two."}
                    ]
                }
            }]
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let candidate = response.candidates.unwrap().into_iter().next().unwrap();
        let text = candidate.content.unwrap().effective_text();
        assert_eq!(text, Some("Part one. Part two.".to_string()));
    }

    #[test]
    fn thought_signature_only_parts_skipped() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "parts": [
                        {"thoughtSignature": "c2lnbmF0dXJl"}
                    ]
                }
            }]
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let candidate = response.candidates.unwrap().into_iter().next().unwrap();
        let text = candidate.content.unwrap().effective_text();
        assert_eq!(text, None);
    }

    #[test]
    fn internal_response_thinking_model() {
        let json = r#"{
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [
                            {"thought": true, "text": "reasoning..."},
                            {"text": "final answer"}
                        ]
                    }
                }]
            }
        }"#;

        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let effective = response.into_effective_response();
        let candidate = effective.candidates.unwrap().into_iter().next().unwrap();
        let text = candidate.content.unwrap().effective_text();
        assert_eq!(text, Some("final answer".to_string()));
    }

    #[tokio::test]
    async fn warmup_without_key_is_noop() {
        let model_provider = test_model_provider(None);
        let result = model_provider.warmup().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn warmup_oauth_is_noop() {
        let model_provider = test_model_provider(Some(test_oauth_auth("ya29.mock-token")));
        let result = model_provider.warmup().await;
        assert!(result.is_ok());
    }

    #[test]
    fn discover_oauth_cred_paths_does_not_panic() {
        let _paths = GeminiModelProvider::discover_oauth_cred_paths();
    }

    #[tokio::test]
    async fn rotate_oauth_without_alternatives_returns_false() {
        let state = Arc::new(tokio::sync::Mutex::new(OAuthTokenState {
            access_token: "ya29.mock".to_string(),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            expiry_millis: None,
        }));
        let model_provider = test_model_provider(Some(GeminiAuth::OAuthToken(state.clone())));
        assert!(!model_provider.rotate_oauth_credential(&state).await);
    }

    #[test]
    fn response_parses_usage_metadata() {
        let json = r#"{
            "candidates": [{"content": {"parts": [{"text": "Hello"}]}}],
            "usageMetadata": {"promptTokenCount": 120, "candidatesTokenCount": 40}
        }"#;
        let resp: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let usage = resp.usage_metadata.unwrap();
        assert_eq!(usage.prompt_token_count, Some(120));
        assert_eq!(usage.candidates_token_count, Some(40));
    }

    #[test]
    fn response_usage_metadata_maps_to_token_usage() {
        let usage = GeminiUsageMetadata {
            prompt_token_count: Some(120),
            candidates_token_count: Some(40),
            cached_content_token_count: None,
            thoughts_token_count: None,
            total_token_count: None,
        };

        let token_usage =
            GeminiModelProvider::token_usage_from_metadata(usage).expect("usage counts should map");

        assert_eq!(token_usage.input_tokens, Some(120));
        assert_eq!(token_usage.output_tokens, Some(40));
        assert_eq!(token_usage.cached_input_tokens, None);
    }

    #[test]
    fn empty_usage_metadata_maps_to_none() {
        let usage = GeminiUsageMetadata {
            prompt_token_count: None,
            candidates_token_count: None,
            cached_content_token_count: None,
            thoughts_token_count: None,
            total_token_count: None,
        };

        assert!(GeminiModelProvider::token_usage_from_metadata(usage).is_none());
    }

    #[test]
    fn wrapped_response_preserves_outer_usage_metadata() {
        let json = r#"{
            "usageMetadata": {"promptTokenCount": 120, "candidatesTokenCount": 40},
            "response": {
                "candidates": [{"content": {"parts": [{"text": "Hello"}]}}]
            }
        }"#;

        let resp: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let effective = resp.into_effective_response();
        let usage = effective.usage_metadata.unwrap();

        assert_eq!(usage.prompt_token_count, Some(120));
        assert_eq!(usage.candidates_token_count, Some(40));
    }

    #[test]
    fn wrapped_response_prefers_inner_usage_metadata() {
        let json = r#"{
            "usageMetadata": {"promptTokenCount": 120, "candidatesTokenCount": 40},
            "response": {
                "candidates": [{"content": {"parts": [{"text": "Hello"}]}}],
                "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 2}
            }
        }"#;

        let resp: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let effective = resp.into_effective_response();
        let usage = effective.usage_metadata.unwrap();

        assert_eq!(usage.prompt_token_count, Some(5));
        assert_eq!(usage.candidates_token_count, Some(2));
    }

    #[test]
    fn response_parses_without_usage_metadata() {
        let json = r#"{"candidates": [{"content": {"parts": [{"text": "Hello"}]}}]}"#;
        let resp: GenerateContentResponse = serde_json::from_str(json).unwrap();
        assert!(resp.usage_metadata.is_none());
    }

    #[tokio::test]
    async fn warmup_managed_oauth_requires_auth_service() {
        let model_provider = test_model_provider(Some(GeminiAuth::ManagedOAuth));

        let result = model_provider.warmup().await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("ManagedOAuth requires auth_service")
        );
    }

    #[tokio::test]
    async fn warmup_cli_oauth_skips_validation() {
        let model_provider = test_model_provider(Some(test_oauth_auth("fake_token")));
        let result = model_provider.warmup().await;
        // Should succeed without making HTTP requests
        assert!(result.is_ok());
    }

    // ── Part enum serialization tests ────────────────────────────────────

    #[test]
    fn part_text_serializes_as_text_object() {
        let part = Part::text("hello");
        let json = serde_json::to_value(&part).unwrap();
        assert_eq!(json, serde_json::json!({"text": "hello"}));
    }

    #[test]
    fn part_inline_serializes_as_inline_data_object() {
        let part = Part::Inline {
            inline_data: InlineData {
                mime_type: "image/png".to_string(),
                data: "iVBOR...".to_string(),
            },
        };
        let json = serde_json::to_value(&part).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"inline_data": {"mime_type": "image/png", "data": "iVBOR..."}})
        );
    }

    #[test]
    fn part_text_constructor_accepts_string_and_str() {
        let from_str = Part::text("hello");
        let from_string = Part::text(String::from("hello"));
        // Both should serialize identically
        assert_eq!(
            serde_json::to_value(&from_str).unwrap(),
            serde_json::to_value(&from_string).unwrap(),
        );
    }

    #[test]
    fn content_with_mixed_parts_serializes_correctly() {
        let content = Content {
            role: Some("user".to_string()),
            parts: vec![
                Part::text("Describe this image:"),
                Part::Inline {
                    inline_data: InlineData {
                        mime_type: "image/jpeg".to_string(),
                        data: "/9j/4AAQ...".to_string(),
                    },
                },
            ],
        };
        let json = serde_json::to_value(&content).unwrap();
        let parts = json["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert!(parts[0].get("text").is_some());
        assert!(parts[1].get("inline_data").is_some());
    }

    // ── build_parts tests ────────────────────────────────────────────────

    #[test]
    fn build_parts_plain_text_returns_single_text_part() {
        let parts = build_parts("Hello, world!");
        assert_eq!(parts.len(), 1);
        assert_eq!(
            serde_json::to_value(&parts[0]).unwrap(),
            serde_json::json!({"text": "Hello, world!"})
        );
    }

    #[test]
    fn build_parts_empty_string_returns_single_text_part() {
        let parts = build_parts("");
        assert_eq!(parts.len(), 1);
        // Falls back to original content when no markers and trimmed is empty
        assert_eq!(
            serde_json::to_value(&parts[0]).unwrap(),
            serde_json::json!({"text": ""})
        );
    }

    #[test]
    fn build_parts_extracts_data_uri_as_inline_part() {
        let content = "Check this [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]";
        let parts = build_parts(content);
        assert_eq!(parts.len(), 2);
        // First part is text
        assert_eq!(
            serde_json::to_value(&parts[0]).unwrap(),
            serde_json::json!({"text": "Check this"})
        );
        // Second part is inline image
        assert_eq!(
            serde_json::to_value(&parts[1]).unwrap(),
            serde_json::json!({"inline_data": {"mime_type": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"}})
        );
    }

    #[test]
    fn build_parts_multiple_images() {
        let content = "Image A: [IMAGE:data:image/png;base64,AAAA] Image B: [IMAGE:data:image/jpeg;base64,BBBB]";
        let parts = build_parts(content);
        assert_eq!(parts.len(), 3); // text + 2 images
        // Verify both inline parts
        let inline_parts: Vec<_> = parts
            .iter()
            .filter(|p| matches!(p, Part::Inline { .. }))
            .collect();
        assert_eq!(inline_parts.len(), 2);
    }

    #[test]
    fn build_parts_ignores_non_data_uri_markers() {
        // File paths and URLs are not data URIs — build_parts should only
        // extract data: URIs, leaving non-data markers as stripped text.
        let content = "Look [IMAGE:/tmp/photo.png]";
        let parts = build_parts(content);
        // parse_image_markers extracts the marker, but build_parts only
        // converts data: URIs to inline parts. The text remains.
        for part in &parts {
            assert!(matches!(part, Part::Text { .. }));
        }
    }

    #[test]
    fn build_parts_image_only_still_produces_inline_part() {
        let content = "[IMAGE:data:image/gif;base64,R0lGODlh]";
        let parts = build_parts(content);
        // Should have just the inline part (text is empty after marker removal)
        assert_eq!(parts.len(), 1);
        assert!(matches!(&parts[0], Part::Inline { .. }));
    }

    // ── chat_with_history uses build_parts for user messages ─────────────

    #[test]
    fn chat_with_history_maps_roles_correctly() {
        let messages = vec![
            ChatMessage::system("You are helpful"),
            ChatMessage::user("Hello [IMAGE:data:image/png;base64,AA==]"),
        ];

        let (contents, system_instruction) =
            GeminiModelProvider::build_chat_contents(&messages, None)
                .expect("user-anchored history must build");

        let system_instruction = system_instruction.expect("system prompt should be separated");
        assert_eq!(system_instruction.role, None);
        assert!(
            matches!(&system_instruction.parts[0], Part::Text { text } if text == "You are helpful")
        );

        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0].role.as_deref(), Some("user"));
        assert!(
            contents[0]
                .parts
                .iter()
                .any(|p| matches!(p, Part::Inline { .. }))
        );
    }

    #[test]
    fn chat_contents_preserves_trailing_model_turn_and_appends_user_continuation() {
        let messages = vec![
            ChatMessage::system("You are helpful"),
            ChatMessage::user("Hello"),
            ChatMessage::assistant("I see the image"),
        ];

        let (contents, _system_instruction) =
            GeminiModelProvider::build_chat_contents(&messages, None)
                .expect("history with a prior user turn must build");

        // the model turn is the context a continuation needs, so it is kept
        // and the request is anchored with a final user continuation turn
        assert_eq!(contents.len(), 3, "model turn must be preserved");
        assert_eq!(contents[0].role.as_deref(), Some("user"));
        assert_eq!(contents[1].role.as_deref(), Some("model"));
        assert!(
            matches!(&contents[1].parts[0], Part::Text { text } if text == "I see the image"),
            "the assistant context must survive the request build"
        );
        assert_eq!(contents[2].role.as_deref(), Some("user"));
        assert!(matches!(&contents[2].parts[0], Part::Text { text } if text == "[continue]"));
    }

    #[test]
    fn chat_contents_model_only_history_fails_explicitly() {
        let messages = vec![ChatMessage::assistant("I see the image")];

        let result = GeminiModelProvider::build_chat_contents(&messages, None);

        let err = result.expect_err("model-only history must fail instead of losing context");
        assert!(
            err.to_string()
                .contains("history ends on model turns but contains no user turn"),
            "error should name the anchoring problem, got: {err}"
        );
    }

    #[test]
    fn chat_contents_empty_history_falls_back_to_bare_continue() {
        let messages = vec![ChatMessage::system("You are helpful")];

        let (contents, _system_instruction) =
            GeminiModelProvider::build_chat_contents(&messages, None)
                .expect("system-only history must build with a bare anchor turn");

        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0].role.as_deref(), Some("user"));
        assert!(matches!(&contents[0].parts[0], Part::Text { text } if text == "[continue]"));
    }

    #[test]
    fn chat_contents_ending_on_user_turn_is_untouched() {
        let messages = vec![
            ChatMessage::user("Hello"),
            ChatMessage::assistant("Hi"),
            ChatMessage::user("Now continue"),
        ];

        let (contents, _system_instruction) =
            GeminiModelProvider::build_chat_contents(&messages, None)
                .expect("history already ending on a user turn must build");

        assert_eq!(contents.len(), 3, "no synthetic turn may be appended");
        assert!(
            !contents.iter().any(|c| {
                c.parts
                    .iter()
                    .any(|p| matches!(p, Part::Text { text } if text == "[continue]"))
            }),
            "no [continue] placeholder may appear"
        );
    }

    #[test]
    fn chat_contents_append_tool_instructions_to_system_prompt() {
        let messages = vec![
            ChatMessage::system("You are helpful"),
            ChatMessage::user("Hello"),
        ];

        let (_contents, system_instruction) =
            GeminiModelProvider::build_chat_contents(&messages, Some("Use tools carefully"))
                .expect("user-anchored history must build");

        let system_instruction = system_instruction.expect("system prompt should include tools");
        assert!(
            matches!(&system_instruction.parts[0], Part::Text { text } if text == "You are helpful\n\nUse tools carefully")
        );
    }

    #[test]
    fn chat_contents_create_system_prompt_from_tool_instructions() {
        let messages = vec![ChatMessage::user("Hello")];

        let (_contents, system_instruction) =
            GeminiModelProvider::build_chat_contents(&messages, Some("Use tools carefully"))
                .expect("user-anchored history must build");

        let system_instruction =
            system_instruction.expect("tool instructions should be system prompt");
        assert!(
            matches!(&system_instruction.parts[0], Part::Text { text } if text == "Use tools carefully")
        );
    }

    // ── Modern Gemini generateContent parity tests ───────────────────────

    #[test]
    fn capabilities_advertise_native_tools_caching_and_thinking() {
        let provider = GeminiModelProvider::builder("default")
            .api_key(Some("k"))
            .build();
        let caps = provider.capabilities();
        assert!(caps.vision);
        assert!(caps.native_tool_calling);
        assert!(caps.prompt_caching);
        assert!(caps.extended_thinking);
        assert!(provider.supports_native_tools());
        assert_eq!(provider.default_wire_api(), "generate_content");

        let restricted = GeminiModelProvider::builder("restricted")
            .api_key(Some("k"))
            .vision_enabled(Some(false))
            .native_tools_enabled(Some(false))
            .build();
        let caps2 = restricted.capabilities();
        assert!(!caps2.vision);
        assert!(!caps2.native_tool_calling);
        assert!(caps2.prompt_caching);
        assert!(caps2.extended_thinking);
    }

    #[test]
    fn usage_metadata_maps_cached_and_thought_tokens() {
        let usage = GeminiUsageMetadata {
            prompt_token_count: Some(500),
            candidates_token_count: Some(80),
            cached_content_token_count: Some(300),
            thoughts_token_count: Some(45),
            total_token_count: Some(625),
        };
        let mapped = GeminiModelProvider::token_usage_from_metadata(usage).unwrap();
        assert_eq!(mapped.input_tokens, Some(500));
        assert_eq!(mapped.output_tokens, Some(125));
        assert_eq!(mapped.cached_input_tokens, Some(300));
        assert_eq!(mapped.reasoning_tokens, Some(45));
        assert_eq!(mapped.provider_total_tokens, Some(625));
    }

    #[test]
    fn response_usage_keeps_thought_and_total_token_counts() {
        let json = r#"{
            "candidates": [{"content": {"parts": [{"text": "Hello"}]}}],
            "usageMetadata": {
                "promptTokenCount": 500,
                "cachedContentTokenCount": 300,
                "candidatesTokenCount": 80,
                "thoughtsTokenCount": 45,
                "toolUsePromptTokenCount": 12,
                "totalTokenCount": 637
            }
        }"#;
        let resp: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let usage = GeminiModelProvider::token_usage_from_metadata(resp.usage_metadata.unwrap())
            .expect("usage counts should map");

        assert_eq!(usage.output_tokens, Some(125));
        assert_eq!(usage.cached_input_tokens, Some(300));
        assert_eq!(usage.reasoning_tokens, Some(45));
        assert_eq!(usage.provider_total_tokens, Some(637));
    }

    #[test]
    fn convert_tools_cleans_gemini_unsupported_schema_keywords() {
        let provider = GeminiModelProvider::builder("default")
            .api_key(Some("k"))
            .build();
        let tool = ToolSpec {
            name: "lookup".into(),
            description: "Look up record".into(),
            parameters: Arc::new(json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "id": { "type": "string", "minLength": 1 }
                },
                "required": ["id"],
                "allOf": [
                    {
                        "if": { "properties": { "id": { "const": "a" } } },
                        "then": { "required": ["id"] }
                    },
                    {
                        "if": { "properties": { "id": { "const": "b" } } },
                        "then": { "required": ["id"] }
                    }
                ],
                "if": {
                    "required": ["id"],
                    "properties": { "id": { "enum": ["a"] } }
                },
                "then": { "required": ["id"] },
                "else": { "required": [] }
            })),
            output: None,
            param_domains: std::collections::BTreeMap::new(),
        };
        let tools = [tool];
        match provider.convert_tools(&tools) {
            ToolsPayload::Gemini {
                function_declarations,
            } => {
                assert_eq!(function_declarations.len(), 1);
                let params = &function_declarations[0]["parameters"];
                for unsupported in [
                    "$schema",
                    "additionalProperties",
                    "if",
                    "then",
                    "else",
                    "allOf",
                ] {
                    assert!(
                        params.get(unsupported).is_none(),
                        "unexpected {unsupported}"
                    );
                }
                assert!(params["properties"]["id"].get("minLength").is_none());
                assert_eq!(params["properties"]["id"]["type"], "string");
            }
            other => panic!("expected ToolsPayload::Gemini, got {other:?}"),
        }
        let native_tools = provider
            .build_native_gemini_tools(Some(&tools))
            .expect("native tools must be built");
        assert_eq!(native_tools.len(), 1);
        assert_eq!(native_tools[0].function_declarations.len(), 1);
        let native_params = &native_tools[0].function_declarations[0]["parameters"];
        for unsupported in [
            "$schema",
            "additionalProperties",
            "if",
            "then",
            "else",
            "allOf",
        ] {
            assert!(
                native_params.get(unsupported).is_none(),
                "unexpected native {unsupported}"
            );
        }
        assert!(native_params["properties"]["id"].get("minLength").is_none());
        assert_eq!(native_params["properties"]["id"]["type"], "string");
    }

    #[test]
    fn chat_contents_round_trips_thought_signatures_and_coalesces_parallel_tool_results() {
        let assistant_payload = json!({
            "content": "Checking both files",
            "reasoning_content": encode_replay_thoughts(&[ReplayThoughtBlock {
                text: Some("Inspecting A and B".into()),
                signature: Some("sig-thought-1".into()),
            }]),
            "tool_calls": [
                {
                    "id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"a.rs\"}",
                    "extra_content": wrap_tool_thought_signature(Some("sig-fc-1".into())),
                },
                {
                    "id": "call_2",
                    "name": "read_file",
                    "arguments": "{\"path\":\"b.rs\"}",
                }
            ]
        })
        .to_string();
        let tool_1 = json!({
            "tool_call_id": "call_1",
            "content": "contents of a"
        })
        .to_string();
        let tool_2 = json!({
            "tool_call_id": "call_2",
            "content": "{\"lines\": 42}"
        })
        .to_string();

        let messages = vec![
            ChatMessage::user("Compare a.rs and b.rs"),
            ChatMessage::assistant(assistant_payload),
            ChatMessage::tool(tool_1),
            ChatMessage::tool(tool_2),
        ];

        let (contents, _) =
            GeminiModelProvider::build_chat_contents(&messages, None).expect("build contents");
        assert_eq!(
            contents.len(),
            3,
            "parallel tool results must coalesce into one user turn"
        );
        assert_eq!(contents[1].role.as_deref(), Some("model"));
        let model_json = serde_json::to_value(&contents[1]).unwrap();
        assert_eq!(model_json["parts"][0]["thought"], true);
        assert_eq!(model_json["parts"][0]["thoughtSignature"], "sig-thought-1");
        assert_eq!(model_json["parts"][1]["text"], "Checking both files");
        assert_eq!(model_json["parts"][2]["functionCall"]["name"], "read_file");
        assert_eq!(model_json["parts"][2]["thoughtSignature"], "sig-fc-1");

        assert_eq!(contents[2].role.as_deref(), Some("user"));
        let tool_json = serde_json::to_value(&contents[2]).unwrap();
        assert_eq!(tool_json["parts"].as_array().unwrap().len(), 2);
        assert_eq!(tool_json["parts"][0]["functionResponse"]["id"], "call_1");
        assert_eq!(
            tool_json["parts"][0]["functionResponse"]["name"],
            "read_file"
        );
        assert_eq!(
            tool_json["parts"][0]["functionResponse"]["response"]["result"],
            "contents of a"
        );
        assert_eq!(
            tool_json["parts"][1]["functionResponse"]["response"]["lines"],
            42
        );
    }

    #[tokio::test]
    async fn generate_content_native_tools_thinking_and_cached_usage() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        let server = MockServer::start().await;

        struct ToolCallResponder;
        impl Respond for ToolCallResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(
                    body["tools"][0]["functionDeclarations"][0]["name"],
                    "read_file"
                );
                assert!(
                    body.get("cachedContent").is_none(),
                    "explicit cachedContent must not be sent alongside live systemInstruction/tools"
                );
                assert_eq!(
                    body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                    "high"
                );
                assert!(
                    body["generationConfig"]["thinkingConfig"]
                        .get("thinkingBudget")
                        .is_none(),
                    "Gemini 3/4 models must use thinkingLevel, not thinkingBudget"
                );
                assert_eq!(
                    body["generationConfig"]["thinkingConfig"]["includeThoughts"],
                    true
                );

                ResponseTemplate::new(200).set_body_json(json!({
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [
                                { "thought": true, "text": "Need to open config.toml" },
                                {
                                    "functionCall": {
                                        "id": "call_gem_1",
                                        "name": "read_file",
                                        "args": { "path": "config.toml" }
                                    },
                                    "thoughtSignature": "sig-gemini-4"
                                }
                            ]
                        }
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 200,
                        "candidatesTokenCount": 30,
                        "thoughtsTokenCount": 20,
                        "cachedContentTokenCount": 150
                    }
                }))
            }
        }

        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-4-hydrogen:generateContent"))
            .and(header("x-goog-api-key", "test-key"))
            .respond_with(ToolCallResponder)
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("test-key"))
            .build();

        let tool = ToolSpec {
            name: "read_file".into(),
            description: "Read file".into(),
            parameters: Arc::new(json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            })),
            output: None,
            param_domains: std::collections::BTreeMap::new(),
        };
        let messages = vec![ChatMessage::user("Inspect config.toml")];
        let tools = [tool];
        let req = ProviderChatRequest::new(&messages)
            .with_tools(&tools)
            .with_thinking(NativeThinkingParams {
                budget_tokens: 16_000,
                display: Some(ThinkingDisplay::Summarized),
            });

        let resp = provider
            .chat(req, "gemini-4-hydrogen", Some(0.5))
            .await
            .expect("generateContent native tool call should succeed");

        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id, "call_gem_1");
        assert_eq!(resp.tool_calls[0].name, "read_file");
        assert_eq!(
            extract_tool_thought_signature(resp.tool_calls[0].extra_content.as_ref()).as_deref(),
            Some("sig-gemini-4")
        );
        assert!(
            resp.reasoning_content
                .as_deref()
                .is_some_and(|r| r.contains("Need to open config.toml"))
        );
        let usage = resp.usage.expect("usage expected");
        assert_eq!(usage.input_tokens, Some(200));
        assert_eq!(usage.output_tokens, Some(50));
        assert_eq!(usage.cached_input_tokens, Some(150));

        // Verify the Gemini 4 off path (`think = false`) and `reasoning_effort = "minimal"`
        // both fall back to the lowest supported level (`low`), never `minimal`.
        let off_server = MockServer::start().await;

        struct OffPathResponder;
        impl Respond for OffPathResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let thinking = &body["generationConfig"]["thinkingConfig"];
                assert_eq!(
                    thinking["thinkingLevel"], "low",
                    "Gemini 4 must fall back to low instead of unsupported minimal: {thinking}"
                );
                assert!(
                    thinking.get("thinkingBudget").is_none(),
                    "Gemini 4 must not emit thinkingBudget: {thinking}"
                );
                let user_text = body["contents"][0]["parts"][0]["text"].as_str().unwrap();
                if user_text == "think-off" {
                    assert_eq!(thinking["includeThoughts"], false);
                } else {
                    assert_eq!(thinking["includeThoughts"], true);
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [{ "text": user_text }] }
                    }]
                }))
            }
        }

        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-4-hydrogen:generateContent"))
            .and(header("x-goog-api-key", "test-key"))
            .respond_with(OffPathResponder)
            .mount(&off_server)
            .await;

        let off_base_url = format!("{}/v1beta", off_server.uri());
        let off_provider = GeminiModelProvider::builder("default")
            .base_url(Some(&off_base_url))
            .api_key(Some("test-key"))
            .think(Some(false))
            .build();
        let off_messages = vec![ChatMessage::user("think-off")];
        let off_resp = off_provider
            .chat(
                ProviderChatRequest::new(&off_messages),
                "gemini-4-hydrogen",
                None,
            )
            .await
            .expect("Gemini 4 think=false request should succeed");
        assert_eq!(off_resp.text.as_deref(), Some("think-off"));

        let minimal_provider = GeminiModelProvider::builder("default")
            .base_url(Some(&off_base_url))
            .api_key(Some("test-key"))
            .reasoning_effort(Some("minimal".into()))
            .build();
        let min_messages = vec![ChatMessage::user("effort-minimal")];
        let min_resp = minimal_provider
            .chat(
                ProviderChatRequest::new(&min_messages),
                "gemini-4-hydrogen",
                None,
            )
            .await
            .expect("Gemini 4 reasoning_effort=minimal request should succeed");
        assert_eq!(min_resp.text.as_deref(), Some("effort-minimal"));
    }

    #[tokio::test]
    async fn generate_content_reasoning_effort_uses_thinking_budget_for_gemini_25_and_level_for_3_4()
     {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        let server = MockServer::start().await;

        struct BudgetResponder;
        impl Respond for BudgetResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let thinking = &body["generationConfig"]["thinkingConfig"];
                assert_eq!(thinking["thinkingBudget"], 24_576);
                assert!(
                    thinking.get("thinkingLevel").is_none(),
                    "Gemini 2.5 models must not emit thinkingLevel: {thinking}"
                );
                assert_eq!(thinking["includeThoughts"], true);
                ResponseTemplate::new(200).set_body_json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [{ "text": "ok-25" }] }
                    }]
                }))
            }
        }

        struct LevelResponder;
        impl Respond for LevelResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let thinking = &body["generationConfig"]["thinkingConfig"];
                assert_eq!(thinking["thinkingLevel"], "high");
                assert!(
                    thinking.get("thinkingBudget").is_none(),
                    "Gemini 3/4 models must not emit thinkingBudget for reasoning_effort: {thinking}"
                );
                assert_eq!(thinking["includeThoughts"], true);
                ResponseTemplate::new(200).set_body_json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [{ "text": "ok-3" }] }
                    }]
                }))
            }
        }

        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-2.5-flash-lite:generateContent"))
            .and(header("x-goog-api-key", "test-key"))
            .respond_with(BudgetResponder)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-3-pro-preview:generateContent"))
            .and(header("x-goog-api-key", "test-key"))
            .respond_with(LevelResponder)
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("test-key"))
            .reasoning_effort(Some("high".into()))
            .build();

        let messages = vec![ChatMessage::user("Hello")];
        let resp_25 = provider
            .chat(
                ProviderChatRequest::new(&messages),
                "gemini-2.5-flash-lite",
                None,
            )
            .await
            .expect("Gemini 2.5 reasoning_effort request should succeed");
        assert_eq!(resp_25.text.as_deref(), Some("ok-25"));

        let resp_3 = provider
            .chat(
                ProviderChatRequest::new(&messages),
                "gemini-3-pro-preview",
                None,
            )
            .await
            .expect("Gemini 3 reasoning_effort request should succeed");
        assert_eq!(resp_3.text.as_deref(), Some("ok-3"));
    }

    #[test]
    fn think_false_and_minimal_effort_respect_model_thinking_profiles() {
        let off_provider = GeminiModelProvider::builder("default")
            .api_key(Some("test-key"))
            .think(Some(false))
            .build();

        // Gemini 2.5 Flash allows budget 0 to disable thinking.
        let json_25_flash = serde_json::to_value(
            off_provider
                .resolve_thinking_for_generate_content("gemini-2.5-flash", None)
                .expect("thinking config for 2.5 flash"),
        )
        .unwrap();
        assert_eq!(json_25_flash["thinkingBudget"], 0);
        assert!(json_25_flash.get("thinkingLevel").is_none());
        assert_eq!(json_25_flash["includeThoughts"], false);

        // Gemini 2.5 Pro cannot disable thinking; clamp to its positive minimum budget (128).
        let json_25_pro = serde_json::to_value(
            off_provider
                .resolve_thinking_for_generate_content("gemini-2.5-pro", None)
                .expect("thinking config for 2.5 pro"),
        )
        .unwrap();
        assert_eq!(json_25_pro["thinkingBudget"], 128);
        assert!(json_25_pro.get("thinkingLevel").is_none());
        assert_eq!(json_25_pro["includeThoughts"], false);

        // Gemini 3 Flash variants allowlisted for `minimal` emit `minimal`.
        for model in ["gemini-3-flash", "gemini-3.5-flash-lite"] {
            let json_flash = serde_json::to_value(
                off_provider
                    .resolve_thinking_for_generate_content(model, None)
                    .expect("thinking config for 3.x flash"),
            )
            .unwrap();
            assert_eq!(json_flash["thinkingLevel"], "minimal", "model={model}");
            assert!(json_flash.get("thinkingBudget").is_none());
            assert_eq!(json_flash["includeThoughts"], false);
        }

        // Gemini 4, gemini-3.8-flash, and Gemini 3 Pro exclude `minimal` and fall back to `low`.
        for model in [
            "gemini-4-hydrogen",
            "gemini-3.8-flash",
            "gemini-3-pro-preview",
        ] {
            let json_low = serde_json::to_value(
                off_provider
                    .resolve_thinking_for_generate_content(model, None)
                    .expect("thinking config for low-floor model"),
            )
            .unwrap();
            assert_eq!(json_low["thinkingLevel"], "low", "model={model}");
            assert!(json_low.get("thinkingBudget").is_none());
            assert_eq!(json_low["includeThoughts"], false);
        }

        // Explicit `reasoning_effort = "minimal"` follows the same model-capability rules.
        let minimal_provider = GeminiModelProvider::builder("default")
            .api_key(Some("test-key"))
            .reasoning_effort(Some("minimal".into()))
            .build();

        let min_4 = serde_json::to_value(
            minimal_provider
                .resolve_thinking_for_generate_content("gemini-4-hydrogen", None)
                .expect("minimal effort on gemini-4"),
        )
        .unwrap();
        assert_eq!(min_4["thinkingLevel"], "low");
        assert!(min_4.get("thinkingBudget").is_none());

        let min_38 = serde_json::to_value(
            minimal_provider
                .resolve_thinking_for_generate_content("gemini-3.8-flash", None)
                .expect("minimal effort on gemini-3.8-flash"),
        )
        .unwrap();
        assert_eq!(min_38["thinkingLevel"], "low");

        let min_3_flash = serde_json::to_value(
            minimal_provider
                .resolve_thinking_for_generate_content("gemini-3-flash", None)
                .expect("minimal effort on gemini-3-flash"),
        )
        .unwrap();
        assert_eq!(min_3_flash["thinkingLevel"], "minimal");

        let min_25_pro = serde_json::to_value(
            minimal_provider
                .resolve_thinking_for_generate_content("gemini-2.5-pro", None)
                .expect("minimal effort on gemini-2.5-pro"),
        )
        .unwrap();
        assert_eq!(min_25_pro["thinkingBudget"], 128);
    }

    #[test]
    fn gemini_reports_single_tool_rounds_unsupported() {
        let provider = GeminiModelProvider::builder("default")
            .api_key(Some("test-key"))
            .native_tools_enabled(Some(true))
            .build();
        assert!(provider.supports_native_tools());
        assert!(!provider.supports_single_tool_rounds("gemini-4-hydrogen"));
        assert!(!provider.supports_single_tool_rounds("gemini-2.5-flash"));
    }

    #[test]
    fn provider_extra_merges_into_api_key_and_oauth_requests() {
        let provider = GeminiModelProvider::builder("default")
            .api_key(Some("test-key"))
            .provider_extra(Some(json!({
                "safetySettings": [{"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_NONE"}],
                "labels": {"env": "test"}
            })))
            .build();

        let request = GenerateContentRequest {
            contents: vec![Content {
                role: Some("user".to_string()),
                parts: vec![Part::text("hello")],
            }],
            system_instruction: None,
            tools: None,
            tool_config: None,
            generation_config: GenerationConfig {
                temperature: None,
                max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
                thinking_config: None,
            },
        };

        // API-key path merges provider_extra at top level.
        let api_key_req = provider
            .build_generate_content_request(
                &GeminiAuth::ExplicitKey("test-key".to_string()),
                "https://example.invalid/v1beta/models/gemini-2.5-flash:generateContent",
                &request,
                "gemini-2.5-flash",
                true,
                None,
                None,
            )
            .expect("build api-key request")
            .build()
            .expect("finalize api-key request");
        let api_key_body: Value = serde_json::from_slice(
            api_key_req
                .body()
                .and_then(|b| b.as_bytes())
                .expect("api-key request body"),
        )
        .expect("parse api-key body");
        assert_eq!(api_key_body["labels"]["env"], "test");
        assert_eq!(api_key_body["safetySettings"][0]["threshold"], "BLOCK_NONE");

        // OAuth Code Assist path merges provider_extra into the inner `request` object.
        let oauth_req = provider
            .build_generate_content_request(
                &GeminiAuth::ManagedOAuth,
                "https://example.invalid/v1internal:generateContent",
                &request,
                "gemini-2.5-flash",
                true,
                Some("my-project"),
                Some("test-oauth-bearer-token"),
            )
            .expect("build oauth request")
            .build()
            .expect("finalize oauth request");
        let oauth_body: Value = serde_json::from_slice(
            oauth_req
                .body()
                .and_then(|b| b.as_bytes())
                .expect("oauth request body"),
        )
        .expect("parse oauth body");
        assert!(oauth_body.get("labels").is_none());
        assert_eq!(oauth_body["request"]["labels"]["env"], "test");
        assert_eq!(
            oauth_body["request"]["safetySettings"][0]["threshold"],
            "BLOCK_NONE"
        );

        // OAuth retry with include_generation_config = false must strip
        // generationConfig even if provider_extra configured it.
        let provider_with_gen_extra = GeminiModelProvider::builder("default")
            .api_key(Some("test-key"))
            .provider_extra(Some(json!({
                "generationConfig": {"topP": 0.9},
                "labels": {"env": "retry-test"}
            })))
            .build();
        let oauth_retry_req = provider_with_gen_extra
            .build_generate_content_request(
                &GeminiAuth::ManagedOAuth,
                "https://example.invalid/v1internal:generateContent",
                &request,
                "gemini-2.5-flash",
                false,
                Some("my-project"),
                Some("test-oauth-bearer-token"),
            )
            .expect("build oauth retry request")
            .build()
            .expect("finalize oauth retry request");
        let oauth_retry_body: Value = serde_json::from_slice(
            oauth_retry_req
                .body()
                .and_then(|b| b.as_bytes())
                .expect("oauth retry request body"),
        )
        .expect("parse oauth retry body");
        assert!(
            oauth_retry_body["request"]
                .get("generationConfig")
                .is_none()
        );
        assert_eq!(oauth_retry_body["request"]["labels"]["env"], "retry-test");
    }

    #[test]
    fn replay_assistant_reasoning_false_omits_thought_blocks_but_preserves_tool_signature() {
        let encoded_reasoning = encode_replay_thoughts(&[
            ReplayThoughtBlock {
                text: Some("internal step".to_string()),
                signature: Some("sig-thought-1".to_string()),
            },
            ReplayThoughtBlock {
                text: None,
                signature: Some("sig-opaque-2".to_string()),
            },
        ])
        .expect("encoded thoughts");

        let assistant_history = json!({
            "content": "Checking weather...",
            "reasoning_content": encoded_reasoning,
            "tool_calls": [{
                "id": "call_1",
                "name": "get_weather",
                "arguments": "{\"city\":\"NYC\"}",
                "extra_content": {
                    "google": {
                        "thought_signature": "sig-tool-required"
                    }
                }
            }]
        })
        .to_string();

        let messages = vec![
            ChatMessage::user("Weather in NYC?"),
            ChatMessage::assistant(assistant_history),
        ];

        // With replay enabled, thought blocks AND functionCall signature are included.
        let (contents_with_replay, _) =
            GeminiModelProvider::build_chat_contents_with_options(&messages, None, true)
                .expect("build contents with replay");
        let model_parts_on = &contents_with_replay[1].parts;
        assert!(
            model_parts_on
                .iter()
                .any(|p| matches!(p, Part::ThoughtText { .. }))
        );
        assert!(
            model_parts_on
                .iter()
                .any(|p| matches!(p, Part::ThoughtSignatureOnly { .. }))
        );
        assert!(model_parts_on.iter().any(|p| matches!(
            p,
            Part::FunctionCall {
                thought_signature: Some(sig),
                ..
            } if sig == "sig-tool-required"
        )));

        // With replay disabled, standalone thought blocks are omitted, while
        // required per-call functionCall thoughtSignature metadata is kept.
        let (contents_no_replay, _) =
            GeminiModelProvider::build_chat_contents_with_options(&messages, None, false)
                .expect("build contents without replay");
        let model_parts_off = &contents_no_replay[1].parts;
        assert!(!model_parts_off.iter().any(|p| matches!(
            p,
            Part::ThoughtText { .. } | Part::ThoughtSignatureOnly { .. }
        )));
        assert!(model_parts_off.iter().any(|p| matches!(
            p,
            Part::FunctionCall {
                thought_signature: Some(sig),
                ..
            } if sig == "sig-tool-required"
        )));
    }

    #[tokio::test]
    async fn generate_content_sse_streaming_emits_thoughts_text_tools_and_usage() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let sse_body = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"Thinking...\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hello \"}]}}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"parts\":[{\"text\":\"world!\"},{\"functionCall\":{\"id\":\"fc_1\",\"name\":\"ping\",\"args\":{}},\"thoughtSignature\":\"sig-stream\"}]}}],\"usageMetadata\":{\"promptTokenCount\":40,\"candidatesTokenCount\":12,\"cachedContentTokenCount\":10}}\n\n",
        );

        Mock::given(method("POST"))
            .and(path(
                "/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
            ))
            .and(query_param("alt", "sse"))
            .and(header("x-goog-api-key", "stream-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("stream-key"))
            .build();

        assert!(provider.supports_streaming());
        assert!(provider.supports_streaming_tool_events());

        let messages = vec![ChatMessage::user("Say hello and ping")];
        let mut stream = provider.stream_chat(
            ProviderChatRequest::new(&messages),
            "gemini-4-hydrogen",
            None,
            StreamOptions::new(true),
        );

        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("stream event should succeed"));
        }

        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ThinkingDelta(t) if t == "Thinking..."))
        );
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta(c) => Some(c.delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello world!");
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ToolCall(tc)
                if tc.id == "fc_1"
                    && tc.name == "ping"
                    && extract_tool_thought_signature(tc.extra_content.as_ref()).as_deref()
                        == Some("sig-stream")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Usage(u) if u.input_tokens == Some(40) && u.cached_input_tokens == Some(10)
        )));
        assert!(matches!(events.last(), Some(StreamEvent::Final)));
    }

    #[tokio::test]
    async fn generate_content_sse_preserves_back_to_back_signed_thoughts_and_history_stream() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let sse_body = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"Step 1\",\"thoughtSignature\":\"sig-1\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"Step 2\",\"thoughtSignature\":\"sig-2\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"parts\":[{\"text\":\"Done\"}]}}]}\n\n",
        );

        Mock::given(method("POST"))
            .and(path(
                "/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
            ))
            .and(query_param("alt", "sse"))
            .and(header("x-goog-api-key", "stream-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("stream-key"))
            .build();

        let messages = vec![ChatMessage::user("Solve it")];

        // Disabled streaming returns Final immediately without hitting the server.
        let disabled: Vec<_> = provider
            .stream_chat(
                ProviderChatRequest::new(&messages),
                "gemini-4-hydrogen",
                None,
                StreamOptions::new(false),
            )
            .collect()
            .await;
        assert_eq!(disabled.len(), 1);
        assert!(matches!(disabled[0], Ok(StreamEvent::Final)));

        // Enabled stream preserves both signed thought blocks in ReasoningFinalized.
        let mut reasoning_payload = String::new();
        let mut event_stream = provider.stream_chat(
            ProviderChatRequest::new(&messages),
            "gemini-4-hydrogen",
            None,
            StreamOptions::new(true),
        );
        while let Some(item) = event_stream.next().await {
            if let StreamEvent::ReasoningFinalized(payload) = item.expect("event should succeed") {
                reasoning_payload.push_str(&payload);
            }
        }
        let blocks = decode_replay_thoughts(&reasoning_payload);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text.as_deref(), Some("Step 1"));
        assert_eq!(blocks[0].signature.as_deref(), Some("sig-1"));
        assert_eq!(blocks[1].text.as_deref(), Some("Step 2"));
        assert_eq!(blocks[1].signature.as_deref(), Some("sig-2"));

        // stream_chat_with_history forwards reasoning chunks, text chunks, and final marker.
        let chunks: Vec<_> = provider
            .stream_chat_with_history(
                &messages,
                "gemini-4-hydrogen",
                None,
                StreamOptions::new(true),
            )
            .collect()
            .await;
        let chunks: Vec<_> = chunks
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("chunk stream should succeed");
        assert!(
            chunks
                .iter()
                .any(|c| c.reasoning.as_deref() == Some("Step 1"))
        );
        assert!(chunks.iter().any(|c| c.delta == "Done"));
        assert!(chunks.last().is_some_and(|c| c.is_final));
    }

    #[tokio::test]
    async fn generate_content_sse_truncation_without_finish_reason_errors_without_final() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // Body ends cleanly after a complete SSE frame, but without any terminal
        // `finishReason` (simulating a proxy closing the stream mid-answer).
        let truncated_sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Partial answer\"}]}}]}\n\n";

        Mock::given(method("POST"))
            .and(path(
                "/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
            ))
            .and(query_param("alt", "sse"))
            .and(header("x-goog-api-key", "stream-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(truncated_sse),
            )
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("stream-key"))
            .build();

        let messages = vec![ChatMessage::user("Tell me a story")];
        let events: Vec<_> = provider
            .stream_chat(
                ProviderChatRequest::new(&messages),
                "gemini-4-hydrogen",
                None,
                StreamOptions::new(true),
            )
            .collect()
            .await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(StreamEvent::TextDelta(c)) if c.delta == "Partial answer")),
            "expected partial text delta before truncation: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Ok(StreamEvent::Final))),
            "truncated SSE stream must not emit Final: {events:?}"
        );
        assert!(
            matches!(
                events.last(),
                Some(Err(StreamError::Http(msg)))
                    if msg.contains("truncated") && msg.contains("finishReason")
            ),
            "expected truncation StreamError::Http, got: {events:?}"
        );
    }

    #[tokio::test]
    async fn generate_content_sse_rotates_oauth_credential_and_refreshes_project_on_429() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        let server = MockServer::start().await;

        // First credential resolves project-1, second resolves project-2.
        Mock::given(method("POST"))
            .and(path("/v1internal:loadCodeAssist"))
            .and(header("authorization", "Bearer test-oauth-cred-1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"cloudaicompanionProject": "project-1"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1internal:loadCodeAssist"))
            .and(header("authorization", "Bearer test-oauth-cred-2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"cloudaicompanionProject": "project-2"})),
            )
            .mount(&server)
            .await;

        // First credential returns 429 RESOURCE_EXHAUSTED on streaming;
        // second credential verifies refreshed project-2 and succeeds.
        struct RotatedStreamResponder;
        impl Respond for RotatedStreamResponder {
            fn respond(&self, req: &Request) -> ResponseTemplate {
                let auth = req
                    .headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                if auth == "Bearer test-oauth-cred-1" {
                    assert_eq!(body["project"], "project-1");
                    ResponseTemplate::new(429).set_body_string("RESOURCE_EXHAUSTED")
                } else {
                    assert_eq!(auth, "Bearer test-oauth-cred-2");
                    assert_eq!(body["project"], "project-2");
                    let sse = "data: {\"response\":{\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"parts\":[{\"text\":\"Rotated OK\"}]}}]}}\n\n";
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(sse)
                }
            }
        }

        Mock::given(method("POST"))
            .and(path("/v1internal:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .respond_with(RotatedStreamResponder)
            .mount(&server)
            .await;

        let future_expiry_ms = (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp_millis();
        let tmp = tempfile::tempdir().unwrap();
        let cred1_path = tmp.path().join("oauth_creds_1.json");
        let cred2_path = tmp.path().join("oauth_creds_2.json");
        std::fs::write(
            &cred1_path,
            json!({
                "access_token": "test-oauth-cred-1",
                "expiry_date": future_expiry_ms
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &cred2_path,
            json!({
                "access_token": "test-oauth-cred-2",
                "expiry_date": future_expiry_ms
            })
            .to_string(),
        )
        .unwrap();

        let state = Arc::new(tokio::sync::Mutex::new(OAuthTokenState {
            access_token: "test-oauth-cred-1".to_string(),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            expiry_millis: Some(future_expiry_ms),
        }));
        let mut provider = test_model_provider(Some(GeminiAuth::OAuthToken(state)));
        provider.oauth_cred_paths = vec![cred1_path, cred2_path];

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let cloudcode_base = format!("{}/v1internal", server.uri());
        TEST_CLOUDCODE_BASE_URL
            .scope(
                cloudcode_base,
                provider.pump_stream_events(
                    vec![ChatMessage::user("Hello")],
                    None,
                    None,
                    "gemini-2.5-flash".to_string(),
                    None,
                    StreamOptions::new(true),
                    tx,
                ),
            )
            .await;

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev.expect("rotated stream event should succeed"));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::TextDelta(c) if c.delta == "Rotated OK")),
            "expected rotated credential response: {events:?}"
        );
        assert!(matches!(events.last(), Some(StreamEvent::Final)));
    }

    #[tokio::test]
    async fn per_user_quota_dpop_oauth_routes_to_interactions_with_nonce_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        let server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);

        struct PerUserQuotaResponder {
            attempts: Arc<AtomicUsize>,
        }

        impl Respond for PerUserQuotaResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                let auth = request
                    .headers
                    .get("authorization")
                    .expect("Authorization header required")
                    .to_str()
                    .unwrap();
                assert_eq!(auth, "DPoP test-ultra-oauth-token");
                let proof = request
                    .headers
                    .get("dpop")
                    .expect("DPoP proof header required")
                    .to_str()
                    .unwrap();
                let payload_part = proof.split('.').nth(1).unwrap();
                let payload: Value = serde_json::from_slice(
                    &base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(payload_part)
                        .unwrap(),
                )
                .unwrap();
                assert!(payload["ath"].as_str().is_some());

                if n == 0 {
                    ResponseTemplate::new(401)
                        .insert_header("DPoP-Nonce", "resource-nonce-7")
                        .set_body_string("use_dpop_nonce")
                } else {
                    assert_eq!(payload["nonce"], "resource-nonce-7");
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(body["model"], "gemini-4-neon");
                    assert_eq!(body["store"], false);
                    let input = body["input"]
                        .as_array()
                        .expect("Interactions input should be a step array");
                    assert_eq!(input.len(), 3);
                    assert_eq!(input[0]["type"], "user_input");
                    assert_eq!(input[0]["content"][0]["text"], "Hi");
                    assert_eq!(input[1]["type"], "model_output");
                    assert_eq!(input[1]["content"][0]["text"], "Hello! How can I help?");
                    assert_eq!(input[2]["type"], "user_input");
                    assert_eq!(
                        input[2]["content"][0]["text"],
                        "What is the capital of France?"
                    );
                    assert!(
                        input.iter().all(|step| step.get("role").is_none()),
                        "stateless Interactions history must use typed steps, not role wrappers: {input:?}"
                    );
                    ResponseTemplate::new(200).set_body_json(json!({
                        "id": "int_1",
                        "status": "completed",
                        "steps": [
                            {
                                "type": "thought",
                                "signature": "sig-ultra-1",
                                "summary": [{ "type": "text", "text": "Checking geography." }]
                            },
                            {
                                "type": "model_output",
                                "content": [
                                    { "type": "text", "text": "Hello from Ultra pilot: Paris!" }
                                ]
                            }
                        ],
                        "usage": {
                            "total_input_tokens": 25,
                            "total_cached_tokens": 5,
                            "total_output_tokens": 10
                        }
                    }))
                }
            }
        }

        Mock::given(method("POST"))
            .and(path("/v1beta/interactions:createPerUserQuota"))
            .respond_with(PerUserQuotaResponder {
                attempts: attempts_clone,
            })
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let auth_service = AuthService::new(tmp.path(), true);
        let dpop = DpopKeyPair::generate().unwrap();
        auth_service
            .store_gemini_tokens(
                "ultra",
                crate::auth::profiles::TokenSet {
                    access_token: "test-ultra-oauth-token".into(),
                    refresh_token: Some("test-refresh-token".into()),
                    id_token: None,
                    expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                    token_type: Some("DPoP".into()),
                    scope: Some(crate::auth::gemini_oauth::GEMINI_PER_USER_QUOTA_SCOPES.into()),
                    dpop_private_key_pkcs8: Some(dpop.to_pkcs8_b64()),
                    oauth_client_id: None,
                    oauth_client_secret: None,
                },
                Some("dev@example.com".into()),
                true,
            )
            .await
            .unwrap();

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("ultra")
            .base_url(Some(&base_url))
            .oauth_mode(Some(GeminiOAuthMode::PerUserQuota))
            .managed_auth(auth_service, Some("ultra".into()))
            .build();

        assert_eq!(provider.default_wire_api(), "interactions");
        let messages = vec![
            ChatMessage::user("Hi"),
            ChatMessage::assistant("Hello! How can I help?"),
            ChatMessage::user("What is the capital of France?"),
        ];
        let resp = provider
            .chat(ProviderChatRequest::new(&messages), "gemini-4-neon", None)
            .await
            .expect("per_user_quota Interactions call should succeed");

        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(resp.text.as_deref(), Some("Hello from Ultra pilot: Paris!"));
        assert_eq!(
            resp.usage.as_ref().and_then(|u| u.cached_input_tokens),
            Some(5)
        );
    }

    #[tokio::test]
    async fn interactions_sse_streaming_works_end_to_end() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let sse = concat!(
            "event: step.delta\ndata: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"thought_summary\",\"content\":{\"text\":\"Planning\"}}}\n\n",
            "event: step.delta\ndata: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"Done!\"}}\n\n",
            "event: interaction.completed\ndata: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i1\",\"outputs\":[],\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":4}}}\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("x-goog-api-key", "api-key-int"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("api-key-int"))
            .api_mode(Some(GeminiApiMode::Interactions))
            .build();

        let messages = vec![ChatMessage::user("Go")];
        let mut stream = provider.stream_chat(
            ProviderChatRequest::new(&messages),
            "gemini-4-hydrogen",
            None,
            StreamOptions::new(true),
        );
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            events.push(ev.unwrap());
        }

        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ThinkingDelta(t) if t == "Planning"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::TextDelta(c) if c.delta == "Done!"))
        );
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Usage(_))));
        assert!(matches!(events.last(), Some(StreamEvent::Final)));
    }

    #[test]
    fn resolve_thinking_for_interactions_respects_model_profile() {
        let mut provider = test_model_provider(None);
        provider.think = Some(false);

        assert_eq!(
            provider.resolve_thinking_for_interactions("gemini-3-flash", None),
            (Some("minimal"), Some("none"))
        );
        assert_eq!(
            provider.resolve_thinking_for_interactions("gemini-4-hydrogen", None),
            (Some("low"), Some("none"))
        );
        assert_eq!(
            provider.resolve_thinking_for_interactions("gemini-3.8-flash", None),
            (Some("low"), Some("none"))
        );
        assert_eq!(
            provider.resolve_thinking_for_interactions("gemini-3-pro-preview", None),
            (Some("low"), Some("none"))
        );

        provider.think = None;
        provider.reasoning_effort = Some("minimal".into());
        assert_eq!(
            provider.resolve_thinking_for_interactions("gemini-3-flash", None),
            (Some("minimal"), Some("auto"))
        );
        assert_eq!(
            provider.resolve_thinking_for_interactions("gemini-4-neon", None),
            (Some("low"), Some("auto"))
        );
    }

    #[tokio::test]
    async fn interactions_sse_stream_without_terminal_event_emits_truncation_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let truncated_sse = "event: step.delta\ndata: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"Half\"}}\n\n";

        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(truncated_sse),
            )
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("api-key-int"))
            .api_mode(Some(GeminiApiMode::Interactions))
            .build();

        let messages = vec![ChatMessage::user("Go")];
        let mut stream = provider.stream_chat(
            ProviderChatRequest::new(&messages),
            "gemini-4-hydrogen",
            None,
            StreamOptions::new(true),
        );

        let mut saw_text = false;
        let mut saw_truncation_err = false;
        let mut saw_final = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamEvent::TextDelta(c)) if c.delta == "Half" => saw_text = true,
                Ok(StreamEvent::Final) => saw_final = true,
                Err(StreamError::Http(msg)) if msg.contains("truncated") => {
                    saw_truncation_err = true;
                }
                _ => {}
            }
        }

        assert!(saw_text, "expected partial delta before truncation");
        assert!(saw_truncation_err, "expected truncation error at early EOF");
        assert!(!saw_final, "truncated stream must not emit Final");
    }

    #[tokio::test]
    async fn interactions_dpop_token_type_without_private_key_fails_closed() {
        let provider = GeminiModelProvider::builder("ultra")
            .base_url(Some("http://127.0.0.1:1/v1beta"))
            .oauth_mode(Some(GeminiOAuthMode::PerUserQuota))
            .build();
        let creds = GeminiManagedCredentials {
            access_token: "test-ultra-oauth-token".into(),
            token_type: Some("DPoP".into()),
            scope: Some(crate::auth::gemini_oauth::GEMINI_PER_USER_QUOTA_SCOPES.into()),
            dpop_private_key_pkcs8: None,
        };

        let err = provider
            .send_interactions_http(
                &provider.http_client(),
                "http://127.0.0.1:1/v1beta/interactions:createPerUserQuota",
                &json!({}),
                None,
                Some(&creds),
                None,
            )
            .await
            .expect_err("DPoP token without private key must fail closed");

        assert!(
            err.to_string().contains("DPoP private key"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn interactions_sse_propagates_nested_completion_error_without_final() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let sse = concat!(
            "event: step.delta\ndata: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"Partial\"}}\n\n",
            "event: interaction.completed\ndata: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i1\",\"error\":{\"message\":\"Backend failed\"}}}\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("api-key-int"))
            .api_mode(Some(GeminiApiMode::Interactions))
            .build();

        let messages = vec![ChatMessage::user("Go")];
        let mut stream = provider.stream_chat(
            ProviderChatRequest::new(&messages),
            "gemini-4-hydrogen",
            None,
            StreamOptions::new(true),
        );

        let mut saw_text = false;
        let mut saw_provider_err = false;
        let mut saw_final = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamEvent::TextDelta(c)) if c.delta == "Partial" => saw_text = true,
                Ok(StreamEvent::Final) => saw_final = true,
                Err(StreamError::ModelProvider(msg)) if msg.contains("Backend failed") => {
                    saw_provider_err = true;
                }
                _ => {}
            }
        }

        assert!(saw_text, "expected partial delta before terminal error");
        assert!(
            saw_provider_err,
            "expected nested interaction.error to propagate as StreamError::ModelProvider"
        );
        assert!(
            !saw_final,
            "failed terminal interaction must never emit Final"
        );
    }

    #[tokio::test]
    async fn interactions_sse_finishes_promptly_after_terminal_event_when_socket_stays_open() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();

        let server_task = ::zeroclaw_spawn::spawn!(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = socket.read(&mut req_buf).await;

            let sse = concat!(
                "event: step.delta\ndata: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"Complete\"}}\n\n",
                "event: interaction.completed\ndata: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i1\",\"steps\":[],\"usage\":{\"total_input_tokens\":5,\"total_output_tokens\":2}}}\n\n",
            );
            let chunk = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                sse.len(),
                sse
            );
            socket.write_all(chunk.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();

            // Deliberately keep the chunked HTTP response open (no 0\r\n\r\n)
            // until the test completes so any wait-for-EOF bug would hang.
            let _ = hold_rx.await;
        });

        let base_url = format!("http://{addr}/v1beta");
        let provider = GeminiModelProvider::builder("default")
            .base_url(Some(&base_url))
            .api_key(Some("api-key-int"))
            .api_mode(Some(GeminiApiMode::Interactions))
            .build();

        let messages = vec![ChatMessage::user("Go")];
        let mut stream = provider.stream_chat(
            ProviderChatRequest::new(&messages),
            "gemini-4-hydrogen",
            None,
            StreamOptions::new(true),
        );

        let events = tokio::time::timeout(Duration::from_secs(3), async {
            let mut collected = Vec::new();
            while let Some(item) = stream.next().await {
                collected.push(item.expect("open-socket completed stream must not error"));
            }
            collected
        })
        .await
        .expect(
            "stream must finish immediately after interaction.completed without waiting for EOF",
        );

        let _ = hold_tx.send(());
        let _ = server_task.await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::TextDelta(c) if c.delta == "Complete"))
        );
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Usage(_))));
        assert!(matches!(events.last(), Some(StreamEvent::Final)));
    }
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;
    use crate::bounded::tests as fixture;

    #[tokio::test]
    async fn gemini_shares_budget_across_calls() {
        let server = fixture::server(vec![
            fixture::Reply::json(200, fixture::GEMINI_OK),
            fixture::Reply::json(200, fixture::GEMINI_OK),
        ])
        .await;
        let provider = GeminiModelProvider::builder("fixture")
            .api_key(Some("fixture-key"))
            .build();
        fixture::assert_two_requests(&provider, &server).await;
    }

    #[tokio::test]
    async fn oauth_generation_config_replays_share_two_slots() {
        let rejected = r#"{"error":{"message":"Unknown name 'generationConfig'"}}"#;
        let server = fixture::server(vec![
            fixture::Reply::json(400, rejected),
            fixture::Reply::json(400, rejected),
            fixture::Reply::json(200, fixture::GEMINI_OK),
        ])
        .await;
        let mut provider = GeminiModelProvider::builder("fixture")
            .api_key(Some("fixture-key"))
            .build();
        provider.auth = Some(GeminiAuth::OAuthToken(Arc::new(tokio::sync::Mutex::new(
            OAuthTokenState {
                access_token: "fixture-token".into(),
                refresh_token: None,
                client_id: None,
                client_secret: None,
                expiry_millis: Some(i64::MAX),
            },
        ))));
        *provider.oauth_project.lock().await = Some("fixture-project".into());
        let budget = crate::traits::GenerationAttemptBudget::new(2);
        let error = fixture::at_endpoint(&server.url, fixture::call(&provider, &budget, None))
            .await
            .unwrap_err();
        assert!(
            error.is::<crate::traits::GenerationAttemptBudgetExhausted>(),
            "{error:#}"
        );
        assert!(format!("{error:#}").contains("generationConfig"));
        let requests = server.requests.lock();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].1["request"].get("generationConfig").is_some());
        assert!(requests[1].1["request"].get("generationConfig").is_none());
    }

    #[tokio::test]
    async fn budgeted_api_key_interactions_alias_routes_to_interactions_and_spends_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct CountingInteractionsResponder {
            hits: Arc<AtomicUsize>,
        }

        impl Respond for CountingInteractionsResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                self.hits.fetch_add(1, Ordering::SeqCst);
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["model"], "gemini-4-neon");
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "int_budget_1",
                    "status": "completed",
                    "steps": [{
                        "type": "model_output",
                        "content": [{ "type": "text", "text": "Interactions OK" }]
                    }]
                }))
            }
        }

        let server = MockServer::start().await;
        let hits = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("x-goog-api-key", "api-key-budget"))
            .respond_with(CountingInteractionsResponder {
                hits: Arc::clone(&hits),
            })
            .mount(&server)
            .await;

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("interactions")
            .base_url(Some(&base_url))
            .api_key(Some("api-key-budget"))
            .api_mode(Some(GeminiApiMode::Interactions))
            .build();

        let budget = crate::traits::GenerationAttemptBudget::new(1);
        let messages = vec![ChatMessage::user("Ping")];
        let resp = provider
            .chat_with_attempt_budget(
                ProviderChatRequest::new(&messages),
                "gemini-4-neon",
                None,
                zeroclaw_api::model_provider::ToolRoundPolicy::default(),
                &budget,
            )
            .await
            .expect("first budgeted Interactions call should succeed");
        assert_eq!(resp.text.as_deref(), Some("Interactions OK"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let err = provider
            .chat_with_attempt_budget(
                ProviderChatRequest::new(&messages),
                "gemini-4-neon",
                None,
                zeroclaw_api::model_provider::ToolRoundPolicy::default(),
                &budget,
            )
            .await
            .expect_err("second budgeted Interactions call must fail on exhausted budget");
        assert!(
            err.is::<crate::traits::GenerationAttemptBudgetExhausted>(),
            "{err:#}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "exhausted budget must prevent a second HTTP send"
        );
    }

    #[tokio::test]
    async fn budgeted_per_user_quota_dpop_nonce_retry_respects_attempt_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct NonceChallengeResponder {
            attempts: Arc<AtomicUsize>,
        }

        impl Respond for NonceChallengeResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                let auth = request
                    .headers
                    .get("authorization")
                    .expect("Authorization header required")
                    .to_str()
                    .unwrap();
                assert_eq!(auth, "DPoP test-ultra-budget-token");
                if n == 0 {
                    ResponseTemplate::new(401)
                        .insert_header("DPoP-Nonce", "resource-nonce-budget")
                        .set_body_string("use_dpop_nonce")
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "id": "int_budget_2",
                        "status": "completed",
                        "steps": [{
                            "type": "model_output",
                            "content": [{ "type": "text", "text": "Retried OK" }]
                        }]
                    }))
                }
            }
        }

        let server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions:createPerUserQuota"))
            .respond_with(NonceChallengeResponder {
                attempts: Arc::clone(&attempts),
            })
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let auth_service = AuthService::new(tmp.path(), true);
        let dpop = DpopKeyPair::generate().unwrap();
        auth_service
            .store_gemini_tokens(
                "ultra",
                crate::auth::profiles::TokenSet {
                    access_token: "test-ultra-budget-token".into(),
                    refresh_token: Some("test-refresh-token".into()),
                    id_token: None,
                    expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                    token_type: Some("DPoP".into()),
                    scope: Some(crate::auth::gemini_oauth::GEMINI_PER_USER_QUOTA_SCOPES.into()),
                    dpop_private_key_pkcs8: Some(dpop.to_pkcs8_b64()),
                    oauth_client_id: None,
                    oauth_client_secret: None,
                },
                Some("dev@example.com".into()),
                true,
            )
            .await
            .unwrap();

        let base_url = format!("{}/v1beta", server.uri());
        let provider = GeminiModelProvider::builder("ultra")
            .base_url(Some(&base_url))
            .oauth_mode(Some(GeminiOAuthMode::PerUserQuota))
            .managed_auth(auth_service, Some("ultra".into()))
            .build();

        let messages = vec![ChatMessage::user("Ping")];

        // With only 1 attempt left, the first send hits Interactions and the
        // DPoP-Nonce retry stops before sending a second HTTP request.
        let one_slot = crate::traits::GenerationAttemptBudget::new(1);
        let err = provider
            .chat_with_attempt_budget(
                ProviderChatRequest::new(&messages),
                "gemini-4-neon",
                None,
                zeroclaw_api::model_provider::ToolRoundPolicy::default(),
                &one_slot,
            )
            .await
            .expect_err("nonce retry must stop when only 1 attempt slot is available");
        assert!(
            err.is::<crate::traits::GenerationAttemptBudgetExhausted>(),
            "{err:#}"
        );
        assert!(
            format!("{err:#}").contains("use_dpop_nonce"),
            "exhausted error should preserve the 401 nonce challenge cause: {err:#}"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "must stop before sending a second HTTP request"
        );

        // With 2 slots available, both the initial challenge and nonce retry complete.
        attempts.store(0, Ordering::SeqCst);
        let two_slots = crate::traits::GenerationAttemptBudget::new(2);
        let resp = provider
            .chat_with_attempt_budget(
                ProviderChatRequest::new(&messages),
                "gemini-4-neon",
                None,
                zeroclaw_api::model_provider::ToolRoundPolicy::default(),
                &two_slots,
            )
            .await
            .expect("2-slot budget should allow initial send + nonce retry");
        assert_eq!(resp.text.as_deref(), Some("Retried OK"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(
            two_slots.ensure_available().is_err(),
            "both attempts should have been accounted against the budget"
        );
    }
}

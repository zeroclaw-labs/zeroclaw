//! ModelProvider subsystem for model inference backends.
#![cfg_attr(not(test), deny(clippy::string_slice))]

pub(crate) mod acp_cli;
pub mod anthropic;
pub mod antigravity_cli;
pub mod auth;
pub mod azure_openai;
pub mod bedrock;
mod bounded;
pub mod catalog;
pub mod compatible;
mod conversation_affinity;
pub mod copilot;
pub mod decision;
pub mod dispatch;
pub mod embedding;
pub mod factory;
pub mod gemini;
pub mod grok_cli;
pub mod hailo_ollama;
pub mod integrations;
pub mod kilocli;
pub mod model_pin;
pub mod models_dev;
pub mod multimodal;
pub mod ollama;
mod ollama_wire;
pub mod openai;
pub mod openai_codex;
mod openai_reasoning;
pub mod opencode_session;
pub mod openrouter;
pub mod openrouter_catalog;
pub mod pricing;
mod qwen_video;
pub use qwen_video::{strip_video_markers, with_video_read_policy};
pub mod reliable;
pub mod router;
pub mod safeguard_notice;
pub(crate) mod stream_guard;
pub mod telnyx;
pub mod traits;
pub mod transcription;
pub mod tts;
pub mod turn_accounting;
pub mod vision_override;

pub use anthropic::AnthropicRefusalError;
pub use dispatch::{AccountedChatResponse, ProviderDispatch, ProviderDispatchRef};
pub use reliable::{
    ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
    ReliableRejectedCompletionUsage, ReliableSemanticEmptyCompletion,
};
pub use safeguard_notice::{
    SafeguardFallbackKind, SafeguardFallbackNotice, commit_safeguard_fallback,
    scope_safeguard_fallback, take_last_safeguard_fallback, visible_provider_fallback,
};

/// Return the typed refusal that terminated a provider result, if any.
///
/// Reliable keeps the final cause underneath its rejected-usage and terminal
/// failure envelopes, and a streamed refusal arrives inside `StreamError`, so
/// the leaf type is found by walking the chain rather than by an outer
/// downcast. A later non-refusal failure replaces the refusal as the final
/// cause and therefore yields `None`.
pub fn model_refusal_from_error(error: &anyhow::Error) -> Option<&AnthropicRefusalError> {
    error.chain().find_map(|cause| {
        cause.downcast_ref::<AnthropicRefusalError>().or_else(|| {
            match cause.downcast_ref::<zeroclaw_api::model_provider::StreamError>() {
                Some(zeroclaw_api::model_provider::StreamError::ModelRefusal(refusal)) => {
                    Some(refusal.as_ref())
                }
                _ => None,
            }
        })
    })
}

/// Find the native Anthropic terminal cause through dispatch and runtime wrappers.
pub fn anthropic_incomplete_from_error(
    error: &anyhow::Error,
) -> Option<&zeroclaw_api::model_provider::AnthropicIncompleteError> {
    use zeroclaw_api::model_provider::{AnthropicIncompleteError, StreamError};
    error.chain().find_map(|cause| {
        if let Some(StreamError::AnthropicIncomplete(incomplete)) =
            cause.downcast_ref::<StreamError>()
        {
            Some(incomplete.as_ref())
        } else {
            cause.downcast_ref::<AnthropicIncompleteError>()
        }
    })
}

/// Return billed usage carried by a rejected provider result.
///
/// Reliable's aggregate is authoritative when present; the typed leaf's
/// usage is the fallback for direct-provider and interrupted-stream paths.
pub fn rejected_attempt_usage_from_error(error: &anyhow::Error) -> Option<&traits::TokenUsage> {
    reliable::rejected_usage_aggregate(error)
        .map(|rejected| &rejected.usage)
        .or_else(|| {
            anthropic_incomplete_from_error(error).and_then(
                zeroclaw_api::model_provider::AnthropicIncompleteError::output_limit_usage,
            )
        })
        .or_else(|| {
            error.chain().find_map(|cause| {
                cause
                    .downcast_ref::<AnthropicRefusalError>()
                    .and_then(|refusal| refusal.usage.as_deref())
            })
        })
}
mod request_payload;

#[cfg(test)]
pub(crate) static RUNTIME_PROXY_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

#[cfg(test)]
pub(crate) struct RuntimeProxyTestGuard {
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl RuntimeProxyTestGuard {
    pub(crate) async fn acquire() -> Self {
        let guard = RUNTIME_PROXY_TEST_LOCK.lock().await;
        zeroclaw_config::schema::set_runtime_proxy_config(
            zeroclaw_config::schema::ProxyConfig::default(),
        );
        Self { _guard: guard }
    }
}

#[cfg(test)]
impl Drop for RuntimeProxyTestGuard {
    fn drop(&mut self) {
        zeroclaw_config::schema::set_runtime_proxy_config(
            zeroclaw_config::schema::ProxyConfig::default(),
        );
    }
}

pub use traits::{
    ChatMessage, ChatRequest, ChatResponse, ConversationMessage, ModelProvider,
    ProviderCapabilityError, ToolCall, ToolResultMessage, durable_chat_messages,
};

use reliable::{ReliableModelProvider, ReliableModelProviderEntry};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

const MAX_API_ERROR_CHARS: usize = 500;
const MINIMAX_INTL_BASE_URL: &str = "https://api.minimax.io/v1";
/// MiniMax-published OAuth client_id (same one their portal uses).
/// Operators with a custom OAuth app override via
/// `[providers.models.minimax.<alias>] oauth_client_id = "..."`.
const MINIMAX_OAUTH_DEFAULT_CLIENT_ID: &str = "78257093-7e40-4613-99e0-527b14b39113";
const GLM_GLOBAL_BASE_URL: &str = "https://api.z.ai/api/paas/v4";
const MOONSHOT_INTL_BASE_URL: &str = "https://api.moonshot.ai/v1";
const QWEN_CN_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
const QWEN_OAUTH_BASE_FALLBACK_URL: &str = QWEN_CN_BASE_URL;
const QWEN_OAUTH_TOKEN_ENDPOINT: &str = "https://chat.qwen.ai/api/v1/oauth2/token";
const QWEN_OAUTH_PLACEHOLDER: &str = "qwen-oauth";

/// Test-only override for the Qwen OAuth token endpoint URL.
/// When set via [`set_qwen_oauth_endpoint_for_test`], the refresh
/// function uses this URL instead of the hardcoded production endpoint.
/// Gated on `test-helpers` feature so downstream crates can use it in
/// their own tests.
#[cfg(any(test, feature = "test-helpers"))]
static QWEN_OAUTH_ENDPOINT_OVERRIDE: std::sync::RwLock<Option<String>> =
    std::sync::RwLock::new(None);

/// Override the Qwen OAuth token endpoint for deterministic testing.
/// Call with `None` to restore the production endpoint after a test.
#[cfg(any(test, feature = "test-helpers"))]
pub fn set_qwen_oauth_endpoint_for_test(url: Option<String>) {
    *QWEN_OAUTH_ENDPOINT_OVERRIDE
        .write()
        .unwrap_or_else(|e| e.into_inner()) = url;
}

/// Return the active Qwen OAuth token endpoint: the test override
/// when running under `#[cfg(test)]`, or the production constant.
fn qwen_oauth_token_endpoint() -> String {
    #[cfg(any(test, feature = "test-helpers"))]
    if let Ok(guard) = QWEN_OAUTH_ENDPOINT_OVERRIDE.read()
        && let Some(ref url) = *guard
    {
        return url.clone();
    }
    QWEN_OAUTH_TOKEN_ENDPOINT.to_string()
}
const QWEN_OAUTH_DEFAULT_CLIENT_ID: &str = "f0304373b74a44d2b584a3fb70ca9e56";
const QWEN_OAUTH_CREDENTIAL_FILE: &str = ".qwen/oauth_creds.json";
const ZAI_GLOBAL_BASE_URL: &str = "https://api.z.ai/api/coding/paas/v4";
const QIANFAN_BASE_URL: &str = "https://qianfan.baidubce.com/v2";
const VERCEL_AI_GATEWAY_BASE_URL: &str = "https://ai-gateway.vercel.sh/v1";

pub fn is_minimax_intl_alias(name: &str) -> bool {
    matches!(
        name,
        "minimax"
            | "minimax-intl"
            | "minimax-io"
            | "minimax-global"
            | "minimax-oauth"
            | "minimax-portal"
            | "minimax-oauth-global"
            | "minimax-portal-global"
    )
}
pub fn is_minimax_cn_alias(name: &str) -> bool {
    matches!(
        name,
        "minimax-cn" | "minimaxi" | "minimax-oauth-cn" | "minimax-portal-cn"
    )
}
pub fn is_minimax_alias(name: &str) -> bool {
    is_minimax_intl_alias(name) || is_minimax_cn_alias(name)
}
pub fn is_glm_global_alias(name: &str) -> bool {
    matches!(name, "glm" | "zhipu" | "glm-global" | "zhipu-global")
}

pub fn is_glm_cn_alias(name: &str) -> bool {
    matches!(name, "glm-cn" | "zhipu-cn" | "bigmodel")
}

pub fn is_glm_alias(name: &str) -> bool {
    is_glm_global_alias(name) || is_glm_cn_alias(name)
}

pub fn is_moonshot_intl_alias(name: &str) -> bool {
    matches!(
        name,
        "moonshot-intl" | "moonshot-global" | "kimi-intl" | "kimi-global"
    )
}

pub fn is_moonshot_cn_alias(name: &str) -> bool {
    matches!(name, "moonshot" | "kimi" | "moonshot-cn" | "kimi-cn")
}

pub fn is_moonshot_alias(name: &str) -> bool {
    is_moonshot_intl_alias(name) || is_moonshot_cn_alias(name)
}

pub fn is_qwen_cn_alias(name: &str) -> bool {
    matches!(name, "qwen" | "dashscope" | "qwen-cn" | "dashscope-cn")
}

pub fn is_qwen_intl_alias(name: &str) -> bool {
    matches!(
        name,
        "qwen-intl" | "dashscope-intl" | "qwen-international" | "dashscope-international"
    )
}

pub fn is_qwen_us_alias(name: &str) -> bool {
    matches!(name, "qwen-us" | "dashscope-us")
}

pub fn is_qwen_oauth_alias(name: &str) -> bool {
    matches!(name, "qwen-code" | "qwen-oauth" | "qwen_oauth")
}

pub fn is_bailian_alias(name: &str) -> bool {
    matches!(name, "bailian" | "aliyun-bailian" | "aliyun")
}

pub fn is_qwen_alias(name: &str) -> bool {
    is_qwen_cn_alias(name)
        || is_qwen_intl_alias(name)
        || is_qwen_us_alias(name)
        || is_qwen_oauth_alias(name)
}

pub fn is_zai_global_alias(name: &str) -> bool {
    matches!(name, "zai" | "z.ai" | "zai-global" | "z.ai-global")
}

pub fn is_zai_cn_alias(name: &str) -> bool {
    matches!(name, "zai-cn" | "z.ai-cn")
}

pub fn is_zai_alias(name: &str) -> bool {
    is_zai_global_alias(name) || is_zai_cn_alias(name)
}

pub fn is_qianfan_alias(name: &str) -> bool {
    matches!(name, "qianfan" | "baidu")
}

fn qianfan_base_url(api_url: Option<&str>) -> String {
    api_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| QIANFAN_BASE_URL.to_string())
}

pub fn is_doubao_alias(name: &str) -> bool {
    matches!(name, "doubao" | "volcengine" | "ark" | "doubao-cn")
}

#[derive(Clone, Deserialize, Default)]
pub(crate) struct QwenOauthCredentials {
    #[serde(default)]
    pub(crate) access_token: Option<String>,
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
    #[serde(default)]
    pub(crate) resource_url: Option<String>,
    #[serde(default)]
    pub(crate) expiry_date: Option<i64>,
}

impl std::fmt::Debug for QwenOauthCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QwenOauthCredentials")
            .field("resource_url", &self.resource_url)
            .field("expiry_date", &self.expiry_date)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize)]
struct QwenOauthTokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    resource_url: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct QwenOauthProviderContext {
    pub(crate) credential: Option<String>,
    pub(crate) base_url: Option<String>,
}

impl std::fmt::Debug for QwenOauthProviderContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QwenOauthProviderContext")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

fn qwen_oauth_client_id() -> String {
    QWEN_OAUTH_DEFAULT_CLIENT_ID.to_string()
}

fn qwen_oauth_credentials_file_path() -> Option<PathBuf> {
    // OS path resolution; not a config override.
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .map(|home| home.join(QWEN_OAUTH_CREDENTIAL_FILE))
}

fn normalize_qwen_oauth_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };

    let normalized = with_scheme.trim_end_matches('/').to_string();
    if normalized.ends_with("/v1") {
        Some(normalized)
    } else {
        Some(format!("{normalized}/v1"))
    }
}

fn read_qwen_oauth_cached_credentials() -> Option<QwenOauthCredentials> {
    let path = qwen_oauth_credentials_file_path()?;
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<QwenOauthCredentials>(&content).ok()
}

fn normalized_qwen_expiry_millis(raw: i64) -> i64 {
    if raw < 10_000_000_000 {
        raw.saturating_mul(1000)
    } else {
        raw
    }
}

fn qwen_oauth_token_expired(credentials: &QwenOauthCredentials) -> bool {
    let Some(expiry) = credentials.expiry_date else {
        return false;
    };

    let expiry_millis = normalized_qwen_expiry_millis(expiry);
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(i64::MAX);

    expiry_millis <= now_millis.saturating_add(30_000)
}

/// Run a closure that builds and uses a `reqwest::blocking::Client` from code
/// that may be running on a Tokio runtime thread.
///
/// A blocking client waits for its own runtime thread. In debug builds reqwest
/// first checks that the caller is not inside a runtime, and inside one it
/// panics with "Cannot drop a runtime in a context where blocking is not
/// allowed". Release builds skip that check and block the calling worker for
/// the whole request instead. Inside a runtime this runs the closure on a
/// scoped OS thread, which removes the debug-build panic (including inside
/// `spawn_blocking`, where `Handle::try_current()` is still `Ok` and the extra
/// scoped thread hop is harmless). The caller still waits for the closure, so
/// async callers keep their workers free only by building providers on
/// `spawn_blocking`.
pub(crate) fn run_blocking_http_safely<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(f)
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
        })
    } else {
        f()
    }
}

pub(crate) fn refresh_qwen_oauth_access_token(
    refresh_token: &str,
    client_id: &str,
) -> anyhow::Result<QwenOauthCredentials> {
    run_blocking_http_safely(|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());

        let response = client
            .post(qwen_oauth_token_endpoint())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", client_id),
            ])
            .send()
            .map_err(|error| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "oauth_provider": "qwen",
                            "phase": "refresh_request",
                            "error": format!("{}", error),
                        })),
                    "qwen: OAuth refresh request failed"
                );
                anyhow::Error::msg(format!("OAuth refresh request failed: {error}"))
            })?;

        let status = response.status();
        let body = response
            .text()
            .unwrap_or_else(|_| "<failed to read Qwen OAuth response body>".to_string());

        let parsed = serde_json::from_str::<QwenOauthTokenResponse>(&body).ok();

        if !status.is_success() {
            let detail = parsed
                .as_ref()
                .and_then(|payload| payload.error_description.as_deref())
                .or_else(|| parsed.as_ref().and_then(|payload| payload.error.as_deref()))
                .filter(|msg| !msg.trim().is_empty())
                .unwrap_or(body.as_str());
            anyhow::bail!("OAuth refresh failed (HTTP {status}): {detail}");
        }

        let payload = parsed.ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "oauth_provider": "qwen",
                        "phase": "refresh_parse",
                    })),
                "qwen: OAuth refresh response is not JSON"
            );
            anyhow::Error::msg("OAuth refresh response is not JSON")
        })?;

        if let Some(error_code) = payload
            .error
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            let detail = payload.error_description.as_deref().unwrap_or(error_code);
            anyhow::bail!("OAuth refresh failed: {detail}");
        }

        let access_token = payload
            .access_token
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "oauth_provider": "qwen",
                            "field": "access_token",
                        })),
                    "qwen: OAuth refresh response missing access_token"
                );
                anyhow::Error::msg("OAuth refresh response missing access_token")
            })?
            .to_string();

        let expiry_date = payload.expires_in.and_then(|seconds| {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_secs()).ok())?;
            now_secs
                .checked_add(seconds)
                .and_then(|unix_secs| unix_secs.checked_mul(1000))
        });

        Ok(QwenOauthCredentials {
            access_token: Some(access_token),
            refresh_token: payload
                .refresh_token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
            resource_url: payload
                .resource_url
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
            expiry_date,
        })
    })
}

#[derive(Debug, Deserialize)]
struct MinimaxOauthRefreshResponse {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    base_resp: Option<MinimaxOauthBaseResponse>,
}

#[derive(Debug, Deserialize)]
struct MinimaxOauthBaseResponse {
    #[serde(default)]
    status_msg: Option<String>,
}

/// Exchange a long-lived MiniMax `oauth_refresh_token` for a short-lived
/// access token. Synchronous by design during provider construction; when
/// called from an active Tokio runtime thread, offloads the blocking client
/// onto a scoped OS thread via [`run_blocking_http_safely`].
pub(crate) fn refresh_minimax_oauth_access_token(
    refresh_token: &str,
    client_id: &str,
    region: zeroclaw_config::schema::MinimaxEndpoint,
) -> anyhow::Result<String> {
    let endpoint = region.oauth_token_endpoint();
    run_blocking_http_safely(|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());

        let response = client
            .post(endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", client_id),
            ])
            .send()
            .map_err(|error| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "oauth_provider": "minimax",
                            "phase": "refresh_request",
                            "error": format!("{}", error),
                        })),
                    "minimax: OAuth refresh request failed"
                );
                anyhow::Error::msg(format!("MiniMax OAuth refresh request failed: {error}"))
            })?;

        let status = response.status();
        let body = response
            .text()
            .unwrap_or_else(|_| "<failed to read MiniMax OAuth response body>".to_string());
        let parsed = serde_json::from_str::<MinimaxOauthRefreshResponse>(&body).ok();

        if !status.is_success() {
            let detail = parsed
                .as_ref()
                .and_then(|payload| payload.base_resp.as_ref())
                .and_then(|base| base.status_msg.as_deref())
                .filter(|msg| !msg.trim().is_empty())
                .unwrap_or(body.as_str());
            anyhow::bail!("MiniMax OAuth refresh failed (HTTP {status}): {detail}");
        }

        if let Some(payload) = parsed {
            if let Some(status_text) = payload.status.as_deref()
                && !status_text.eq_ignore_ascii_case("success")
            {
                let detail = payload
                    .base_resp
                    .as_ref()
                    .and_then(|base| base.status_msg.as_deref())
                    .unwrap_or(status_text);
                anyhow::bail!("MiniMax OAuth refresh failed: {detail}");
            }
            if let Some(token) = payload
                .access_token
                .as_deref()
                .map(str::trim)
                .filter(|token| !token.is_empty())
            {
                return Ok(token.to_string());
            }
        }
        anyhow::bail!("MiniMax OAuth refresh response missing access_token")
    })
}

fn resolve_qwen_oauth_context(credential_override: Option<&str>) -> QwenOauthProviderContext {
    let override_value = credential_override
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let placeholder_requested = override_value
        .map(|value| value.eq_ignore_ascii_case(QWEN_OAUTH_PLACEHOLDER))
        .unwrap_or(false);

    if let Some(explicit) = override_value
        && !placeholder_requested
    {
        return QwenOauthProviderContext {
            credential: Some(explicit.to_string()),
            base_url: None,
        };
    }

    // Qwen OAuth: file cache at `~/.qwen/oauth_creds.json` (populated by the
    // upstream Qwen CLI's `qwen login` flow) is the ambient source. Direct
    // injection goes through the schema-mirror grammar.
    let mut cached = read_qwen_oauth_cached_credentials();

    let should_refresh = cached.as_ref().is_some_and(qwen_oauth_token_expired)
        || cached
            .as_ref()
            .and_then(|credentials| credentials.access_token.as_deref())
            .is_none_or(|value| value.trim().is_empty());

    if should_refresh
        && let Some(refresh_token) = cached
            .as_ref()
            .and_then(|credentials| credentials.refresh_token.clone())
    {
        match refresh_qwen_oauth_access_token(&refresh_token, &qwen_oauth_client_id()) {
            Ok(refreshed) => {
                cached = Some(refreshed);
            }
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", error)})),
                    "OAuth refresh failed"
                );
            }
        }
    }

    let credential = cached
        .as_ref()
        .and_then(|credentials| credentials.access_token.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);

    let base_url = cached
        .as_ref()
        .and_then(|credentials| credentials.resource_url.as_deref())
        .and_then(normalize_qwen_oauth_base_url);

    QwenOauthProviderContext {
        credential,
        base_url,
    }
}

#[derive(Debug, Clone)]
pub struct ModelProviderRuntimeOptions {
    pub auth_profile_override: Option<String>,
    /// Explicit provider implementation from `[providers.models.<family>.<alias>].kind`.
    /// When unset, provider resolution falls back to the configured family.
    pub provider_kind: Option<String>,
    pub provider_api_url: Option<String>,
    pub zeroclaw_dir: Option<PathBuf>,
    pub secrets_encrypt: bool,
    pub reasoning_enabled: Option<bool>,
    pub reasoning_effort: Option<String>,
    /// Forward the runtime-configured `reasoning_effort` to every model on
    /// OpenAI-compatible providers, bypassing the OpenAI-reasoning-family
    /// name filter. Propagated from
    /// `ModelProviderConfig::reasoning_effort_passthrough`.
    pub reasoning_effort_passthrough: bool,
    /// HTTP request timeout in seconds for LLM model_provider API calls.
    /// `None` uses the model_provider's built-in default (120s for compatible
    /// model_providers, 600s for a non-streamed call to Anthropic's own API).
    pub provider_timeout_secs: Option<u64>,
    /// Extra HTTP headers to include in model_provider API requests.
    pub extra_headers: std::collections::HashMap<String, String>,
    /// Custom API path suffix for OpenAI-compatible model_providers
    /// (e.g. "/v2/generate" instead of the default "/chat/completions").
    pub api_path: Option<String>,
    /// Maximum output tokens for LLM model_provider API requests.
    /// `None` uses the model_provider's built-in default.
    pub provider_max_tokens: Option<u32>,
    /// Nucleus sampling probability threshold (`0.0..=1.0`).
    /// Propagated from `ModelProviderConfig::top_p`.
    pub top_p: Option<f64>,
    /// Top-K sampling token limit (`>= 0`).
    /// Propagated from `ModelProviderConfig::top_k`.
    pub top_k: Option<u32>,
    /// Minimum probability threshold relative to the most likely token (`0.0..=1.0`).
    /// Propagated from `ModelProviderConfig::min_p`.
    pub min_p: Option<f64>,
    /// When true, system messages are merged into the first user message before
    /// sending. Propagated from `ModelProviderConfig::merge_system_into_user`.
    pub merge_system_into_user: bool,
    /// Extra JSON parameters merged into API request bodies at the top level.
    /// Propagated from `ModelProviderConfig::provider_extra`.
    pub provider_extra: Option<serde_json::Value>,
    /// When `Some(false)`, strip assistant reasoning fields from outbound
    /// history replay. `None` honours provider default.
    pub replay_assistant_reasoning: Option<bool>,
    /// Forward Anthropic extended thinking through OpenAI-compatible
    /// providers: inject the runtime thinking params as an Anthropic-shaped
    /// `thinking` request object and normalize gateway thinking responses
    /// for replay. Propagated from `ModelProviderConfig::thinking_passthrough`.
    pub thinking_passthrough: bool,
    /// Forward Anthropic prompt caching through OpenAI-compatible providers:
    /// inject `cache_control` breakpoints (system prompt; rolling last
    /// message) into request bodies and capture gateway-reported cache
    /// usage. Propagated from `ModelProviderConfig::cache_passthrough`.
    pub cache_passthrough: bool,
    /// Prompt-cache entry lifetime for providers that place Anthropic
    /// cache markers (native Anthropic; compatible ones behind
    /// `cache_passthrough`). `None` keeps the 5-minute default.
    /// Propagated from `ModelProviderConfig::cache_ttl`.
    pub cache_ttl: Option<zeroclaw_config::schema::CacheTtl>,
    /// When set, the provider is asked to use its native tool-calling
    /// schema instead of OpenAI-compat tool calls. Generic across families.
    pub native_tools: Option<bool>,
    /// Wire protocol to use for this provider.
    /// `Some("responses")` routes the provider through the OpenResponses
    /// `/v1/responses` API instead of chat_completions.  `None` uses the
    /// provider's built-in default (chat_completions for most providers).
    pub wire_api: Option<String>,
    /// Enable or disable chain-of-thought thinking. Forwarded as
    /// `enable_thinking` in the request body. `None` lets the model decide.
    pub think: Option<bool>,
    /// Override the provider's vision (image input) capability. `None` keeps
    /// the provider family's built-in default; `Some(false)` marks a text-only
    /// model served by a vision-capable family as non-vision. Mapped from
    /// `ModelProviderConfig::vision`.
    pub vision: Option<bool>,
    /// Forwarded verbatim as a top-level `chat_template_kwargs` object in the
    /// request body for OpenAI-compatible providers (folded into `extra_body`
    /// by `apply_compat_options`). Consumed by chat-template-aware backends
    /// such as vLLM, SGLang, and llama.cpp.
    pub chat_template_kwargs: Option<serde_json::Value>,
    /// Wire field name for reasoning content on OpenAI-compatible requests.
    /// `None` sends the canonical `reasoning_content`. Normalized in
    /// `OpenAiCompatibleModelProvider::reasoning_key`.
    pub reasoning_key: Option<String>,
    /// Path to a custom CA certificate file for TLS connections.
    pub tls_ca_cert_path: Option<String>,
    /// The configured `[multimodal]` policy.
    ///
    /// Providers normalize image markers on their own boundary (a channel can
    /// call `chat` with raw `[IMAGE:<path>]` markers that never passed through
    /// the runtime), and that normalization now decodes pixels and applies
    /// `max_images` / `max_image_size_mb`. Carrying the configured policy here
    /// keeps that second pass on the same rules the runtime already applied,
    /// instead of silently reverting to defaults and re-trimming history a
    /// configured request had legitimately accepted.
    pub multimodal: zeroclaw_config::schema::MultimodalConfig,
    /// Installation-level translation rules for standalone provider image fetches.
    pub nat64_prefixes: Vec<String>,
    /// How compatible chat-completions providers handle images a native
    /// role=`tool` result declared in its `attachments` array; legacy tool
    /// results (no array key) pass verbatim under both settings.
    pub tool_result_image_policy: zeroclaw_config::schema::ToolResultImagePolicy,
}

/// Default HTTP timeout for provider families that usually point at a local
/// inference server. Local inference is CPU/GPU-bound, so it gets more
/// headroom than the 120 s default used for hosted APIs.
pub(crate) const LOCAL_PROVIDER_TIMEOUT_SECS_DEFAULT: u64 = 600;

fn is_ollama_provider_family(family: &str, options: &ModelProviderRuntimeOptions) -> bool {
    family == "ollama"
        || options
            .provider_kind
            .as_deref()
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .map(canonicalize_v2_model_provider_name)
            == Some("ollama")
}

fn apply_ollama_timeout_default(
    family: &str,
    entry: Option<&zeroclaw_config::schema::ModelProviderConfig>,
    options: &mut ModelProviderRuntimeOptions,
) {
    if entry.and_then(|entry| entry.timeout_secs).is_none()
        && is_ollama_provider_family(family, options)
    {
        options.provider_timeout_secs = None;
    }
}

impl Default for ModelProviderRuntimeOptions {
    fn default() -> Self {
        Self {
            auth_profile_override: None,
            provider_kind: None,
            provider_api_url: None,
            zeroclaw_dir: None,
            secrets_encrypt: true,
            reasoning_enabled: None,
            reasoning_effort: None,
            reasoning_effort_passthrough: false,
            provider_timeout_secs: None,
            extra_headers: std::collections::HashMap::new(),
            api_path: None,
            provider_max_tokens: None,
            top_p: None,
            top_k: None,
            min_p: None,
            merge_system_into_user: false,
            provider_extra: None,
            replay_assistant_reasoning: None,
            thinking_passthrough: false,
            cache_passthrough: false,
            cache_ttl: None,
            native_tools: None,
            wire_api: None,
            think: None,
            vision: None,
            chat_template_kwargs: None,
            reasoning_key: None,
            tls_ca_cert_path: None,
            tool_result_image_policy: Default::default(),
            multimodal: Default::default(),
            nat64_prefixes: Vec::new(),
        }
    }
}

pub fn model_provider_runtime_options_from_model_provider_entry(
    config: &zeroclaw_config::schema::Config,
    entry: Option<&zeroclaw_config::schema::ModelProviderConfig>,
) -> ModelProviderRuntimeOptions {
    // Resolve merge_system_into_user from the active model model_provider profile
    // by matching api_url — providers.models retains all profiles. We keep
    // this lookup based on URL match rather than identity because the entry
    // we were given may itself originate from any of those profiles.
    let merge_system_into_user = entry
        .and_then(|e| e.uri.as_deref())
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .and_then(|active_uri| {
            config
                .providers
                .models
                .iter_entries()
                .map(|(_, _, base)| base)
                .find(|p| {
                    p.uri
                        .as_deref()
                        .map(str::trim)
                        .filter(|u: &&str| !u.is_empty())
                        .map(|u: &str| u.trim_end_matches('/'))
                        == Some(active_uri.trim_end_matches('/'))
                })
        })
        .map(|p| p.merge_system_into_user)
        .unwrap_or(false);

    let tls_ca_cert_path = entry.and_then(|e| e.tls_ca_cert_path.clone());

    ModelProviderRuntimeOptions {
        auth_profile_override: None,
        provider_kind: entry.and_then(|e| {
            e.kind
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
        }),
        provider_api_url: entry.and_then(|e| e.uri.clone()),
        zeroclaw_dir: config.config_path.parent().map(PathBuf::from),
        secrets_encrypt: config.secrets.encrypt,
        reasoning_enabled: config.runtime.reasoning_enabled,
        reasoning_effort: config.runtime.reasoning_effort.clone(),
        reasoning_effort_passthrough: entry.is_some_and(|e| e.reasoning_effort_passthrough),
        provider_timeout_secs: entry.and_then(|e| e.timeout_secs),
        extra_headers: entry.map(|e| e.extra_headers.clone()).unwrap_or_default(),
        api_path: None,
        provider_max_tokens: entry.and_then(|e| e.max_tokens),
        top_p: entry.and_then(|e| e.top_p),
        top_k: entry.and_then(|e| e.top_k),
        min_p: entry.and_then(|e| e.min_p),
        merge_system_into_user,
        provider_extra: entry.and_then(|e| e.provider_extra.clone()),
        replay_assistant_reasoning: entry.and_then(|e| e.replay_assistant_reasoning),
        thinking_passthrough: entry.is_some_and(|e| e.thinking_passthrough),
        cache_passthrough: entry.is_some_and(|e| e.cache_passthrough),
        cache_ttl: entry.and_then(|e| e.cache_ttl),
        native_tools: entry.and_then(|e| e.native_tools),
        wire_api: entry.and_then(|e| e.wire_api.map(|w| w.as_str().to_string())),
        think: entry.and_then(|e| e.think),
        vision: entry.and_then(|e| e.vision),
        chat_template_kwargs: entry.and_then(|e| e.chat_template_kwargs.clone()),
        reasoning_key: entry.and_then(|e| e.reasoning_key.clone()),
        tls_ca_cert_path,
        multimodal: config.multimodal.clone(),
        nat64_prefixes: config.security.nat64_prefixes.clone(),
        tool_result_image_policy: entry
            .map(|e| e.tool_result_image_policy)
            .unwrap_or_default(),
    }
}

/// Resolve `ModelProviderRuntimeOptions` from an agent's `model_provider` alias
/// (`"<type>.<alias>"`). Returns safe defaults when the agent alias doesn't
/// exist, doesn't have a `model_provider` set, or names a non-existent entry.
pub fn provider_runtime_options_for_agent(
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> ModelProviderRuntimeOptions {
    let entry = config.model_provider_for_agent(agent_alias);
    let mut options = model_provider_runtime_options_from_model_provider_entry(config, entry);

    if let Some(agent) = config.agents.get(agent_alias) {
        let family = agent
            .model_provider
            .split_once('.')
            .map_or(agent.model_provider.as_str(), |(family, _)| family);
        apply_ollama_timeout_default(family, entry, &mut options);
    }
    if let Some(agent) = config.agents.get(agent_alias)
        && let Some((family, alias)) = agent.model_provider.split_once('.')
    {
        // Multi-endpoint families: pre-resolve the URI via the centralized
        // `resolved_endpoint_uri` dispatch (driven by
        // `for_each_model_provider_slot!`). Operator-set `base.uri` already
        // populated above wins over the family default.
        if options.provider_api_url.is_none()
            && let Some(uri) = config.providers.models.resolved_endpoint_uri(family, alias)
        {
            options.provider_api_url = Some(uri.to_string());
        }
    }

    options
}
pub fn provider_runtime_options_for_alias(
    config: &zeroclaw_config::schema::Config,
    family: &str,
    alias: &str,
) -> ModelProviderRuntimeOptions {
    let entry = config.providers.models.find(family, alias);
    let mut options = model_provider_runtime_options_from_model_provider_entry(config, entry);
    apply_ollama_timeout_default(family, entry, &mut options);
    if options.provider_api_url.is_none()
        && let Some(uri) = config.providers.models.resolved_endpoint_uri(family, alias)
    {
        options.provider_api_url = Some(uri.to_string());
    }
    options
}

/// Options to use when building a provider from a name that may be either
/// a bare family or a dotted alias. Dotted names yield alias-resolved
/// options; bare names inherit only provider-agnostic settings from
/// `fallback`.
pub fn options_for_provider_ref(
    config: &zeroclaw_config::schema::Config,
    name: &str,
    fallback: &ModelProviderRuntimeOptions,
) -> ModelProviderRuntimeOptions {
    match name.split_once('.') {
        Some((family, alias)) => provider_runtime_options_for_alias(config, family, alias),
        None => {
            let mut options = fallback.clone();
            options
                .nat64_prefixes
                .clone_from(&config.security.nat64_prefixes);
            options.provider_kind = None;
            options.provider_api_url = None;
            // `vision` is provider-specific: a bare family ref must not inherit
            // the fallback provider's capability flag. Clearing it falls back to
            // the family default (or the choke point's own resolution).
            options.vision = None;
            // `reasoning_effort_passthrough` is a per-entry opt-in on a
            // verified backend; a bare family has no entry and gets the
            // default filter. The provider-agnostic `reasoning_effort` stays.
            options.reasoning_effort_passthrough = false;
            // The reasoning wire key is another per-entry opt-in.
            options.reasoning_key = None;
            // Tool-result image handling is provider-specific: a bare
            // fallback family must use its own default rather than inherit
            // the previous provider alias's policy.
            options.tool_result_image_policy = Default::default();
            // Cache settings are provider-entry opt-ins: `cache_ttl` is a
            // paid lifetime choice and `cache_passthrough` gates marker
            // injection, so a bare family ref must not inherit another
            // alias's cache opt-ins (there is no entry to turn them off on).
            options.cache_ttl = None;
            options.cache_passthrough = false;
            if canonicalize_v2_model_provider_name(name) == "ollama" {
                options.provider_timeout_secs = None;
            }
            // Sampling overrides are per-alias opt-ins; non-standard keys like
            // `top_k` / `min_p` are rejected by strict endpoints, so a bare
            // family ref must not inherit another alias's sampling parameters.
            options.top_p = None;
            options.top_k = None;
            options.min_p = None;
            // `multimodal` is deliberately NOT reset: it is the root
            // `[multimodal]` section, identical for every alias, so a bare
            // family ref inherits the same operator policy rather than
            // silently reverting to library defaults.
            options
        }
    }
}

pub use zeroclaw_infra::redact::scrub_secret_patterns;

pub(crate) fn truncate_api_error(input: &str) -> String {
    if input.chars().count() <= MAX_API_ERROR_CHARS {
        return input.to_string();
    }

    let mut end = MAX_API_ERROR_CHARS;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }

    // The loop above stops on a character boundary, so `get` always succeeds.
    format!("{}...", input.get(..end).unwrap_or_default())
}

/// Sanitize API error text by scrubbing secrets and truncating length.
pub fn sanitize_api_error(input: &str) -> String {
    truncate_api_error(&scrub_secret_patterns(input))
}

/// Whether `message` mentions tools as a standalone word rather than as a
/// fragment of a larger identifier.
///
/// Hyphens and underscores count as word characters so model names and
/// identifiers such as `tool-model`, `toolformer-v2`, `multi_tool` or
/// `toolkit` are not mistaken for the endpoint reporting a tools conflict.
/// Only a bare `tool` / `tools` token matches.
fn mentions_tools_token(message: &str) -> bool {
    let is_word_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    // Every word character is ASCII, so testing the neighbouring byte is
    // exact: no byte of a multi-byte character is ASCII.
    let bytes = message.as_bytes();

    message.match_indices("tool").any(|(start, token)| {
        let mut end = start + token.len();
        // Accept the plural form as part of the same token.
        if bytes.get(end) == Some(&b's') {
            end += 1;
        }

        let preceded_by_word_char = start
            .checked_sub(1)
            .and_then(|before| bytes.get(before))
            .map(|byte| *byte as char)
            .is_some_and(is_word_char);
        let followed_by_word_char = bytes
            .get(end)
            .map(|byte| *byte as char)
            .is_some_and(is_word_char);

        !preceded_by_word_char && !followed_by_word_char
    })
}

/// Split a provider error message into independent clauses at `;`, newlines,
/// and sentence-ending periods (a `.` followed by whitespace or end of
/// input, so identifiers like `gpt-4.1` stay intact).
///
/// Compound provider errors can chain unrelated failures in one message;
/// capability predicates must be evaluated within a single clause so that
/// independent clauses cannot collectively satisfy them.
fn error_message_clauses(message: &str) -> Vec<&str> {
    let bytes = message.as_bytes();
    let mut clauses = Vec::new();
    let mut start = 0usize;
    for (i, c) in message.char_indices() {
        let is_boundary = match c {
            ';' | '\n' => true,
            '.' => bytes.get(i + 1).is_none_or(u8::is_ascii_whitespace),
            _ => false,
        };
        // `start` and `i` both come from `char_indices`, so `get` always
        // succeeds. Were it ever to fail, no clause can satisfy a capability
        // predicate, which is the safe answer.
        if is_boundary {
            let Some(clause) = message.get(start..i) else {
                return Vec::new();
            };
            clauses.push(clause);
            start = i + c.len_utf8();
        }
    }
    let Some(last) = message.get(start..) else {
        return Vec::new();
    };
    clauses.push(last);
    clauses
}

/// Whether an endpoint explicitly rejected combining function tools with
/// `reasoning_effort`.
///
/// This predicate is intentionally narrow: callers may retry once with
/// `reasoning_effort: "none"` only when the endpoint itself reports this exact
/// capability mismatch. Other reasoning or tool errors must propagate
/// unchanged. A single clause of the message must report the relationship —
/// unrelated clauses of a compound error (e.g. `reasoning_effort value is
/// unsupported; tools must be an array`) do not collectively qualify.
pub(crate) fn rejects_tools_with_reasoning_effort(status: reqwest::StatusCode, body: &str) -> bool {
    if !matches!(
        status,
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return false;
    }

    let (message, parameter) = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => {
            let message = value
                .pointer("/error/message")
                .or_else(|| value.get("message"))
                .or_else(|| value.get("detail"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let parameter = value
                .pointer("/error/param")
                .or_else(|| value.get("param"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            (message, parameter)
        }
        Err(_) => (body.to_ascii_lowercase(), String::new()),
    };
    let clauses = error_message_clauses(&message);
    // The structured `param` field is message-global; letting it satisfy an
    // arbitrary clause would recreate the cross-clause false positive, so it
    // counts as the reasoning signal only when the message has a single
    // substantive clause for it to describe.
    let single_clause = clauses.iter().filter(|c| !c.trim().is_empty()).count() <= 1;
    clauses.into_iter().any(|clause| {
        let mentions_reasoning_effort = clause.contains("reasoning_effort")
            || clause.contains("reasoning effort")
            || (single_clause && parameter == "reasoning_effort");
        let mentions_tools = mentions_tools_token(clause);
        let reports_incompatibility = [
            "not supported",
            "unsupported",
            "cannot be used",
            "can't be used",
            "incompatible",
            "not allowed",
        ]
        .iter()
        .any(|hint| clause.contains(hint));

        mentions_reasoning_effort && mentions_tools && reports_incompatibility
    })
}

/// Lowercased model id without any `vendor/` routing prefix.
fn bare_model_id(model: &str) -> String {
    model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase()
}

/// OpenAI reasoning models (o1/o3/o4, GPT-5.x) accept `reasoning_effort`;
/// the `gpt-5*-chat-latest` router models do not.
pub(crate) fn is_openai_reasoning_model(model: &str) -> bool {
    let id = bare_model_id(model);
    let is_gpt5_chat_latest = id.starts_with("gpt-5") && id.ends_with("-chat-latest");
    id == "o1"
        || id.starts_with("o1-")
        || id == "o3"
        || id.starts_with("o3-")
        || id == "o4"
        || id.starts_with("o4-")
        || (id.starts_with("gpt-5") && !is_gpt5_chat_latest)
}

/// Fit the per-turn reasoning effort (`minimal` through `xhigh`) to `model`.
/// `gpt-5-pro` accepts only `high` and GPT-5.2+ Pro models start at
/// `medium`; only GPT-5 base models keep `minimal` and only GPT-5.2+ or
/// `*-codex-max` keep `xhigh`; `gpt-5.1-codex-mini` accepts only `medium`
/// and `high`. Every other model gets the `low`/`medium`/`high` all
/// reasoning models accept.
pub(crate) fn turn_reasoning_effort_for_model(model: &str, effort: &'static str) -> &'static str {
    let id = bare_model_id(model);
    let is_pro = id
        .strip_prefix("gpt-5")
        .map(|rest| rest.trim_start_matches(|c: char| c == '-' || c == '.' || c.is_ascii_digit()))
        .is_some_and(|rest| rest == "pro" || rest.starts_with("pro-"));
    if is_pro {
        if id.starts_with("gpt-5-pro") {
            return "high";
        }
        if matches!(effort, "minimal" | "low") {
            return "medium";
        }
    }
    if id == "gpt-5.1-codex-mini" {
        return match effort {
            "high" | "xhigh" => "high",
            _ => "medium",
        };
    }
    match effort {
        "minimal" if !((id == "gpt-5" || id.starts_with("gpt-5-")) && !id.contains("codex")) => {
            "low"
        }
        "xhigh" if !(id.contains("codex-max") || gpt5_minor_version(&id) >= Some(2)) => "high",
        _ => effort,
    }
}

/// `N` of a `gpt-5.N…` id.
fn gpt5_minor_version(id: &str) -> Option<u32> {
    let rest = id.strip_prefix("gpt-5.")?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest.get(..digits)?.parse().ok()
}

/// Format an error including its full source chain and sanitize the result.
pub fn format_error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut formatted = String::new();
    let _ = std::fmt::Write::write_fmt(&mut formatted, format_args!("{error}"));
    let mut current = error.source();
    while let Some(source) = current {
        let _ = std::fmt::Write::write_fmt(&mut formatted, format_args!(": {source}"));
        current = source.source();
    }
    sanitize_api_error(&formatted)
}

/// Maximum silence between body reads on provider SSE streams. A provider's
/// effective bound is derived from this floor by [`stream_idle_timeout`].
pub(crate) const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The streaming read-idle bound in effect on a provider connection.
/// `timeout_secs` governs the bound, so idle-timeout errors also name the
/// knob that raises it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StreamIdleBound(std::time::Duration);

impl StreamIdleBound {
    /// The bound's duration.
    pub(crate) fn duration(self) -> std::time::Duration {
        self.0
    }
}

/// Effective streaming idle bound for a provider configured with
/// `timeout_secs`: the 300 s [`STREAM_IDLE_TIMEOUT`] floor, or `timeout_secs`
/// when set higher. An unset or lower `timeout_secs` keeps the 300 s default,
/// so the bound is never tightened below the floor.
pub(crate) fn stream_idle_timeout(timeout_secs: u64) -> StreamIdleBound {
    StreamIdleBound(STREAM_IDLE_TIMEOUT.max(std::time::Duration::from_secs(timeout_secs)))
}

/// Error text for a failed streaming read. A read/idle timeout names the bound
/// that fired instead of reqwest's bare "operation timed out" and says that
/// raising `timeout_secs` waits longer. Every other error, including connect
/// failures, keeps the sanitized reqwest chain unchanged.
pub(crate) fn stream_idle_error_message(
    error: &reqwest::Error,
    idle_timeout: StreamIdleBound,
) -> String {
    if error.is_timeout() && !error.is_connect() {
        let secs = idle_timeout.duration().as_secs();
        format!(
            "no data from provider for {secs}s (stream idle timeout; raise timeout_secs above {secs}s to wait longer): {}",
            format_error_chain(error)
        )
    } else {
        format_error_chain(error)
    }
}

/// Build a sanitized model_provider error from a failed HTTP response.
pub async fn api_error(model_provider: &str, response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let body = response
        .text()
        .await
        .unwrap_or_else(|_| "<failed to read model_provider error body>".to_string());
    api_error_from_parts(model_provider, status, &body)
}

/// Build a sanitized model_provider error after a caller has already consumed
/// the response body to classify a narrowly bounded fallback.
pub(crate) fn api_error_from_parts(
    model_provider: &str,
    status: reqwest::StatusCode,
    body: &str,
) -> anyhow::Error {
    let sanitized = sanitize_api_error(body);
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "model_provider": model_provider,
                "status": status.as_u16(),
                "body": sanitized,
            })),
        "providers: API error"
    );
    anyhow::Error::msg(format!(
        "{model_provider} API error ({status}): {sanitized}"
    ))
}

/// Resolve API key for a model_provider from the typed alias config/override.
/// Env-var bridges land on the alias field at config-load via the
/// `ZEROCLAW_*` schema-mirror grammar; this constructor boundary deliberately
/// does not read provider-specific global variables.
fn resolve_model_provider_credential(
    _name: &str,
    credential_override: Option<&str>,
) -> Option<String> {
    credential_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

use zeroclaw_infra::redact::KEY_PREFIX_MODEL_PROVIDERS;

fn check_api_key_prefix(model_provider_name: &str, key: &str) -> Option<&'static str> {
    let likely_model_provider = KEY_PREFIX_MODEL_PROVIDERS
        .iter()
        .find(|(prefix, _)| key.starts_with(prefix))
        .map(|(_, name)| *name)?;

    // Only flag mismatch when the configured `model_provider_name` is itself
    // one whose key format we recognize — derived from the same table so the
    // gate can never drift from the prefix detection above.
    let recognized = KEY_PREFIX_MODEL_PROVIDERS
        .iter()
        .any(|(_, name)| *name == model_provider_name);
    if !recognized {
        return None;
    }

    if model_provider_name == likely_model_provider {
        None
    } else {
        Some(likely_model_provider)
    }
}

pub fn create_model_provider(
    name: &str,
    api_key: Option<&str>,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_model_provider_inner(
        None,
        name,
        "default",
        api_key,
        None,
        &ModelProviderRuntimeOptions::default(),
    )
}

/// Factory: create model_provider with runtime options.
/// Legacy entry point — see [`create_model_provider`].
pub fn create_model_provider_with_options(
    name: &str,
    api_key: Option<&str>,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_model_provider_inner(None, name, "default", api_key, None, options)
}

/// Factory: create model_provider with optional custom base URL.
/// Legacy entry point — see [`create_model_provider`].
pub fn create_model_provider_with_url(
    name: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_model_provider_inner(
        None,
        name,
        "default",
        api_key,
        api_url,
        &ModelProviderRuntimeOptions::default(),
    )
}

pub fn create_model_provider_for_alias(
    config: &zeroclaw_config::schema::Config,
    family: &str,
    alias: &str,
    api_key: Option<&str>,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_model_provider_inner(Some(config), family, alias, api_key, None, options)
}

/// Factory: create model_provider with alias context AND custom base URL.
pub fn create_model_provider_for_alias_with_url(
    config: &zeroclaw_config::schema::Config,
    family: &str,
    alias: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_model_provider_inner(Some(config), family, alias, api_key, api_url, options)
}

#[must_use]
pub fn canonicalize_v2_model_provider_name(name: &str) -> &str {
    match name {
        // Vendor-canonical synonyms.
        "azure_openai" | "azure-openai" => "azure",
        "grok" => "xai",
        "google" | "google-gemini" => "gemini",
        "together-ai" => "together",
        "fireworks-ai" => "fireworks",
        "vercel-ai" => "vercel",
        "cloudflare-ai" => "cloudflare",
        "nvidia-nim" | "build.nvidia.com" => "nvidia",
        "aws-bedrock" => "bedrock",
        "lm-studio" => "lmstudio",
        "lite-llm" => "litellm",
        "hf" => "huggingface",
        "01ai" | "lingyiwanwu" => "yi",
        "tencent" => "hunyuan",
        "baidu" => "qianfan",
        "github-copilot" => "copilot",
        "ovhcloud" => "ovh",
        "opencode-zen" => "opencode",
        "llama.cpp" => "llamacpp",
        "deep-myst" => "deepmyst",
        "silicon-flow" => "siliconflow",
        "deep-infra" => "deepinfra",
        "ai21-labs" => "ai21",
        "friendliai" => "friendli",
        "lepton-ai" => "lepton",
        "lambda-ai" => "lambda_ai",
        "github-models" => "github_models",
        "step" => "stepfun",
        // Moonshot / Kimi (regional + code variants fold to one family).
        "kimi" | "kimi-cn" | "kimi-intl" | "kimi-global" | "kimi-code" | "kimi_coding"
        | "kimi_for_coding" | "moonshot-cn" | "moonshot-intl" | "moonshot-global" => "moonshot",
        // Qwen / DashScope / Bailian.
        "qwen-cn"
        | "qwen-intl"
        | "qwen-us"
        | "qwen-international"
        | "qwen-code"
        | "qwen-oauth"
        | "qwen_oauth"
        | "dashscope"
        | "dashscope-cn"
        | "dashscope-intl"
        | "dashscope-us"
        | "dashscope-international"
        | "bailian"
        | "aliyun-bailian"
        | "aliyun" => "qwen",
        // GLM / Zhipu.
        "zhipu" | "glm-global" | "zhipu-global" | "glm-cn" | "zhipu-cn" | "bigmodel" => "glm",
        // Z.AI.
        "z.ai" | "zai-global" | "z.ai-global" | "zai-cn" | "z.ai-cn" => "zai",
        // Minimax (cn/intl + oauth).
        "minimax-intl"
        | "minimax-io"
        | "minimax-global"
        | "minimax-portal"
        | "minimax-portal-global"
        | "minimax-cn"
        | "minimaxi"
        | "minimax-portal-cn"
        | "minimax-oauth"
        | "minimax-oauth-global"
        | "minimax-oauth-cn" => "minimax",
        // Doubao / Volcengine.
        "volcengine" | "ark" | "doubao-cn" => "doubao",
        // Gemini CLI is its own typed slot (subprocess runtime).
        "gemini-cli" => "gemini_cli",
        // Grok Build CLI is its own typed slot (subprocess runtime).
        "grok-cli" | "grokcli" => "grok_cli",
        // Antigravity CLI is its own typed slot (ACP subprocess runtime).
        "antigravity-cli" | "agy" => "antigravity_cli",
        // Stepfun-intl folds with a different uri at the schema layer.
        "stepfun-intl" | "step-intl" => "stepfun",
        // Anthropic special folds.
        "claude-code" | "anthropic-custom" => "anthropic",
        // OpenCode regional fold (alias differs at the schema layer).
        "opencode-go" => "opencode",
        // Already canonical, or a name the factory's match arms can reject
        // with a useful error.
        _ => name,
    }
}

fn split_v2_colon_url(name: &str) -> (&str, Option<&str>) {
    if let Some((prefix, url)) = name.split_once(':')
        && (url.starts_with("http://") || url.starts_with("https://"))
    {
        return (prefix, Some(url));
    }
    (name, None)
}

pub(crate) fn moonshot_code_base_url() -> &'static str {
    <zeroclaw_config::schema::MoonshotEndpoint as zeroclaw_config::schema::ModelEndpoint>::uri(
        &zeroclaw_config::schema::MoonshotEndpoint::Code,
    )
}

fn is_legacy_kimi_code_alias(name: &str) -> bool {
    matches!(name, "kimi-code" | "kimi_coding" | "kimi_for_coding")
}

/// Mark a freshly constructed provider as a known leaf and apply its optional
/// config `vision` capability override. Called at every exit of
/// `create_model_provider_inner`, before Reliable/Router composition.
fn apply_factory_leaf_metadata(
    provider: Box<dyn ModelProvider>,
    vision: Option<bool>,
) -> Box<dyn ModelProvider> {
    Box::new(vision_override::VisionOverrideProvider::factory_leaf(
        provider, vision,
    ))
}

/// Reject configuration that would let a persisted Anthropic OAuth alias
/// bypass its typed stored-profile implementation. Config loading records
/// validation failures but continues, so every alias-aware construction path
/// must preserve the schema's presence-based admission rules.
/// Check persisted fields, the separately supplied effective kind, and raw
/// caller URLs before normalization or dispatch can discard contradictions.
fn reject_anthropic_oauth_config_conflicts(
    config: &zeroclaw_config::schema::Config,
    family: &str,
    alias: &str,
    provider_kind: &str,
    caller_urls: [Option<&str>; 3],
) -> anyhow::Result<()> {
    if canonicalize_v2_model_provider_name(family) != "anthropic" {
        return Ok(());
    }

    let Some(entry) = config.providers.models.anthropic.get(alias) else {
        return Ok(());
    };
    if entry.auth_mode != Some(zeroclaw_config::schema::AnthropicAuthMode::OAuth) {
        return Ok(());
    }
    reject_anthropic_oauth_persisted_fields(alias, entry)?;
    if provider_kind != "anthropic" {
        anyhow::bail!(
            "providers.models.anthropic.{alias}: auth_mode = \"oauth\" requires the native anthropic provider kind, not {provider_kind}"
        );
    }
    for url in caller_urls {
        if !zeroclaw_config::schema::AnthropicModelProviderConfig::has_official_oauth_endpoint(url)
        {
            anyhow::bail!(
                "providers.models.anthropic.{alias}: auth_mode = \"oauth\" requires the official https://api.anthropic.com endpoint"
            );
        }
    }
    Ok(())
}

/// Check the saved slot independently of caller arguments once OAuth is selected.
fn reject_anthropic_oauth_persisted_fields(
    alias: &str,
    entry: &zeroclaw_config::schema::AnthropicModelProviderConfig,
) -> anyhow::Result<()> {
    if entry.base.api_key.is_some() {
        anyhow::bail!(
            "providers.models.anthropic.{alias}: auth_mode = \"oauth\" must not be combined with api_key"
        );
    }
    if entry.base.kind.is_some() {
        anyhow::bail!(
            "providers.models.anthropic.{alias}: auth_mode = \"oauth\" must not be combined with kind"
        );
    }
    if !zeroclaw_config::schema::AnthropicModelProviderConfig::has_official_oauth_endpoint(
        entry.base.uri.as_deref(),
    ) {
        anyhow::bail!(
            "providers.models.anthropic.{alias}: auth_mode = \"oauth\" requires the official https://api.anthropic.com endpoint"
        );
    }
    Ok(())
}

/// Factory: create model_provider with optional base URL and runtime options.
fn create_model_provider_inner(
    config: Option<&zeroclaw_config::schema::Config>,
    raw_name: &str,
    alias: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    if let Some((prefix, url)) = raw_name.split_once(':') {
        let url = url.trim();
        if matches!(prefix, "custom" | "anthropic-custom")
            && (url.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")))
        {
            anyhow::bail!(
                "Custom model_provider `{prefix}:<url>` requires a URL beginning with http:// or https://. \
                 Set `[providers.models.custom.<alias>] uri = \"https://your-api.com\"` or pass a valid URL."
            );
        }
    }
    let (split_name, split_url) = split_v2_colon_url(raw_name);
    let legacy_kimi_code = is_legacy_kimi_code_alias(split_name);
    let api_url = api_url.or(split_url);
    let name = canonicalize_v2_model_provider_name(split_name);
    let provider_kind = options
        .provider_kind
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(canonicalize_v2_model_provider_name)
        .unwrap_or(name);

    if let Some(config) = config {
        reject_anthropic_oauth_config_conflicts(
            config,
            name,
            alias,
            provider_kind,
            [api_url, split_url, options.provider_api_url.as_deref()],
        )?;
    }

    // A broader config-ownership refactor can replace this narrow config-map
    // boundary when all typed-family `kind` behavior is unified.
    let factory_config = if factory::uses_cross_family_anthropic_static_auth(name, provider_kind) {
        None
    } else {
        config
    };

    // V2 spelled OpenAI Codex as `openai-codex` / `openai_codex` / `codex`.
    // V3 dispatches via `requires_openai_auth = true` on the typed alias, but
    // factory callers that pass the legacy spelling expect a working
    // construction here.
    if matches!(provider_kind, "openai-codex" | "openai_codex" | "codex") {
        return Ok(apply_factory_leaf_metadata(
            Box::new(
                openai_codex::OpenAiCodexModelProvider::new(alias, options, api_key)?
                    .with_reasoning_surface(openai_reasoning::ReasoningSurface::Subscription),
            ),
            options.vision,
        ));
    }
    let resolved_credential = resolve_model_provider_credential(provider_kind, api_key)
        .map(|v| String::from_utf8(v.into_bytes()).unwrap_or_default());
    let key = resolved_credential.as_deref();

    // Pre-flight: catch obvious API-key / model_provider mismatches early.
    if let Some(key_value) = key {
        let is_custom =
            provider_kind.starts_with("custom:") || provider_kind.starts_with("anthropic-custom:");
        let has_custom_url = api_url.map(str::trim).filter(|u| !u.is_empty()).is_some();
        if !is_custom
            && !has_custom_url
            && let Some(likely_model_provider) = check_api_key_prefix(provider_kind, key_value)
        {
            // A key is operator text and may hold multi-byte characters, so
            // the eight-byte preview stops before one it would split.
            let visible = key_value
                .get(..key_value.floor_char_boundary(8))
                .unwrap_or_default();
            anyhow::bail!(
                "API key prefix mismatch: key \"{visible}...\" looks like a \
                     {likely_model_provider} key, but model_provider \"{provider_kind}\" is selected. \
                     Set the correct provider-specific env var or use `-p {likely_model_provider}`."
            );
        }
    }

    // Resolve the effective endpoint URL for the dispatch arms below.
    // Precedence: `api_url` parameter (operator-set base.uri), then
    // `options.provider_api_url` (pre-resolved family endpoint URI from the
    // typed alias's `*Endpoint::uri()` for multi-endpoint families).
    let resolved_url: Option<&str> =
        api_url
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| {
                options
                    .provider_api_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            });

    if legacy_kimi_code {
        let base_url = match resolved_url {
            Some(url) => url,
            None => moonshot_code_base_url(),
        };
        return Ok(apply_factory_leaf_metadata(
            factory::apply_compat_options(
                factory::build_kimi_code_compat(alias, key, base_url),
                options,
            ),
            options.vision,
        ));
    }

    factory::dispatch_family_factory(
        factory_config,
        provider_kind,
        alias,
        key,
        resolved_url,
        options,
    )
    .map(|provider| apply_factory_leaf_metadata(provider, options.vision))
}

pub fn create_resilient_model_provider_with_options(
    primary_name: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    reliability: &zeroclaw_config::schema::ReliabilityConfig,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    let primary_model_provider =
        create_model_provider_inner(None, primary_name, "default", api_key, api_url, options)?;

    let reliable = ReliableModelProvider::new(
        primary_name,
        vec![(primary_name.to_string(), primary_model_provider)],
        reliability.provider_retries,
        reliability.provider_backoff_ms,
    )
    .with_api_keys(reliability.api_keys.clone());

    Ok(Box::new(reliable))
}

/// Wrap the primary model_provider in a retry/backoff harness with full
/// alias context. Production callers (gateway, orchestrator) use this so
/// the dispatch sees the typed alias config and routes Azure/Codex/Gemini
/// extras correctly.
pub fn create_resilient_model_provider_for_alias(
    config: &zeroclaw_config::schema::Config,
    family: &str,
    alias: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    reliability: &zeroclaw_config::schema::ReliabilityConfig,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_resilient_model_provider_for_alias_with_model_override(
        config,
        family,
        alias,
        api_key,
        api_url,
        reliability,
        options,
        None,
    )
}

fn create_resilient_model_provider_for_alias_with_model_override(
    config: &zeroclaw_config::schema::Config,
    family: &str,
    alias: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    reliability: &zeroclaw_config::schema::ReliabilityConfig,
    options: &ModelProviderRuntimeOptions,
    primary_model_override: Option<&str>,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    let primary_model_provider =
        create_model_provider_inner(Some(config), family, alias, api_key, api_url, options)?;

    let mut model_providers: Vec<ReliableModelProviderEntry> = Vec::new();
    push_pinned_entries(
        &mut model_providers,
        config,
        family,
        alias,
        primary_model_provider,
        primary_model_override,
    );

    let mut visited: Vec<String> = vec![format!("{family}.{alias}")];
    if let Some(entry) = config.providers.models.find(family, alias) {
        append_fallback_chain(
            &mut model_providers,
            config,
            &entry.fallback,
            &mut visited,
            1,
        )?;
    }

    let reliable = ReliableModelProvider::new_with_entries(
        alias,
        model_providers,
        reliability.provider_retries,
        reliability.provider_backoff_ms,
    )
    .with_api_keys(reliability.api_keys.clone());

    Ok(Box::new(reliable))
}

fn push_pinned_entries(
    out: &mut Vec<ReliableModelProviderEntry>,
    config: &zeroclaw_config::schema::Config,
    family: &str,
    alias: &str,
    built: Box<dyn ModelProvider>,
    primary_model_override: Option<&str>,
) {
    let entry = config.providers.models.find(family, alias);
    let primary_model = primary_model_override
        .and_then(|model| {
            let trimmed = model.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .or_else(|| entry.and_then(|e| e.model.as_deref()));
    let extra_models: &[String] = entry.map(|e| e.fallback_models.as_slice()).unwrap_or(&[]);
    let cooldown_key = format!("{family}.{alias}");

    let Some(primary_model) = primary_model else {
        out.push(ReliableModelProviderEntry::new_with_candidate(
            family,
            cooldown_key.clone(),
            cooldown_key,
            built,
        ));
        return;
    };

    let built: std::sync::Arc<dyn ModelProvider> = std::sync::Arc::from(built);
    out.push(ReliableModelProviderEntry::new_pinned(
        family,
        cooldown_key.clone(),
        alias,
        primary_model,
        Box::new(std::sync::Arc::clone(&built)),
    ));
    for model in extra_models {
        if model.trim().is_empty() || model == primary_model {
            continue;
        }
        out.push(ReliableModelProviderEntry::new_pinned(
            family,
            cooldown_key.clone(),
            alias,
            model,
            Box::new(std::sync::Arc::clone(&built)),
        ));
    }
}

fn append_fallback_chain(
    out: &mut Vec<ReliableModelProviderEntry>,
    config: &zeroclaw_config::schema::Config,
    refs: &[zeroclaw_config::providers::ModelProviderRef],
    visited: &mut Vec<String>,
    depth: usize,
) -> anyhow::Result<()> {
    if depth > zeroclaw_config::providers::MAX_FALLBACK_DEPTH {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                        "max_depth": zeroclaw_config::providers::MAX_FALLBACK_DEPTH
                })),
            "fallback chain exceeds max depth; pruning"
        );
        return Ok(());
    }
    for fallback_ref in refs {
        let raw = fallback_ref.as_str().trim();
        if raw.is_empty() {
            continue;
        }
        let Some((family, alias, entry)) = config.providers.models.find_by_name(raw) else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"fallback": raw})),
                "fallback ref does not resolve; skipping"
            );
            continue;
        };
        let resolved = format!("{family}.{alias}");
        if visited.iter().any(|v| v == &resolved) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"fallback": resolved})),
                "fallback ref closes a cycle; pruning"
            );
            continue;
        }

        let opts = provider_runtime_options_for_alias(config, family, &alias);
        if !factory::fallback_auth_ready_for_alias(
            config,
            family,
            &alias,
            entry.api_key.as_deref(),
            &opts,
        ) {
            let profile = format!("[providers.models.{family}.{alias}]");
            anyhow::bail!(
                "Fallback provider `{raw}` resolved to `{resolved}` ({profile}) but no \
                 profile-resolved credential exists. Set `api_key` on {profile}, configure \
                 the alias's external auth flow, or remove it from `fallback`."
            );
        }

        match create_model_provider_inner(
            Some(config),
            family,
            &alias,
            entry.api_key.as_deref(),
            entry.uri.as_deref(),
            &opts,
        ) {
            Ok(built) => push_pinned_entries(out, config, family, &alias, built, None),
            Err(e) => {
                let profile = format!("[providers.models.{family}.{alias}]");
                anyhow::bail!(
                    "Fallback provider `{raw}` resolved to `{resolved}` ({profile}) failed to \
                     build: {e}"
                );
            }
        }

        visited.push(resolved.clone());
        append_fallback_chain(out, config, &entry.fallback, visited, depth + 1)?;
        visited.pop();
    }
    Ok(())
}

pub fn create_resilient_model_provider_from_ref(
    config: &zeroclaw_config::schema::Config,
    name: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    reliability: &zeroclaw_config::schema::ReliabilityConfig,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_resilient_model_provider_from_ref_with_model_override(
        config,
        name,
        api_key,
        api_url,
        reliability,
        options,
        None,
    )
}

/// A provider resolved from a config reference together with the model declared
/// by that same alias. The model is an on-demand view of Config, not stored
/// provider state.
pub struct ResolvedModelProviderRef {
    pub provider: Box<dyn ModelProvider>,
    pub model: Option<String>,
}

/// Build a **bare** (non-resilient) provider named by `name` - a bare family
/// (`"llamacpp"`), a dotted alias (`"llamacpp.text_model"`), or a `custom:<url>`
/// ref - resolving its alias-specific runtime options from `config`: the
/// `vision` capability override, the endpoint URI, and per-alias credentials
/// from `[providers.models.<family>.<alias>]`.
///
/// Unlike the legacy `create_model_provider(name, None)` (which passes
/// `config = None` and `ModelProviderRuntimeOptions::default()`, so it cannot see
/// any per-alias config), this honors the alias's `vision` override and typed
/// config while returning an un-wrapped provider - the shape the dedicated
/// vision route needs so its configured `[multimodal] vision_model_provider`
/// respects a per-alias `vision = true/false`.
pub fn create_model_provider_from_ref(
    config: &zeroclaw_config::schema::Config,
    name: &str,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_model_provider_from_ref_with_model(config, name).map(|resolved| resolved.provider)
}

/// Resolve a provider reference and its alias-owned model as one materialized
/// view. Callers may apply their own explicit model override after resolution;
/// when the reference is bare or URL-based, `model` is `None`.
pub fn create_model_provider_from_ref_with_model(
    config: &zeroclaw_config::schema::Config,
    name: &str,
) -> anyhow::Result<ResolvedModelProviderRef> {
    // A dotted `<family>.<alias>` that names a REAL configured entry resolves
    // through the alias factory (honoring the alias's `vision` override, endpoint
    // URI and credentials). Two exclusions keep the intact name flowing to the
    // factory instead:
    //   * a `custom:<url>` / `anthropic-custom:<url>` colon ref whose host carries
    //     dots (the pre-dot segment holds the scheme colon, e.g. `custom:https://api`
    //     from `custom:https://api.example.com/v1`) - splitting would truncate it;
    //   * a dotted ref to a NON-existent alias - splitting it and building the bare
    //     family would silently fall OPEN to a family-default provider (e.g. a
    //     typoed `vision_model_provider = "llamacpp.typo"` would route images to a
    //     default llama.cpp instead of erroring).
    // In both cases the intact name reaches `create_model_provider_inner`, which
    // applies family defaults or errors on an unknown provider - keeping a bad ref
    // fail-closed, exactly as the legacy `create_model_provider(vp, None)` did.
    if let Some((family, alias)) = name.split_once('.')
        && !family.contains(':')
        && let Some(entry) = config.providers.models.find(family, alias)
    {
        let options = provider_runtime_options_for_alias(config, family, alias);
        let provider = create_model_provider_inner(
            Some(config),
            family,
            alias,
            entry.api_key.as_deref(),
            entry.uri.as_deref(),
            &options,
        )?;
        let model = entry
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(ToString::to_string);
        return Ok(ResolvedModelProviderRef { provider, model });
    }
    let options = provider_runtime_options_for_bare_family(config);
    let provider = create_model_provider_inner(None, name, "default", None, None, &options)?;
    Ok(ResolvedModelProviderRef {
        provider,
        model: None,
    })
}

/// Runtime options for a **bare family** reference (e.g. `ollama`), which has no
/// alias entry to resolve.
///
/// Provider construction for these names stays on the family-default path
/// (`config = None` at `create_model_provider_inner`) — that is what keeps a
/// dotted-but-dangling ref fail-closed, per the exclusions documented in
/// [`create_model_provider_from_ref_with_model`]. The config-owned
/// `[multimodal]` policy must still reach the provider, though.
///
/// `ModelProviderRuntimeOptions::default()` embeds `MultimodalConfig::default()`
/// (`max_images = 4`, `max_image_size_mb = 5`). A configured
/// `vision_model_provider = "ollama"` with `max_images = 8` would otherwise
/// re-normalize already-prepared messages under the default cap at the provider
/// boundary, evicting the request's oldest images down to 4 even though the
/// operator's configuration legitimately accepted 8.
///
/// Only config-owned policy is carried across; every entry-specific option
/// (kind, URI, credentials, `vision`, ...) stays at its default, since a bare
/// family name names no entry to take them from.
///
/// Public because the runtime's live model-switch path builds a replacement
/// provider from the same config and must resolve the same options — a bare
/// family switch that fell back to `ModelProviderRuntimeOptions::default()`
/// would rebuild the provider boundary under default caps, exactly the
/// mismatch above.
pub fn provider_runtime_options_for_bare_family(
    config: &zeroclaw_config::schema::Config,
) -> ModelProviderRuntimeOptions {
    ModelProviderRuntimeOptions {
        multimodal: config.multimodal.clone(),
        nat64_prefixes: config.security.nat64_prefixes.clone(),
        ..ModelProviderRuntimeOptions::default()
    }
}

fn create_resilient_model_provider_from_ref_with_model_override(
    config: &zeroclaw_config::schema::Config,
    name: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    reliability: &zeroclaw_config::schema::ReliabilityConfig,
    options: &ModelProviderRuntimeOptions,
    primary_model_override: Option<&str>,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    match name.split_once('.') {
        Some((family, alias)) => create_resilient_model_provider_for_alias_with_model_override(
            config,
            family,
            alias,
            api_key,
            api_url,
            reliability,
            options,
            primary_model_override,
        ),
        None => create_resilient_model_provider_with_options(
            name,
            api_key,
            api_url,
            reliability,
            options,
        ),
    }
}

pub fn create_routed_model_provider_with_options(
    config: &zeroclaw_config::schema::Config,
    primary_name: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    reliability: &zeroclaw_config::schema::ReliabilityConfig,
    model_routes: &[zeroclaw_config::schema::ModelRouteConfig],
    default_model: &str,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<Box<dyn ModelProvider>> {
    create_routed_model_provider_with_options_and_resolver(
        config,
        primary_name,
        api_key,
        api_url,
        reliability,
        model_routes,
        default_model,
        options,
    )
    .map(|(provider, _)| provider)
}

/// The route resolver a routed provider built from these arguments carries,
/// derived from config alone.
///
/// For a caller that obtains its provider from somewhere other than
/// [`create_routed_model_provider_with_options_and_resolver`] but still needs
/// route-aware turn metadata and limits. It applies the same staged-entry
/// filter, and a successfully built routed provider keeps every materialized
/// route, so the two resolvers agree.
#[must_use]
pub fn model_route_resolver(
    primary_name: &str,
    model_routes: &[zeroclaw_config::schema::ModelRouteConfig],
    default_model: &str,
) -> Arc<router::ModelRouteResolver> {
    let routes = materialized_model_routes(model_routes)
        .map(|route| {
            (
                route.hint.clone(),
                router::Route {
                    provider_name: route.model_provider.clone(),
                    model: route.model.clone(),
                },
            )
        })
        .collect();
    Arc::new(router::ModelRouteResolver::new(
        routes,
        primary_name.to_string(),
        default_model.to_string(),
    ))
}

/// Routes whose three identity fields are all present. Config map editing
/// creates a default route entry and fills its fields through separate
/// writes; a staged entry is not yet a routing fact.
fn materialized_model_routes(
    model_routes: &[zeroclaw_config::schema::ModelRouteConfig],
) -> impl Iterator<Item = &zeroclaw_config::schema::ModelRouteConfig> {
    model_routes.iter().filter(|route| {
        !route.hint.trim().is_empty()
            && !route.model_provider.trim().is_empty()
            && !route.model.trim().is_empty()
    })
}

/// Build the routed provider together with the exact immutable route resolver
/// it uses. Agent turn metadata can therefore resolve the serving profile and
/// model without maintaining a second hint table.
pub fn create_routed_model_provider_with_options_and_resolver(
    config: &zeroclaw_config::schema::Config,
    primary_name: &str,
    api_key: Option<&str>,
    api_url: Option<&str>,
    reliability: &zeroclaw_config::schema::ReliabilityConfig,
    model_routes: &[zeroclaw_config::schema::ModelRouteConfig],
    default_model: &str,
    options: &ModelProviderRuntimeOptions,
) -> anyhow::Result<(Box<dyn ModelProvider>, Arc<router::ModelRouteResolver>)> {
    // Config map editing creates a default route entry and then fills its
    // required fields through separate writes. Such a staged entry is not yet
    // a routing fact: omit it from the materialized provider/resolver until all
    // three identity fields are present. `Config::validate` remains the
    // canonical persisted-config gate and still rejects incomplete routes.
    let materialized_routes: Vec<_> = materialized_model_routes(model_routes).collect();

    if materialized_routes.is_empty() {
        let provider = create_resilient_model_provider_from_ref_with_model_override(
            config,
            primary_name,
            api_key,
            api_url,
            reliability,
            options,
            Some(default_model),
        )?;
        let resolver = model_route_resolver(primary_name, model_routes, default_model);
        return Ok((provider, resolver));
    }

    // Collect unique model_provider names needed
    let mut needed: Vec<String> = vec![primary_name.to_string()];
    for route in &materialized_routes {
        if !needed.iter().any(|n| n == &route.model_provider) {
            needed.push(route.model_provider.clone());
        }
    }

    // Create each model_provider (with its own resilience wrapper). Each
    // entry's options come from its own typed alias block when dotted;
    // the primary inherits the caller's options (already alias-resolved
    // upstream for the owning agent).
    let mut model_providers: Vec<(String, Box<dyn ModelProvider>)> = Vec::new();
    for name in &needed {
        let is_primary = name == primary_name;
        let routed_credential = materialized_routes
            .iter()
            .find(|r| &r.model_provider == name)
            .and_then(|r| {
                r.api_key.as_ref().and_then(|raw_key| {
                    let trimmed_key = raw_key.trim();
                    (!trimmed_key.is_empty()).then_some(trimmed_key)
                })
            });
        let key = routed_credential
            .or_else(|| {
                name.split_once('.')
                    .and_then(|(family, alias)| {
                        config
                            .providers
                            .models
                            .find(family, alias)
                            .and_then(|cfg| cfg.api_key.as_deref())
                    })
                    .and_then(|raw_key| {
                        let trimmed = raw_key.trim();
                        (!trimmed.is_empty()).then_some(trimmed)
                    })
            })
            .or_else(|| is_primary.then_some(api_key).flatten());
        let url = if is_primary { api_url } else { None };
        let entry_options = if is_primary {
            options.clone()
        } else {
            options_for_provider_ref(config, name, options)
        };

        match create_resilient_model_provider_from_ref_with_model_override(
            config,
            name,
            key,
            url,
            reliability,
            &entry_options,
            is_primary.then_some(default_model),
        ) {
            Ok(model_provider) => model_providers.push((name.clone(), model_provider)),
            Err(e) => {
                anyhow::bail!("Routed model_provider `{name}` failed to initialize: {e}");
            }
        }
    }

    // Build route table
    let routes: Vec<(String, router::Route)> = materialized_routes
        .iter()
        .map(|r| {
            (
                r.hint.clone(),
                router::Route {
                    provider_name: r.model_provider.clone(),
                    model: r.model.clone(),
                },
            )
        })
        .collect();

    let router = router::RouterModelProvider::new(
        primary_name,
        model_providers,
        routes,
        default_model.to_string(),
    );
    let resolver = router.route_resolver();
    Ok((Box::new(router), resolver))
}

/// Information about a supported model model_provider for display purposes.
pub struct ModelProviderInfo {
    /// Canonical name used in config (e.g. `"openrouter"`)
    pub name: &'static str,
    /// Human-readable display name
    pub display_name: &'static str,
    /// Whether the model model_provider runs locally (no API key required)
    pub local: bool,
    /// Registry category, the grouping the CLI list and docs render by.
    pub category: ModelProviderCategory,
}

/// Grouping for a model-provider family. Replaces the section comments in the
/// registry list with data so surfaces (CLI list, docs capability table) can
/// group families without re-typing the membership. Mirrors the registry's
/// own sections exactly; locality is the separate `local` flag, not a category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelProviderCategory {
    /// First-party / flagship vendor APIs.
    Primary,
    /// OpenAI-compatible HTTP endpoints, each with its own canonical slot.
    OpenAiCompatible,
    /// Low-latency inference endpoints.
    FastInference,
    /// Model-hosting / aggregation platforms.
    ModelHosting,
    /// Chinese AI model providers.
    ChineseAi,
    /// Cloud-vendor AI endpoints.
    CloudEndpoint,
}

impl ModelProviderCategory {
    /// Stable identifier for this category, matching the Rust variant name.
    /// Surfaces address a category by this token (CLI filters, docs directives)
    /// without re-typing the variant set.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "Primary",
            Self::OpenAiCompatible => "OpenAiCompatible",
            Self::FastInference => "FastInference",
            Self::ModelHosting => "ModelHosting",
            Self::ChineseAi => "ChineseAi",
            Self::CloudEndpoint => "CloudEndpoint",
        }
    }

    /// Every category, in registry display order. Lets surfaces walk the set
    /// instead of hardcoding it.
    #[must_use]
    pub fn all() -> &'static [ModelProviderCategory] {
        &[
            Self::Primary,
            Self::OpenAiCompatible,
            Self::FastInference,
            Self::ModelHosting,
            Self::ChineseAi,
            Self::CloudEndpoint,
        ]
    }
}

/// Canonical base URL for `name`, mirroring what `create_model_provider`
/// would dial. `None` for families without a fixed default (Azure, custom,
/// multi-region, CLI shims).
#[must_use]
pub fn default_model_provider_url(name: &str) -> Option<&'static str> {
    factory::endpoint_for_family(name).and_then(factory::ProviderEndpoint::fixed_url)
}

/// Append a section of provider families under one category. DRY builder so the
/// registry lists `(name, display_name, local)` once per family and the category
/// is stamped from the section, not repeated on every entry.
fn push_family(
    out: &mut Vec<ModelProviderInfo>,
    category: ModelProviderCategory,
    families: &[(&'static str, &'static str, bool)],
) {
    out.extend(
        families
            .iter()
            .map(|&(name, display_name, local)| ModelProviderInfo {
                name,
                display_name,
                local,
                category,
            }),
    );
}

/// Provider-specific runtime recommendations. This is deliberately separate
/// from `local`: credential-free CLI shims can call cloud models, and local
/// providers without native tool support must retain text-fallback prompting.
#[must_use]
pub fn recommended_runtime_profile(name: &str) -> Option<&'static str> {
    match name {
        "lmstudio" | "llamacpp" | "sglang" | "vllm" | "osaurus" => {
            Some(zeroclaw_config::presets::LOCAL_SMALL_RUNTIME_PRESET_NAME)
        }
        _ => None,
    }
}

/// Return the list of all known model_providers for display in `zeroclaw model_providers list`.
///
/// This is intentionally separate from the factory match in `create_model_provider`
/// (display concern vs. construction concern).
///
/// This handwritten list and the `for_each_model_provider_slot!` macro in
/// `zeroclaw-config` are a dual-maintenance surface: the macro carries the
/// canonical slot set, this list adds display-only fields (`display_name`,
/// `local`). The `listed_model_providers_match_canonical_slots` test enforces
/// that the two cover exactly the same slots, except
/// [`RETIRED_MODEL_PROVIDER_SLOTS`], so a provider added to the macro without a
/// display entry here (or vice versa) fails `cargo test`.
pub fn list_model_providers() -> Vec<ModelProviderInfo> {
    let mut out: Vec<ModelProviderInfo> = Vec::new();
    push_family(
        &mut out,
        ModelProviderCategory::Primary,
        &[
            ("openrouter", "OpenRouter", false),
            ("anthropic", "Anthropic", false),
            ("openai", "OpenAI", false),
            ("telnyx", "Telnyx", false),
            ("azure", "Azure OpenAI", false),
            ("ollama", "Ollama", true),
            ("hailo_ollama", "Hailo-Ollama", true),
            ("gemini", "Google Gemini", false),
        ],
    );
    push_family(
        &mut out,
        ModelProviderCategory::OpenAiCompatible,
        &[
            ("venice", "Venice", false),
            ("nearai", "NEAR AI Cloud", false),
            ("vercel", "Vercel AI Gateway", false),
            ("cloudflare", "Cloudflare AI", false),
            ("atlascloud", "Atlas Cloud", false),
            ("opper", "Opper", false),
            ("standardcompute", "Standard Compute", false),
            ("cheaperinference", "Cheaper Inference", false),
            ("trustedrouter", "TrustedRouter", false),
            ("bf16", "bf16.ai", false),
            ("lowrefusal", "LowRefusal", false),
            ("hopscotch", "Hopscotch", false),
            ("obscurify", "Obscurify.ai", false),
            ("aimlapi", "AI/ML API", false),
            ("inference_net", "Inference.net", false),
            ("sidehop", "Sidehop", false),
            ("martllm", "MartLLM", false),
            ("atmorouter", "AtmoRouter", false),
            ("aigrow", "AIGROW", false),
            ("commentllm", "CommentLLM", false),
            ("droprouter", "DropRouter", false),
            ("gutsverse", "Guts Verse", false),
            ("anubisrouter", "Anubis Router", false),
            ("synap402", "Synap", false),
            ("oaklm", "OakLM", false),
            ("gmicloud", "GMI Cloud", false),
            ("aiapi_network", "AI API (aiapi.network)", false),
            ("moonshot", "Moonshot", false),
            ("synthetic", "Synthetic", false),
            ("opencode", "OpenCode", false),
            ("zai", "Z.AI", false),
            ("glm", "GLM (Zhipu)", false),
            ("minimax", "MiniMax", false),
            ("bedrock", "Amazon Bedrock", false),
            ("qianfan", "Qianfan (Baidu)", false),
            ("doubao", "Doubao (Volcengine)", false),
            ("qwen", "Qwen (DashScope / Qwen Code OAuth)", false),
            ("groq", "Groq", false),
            ("mistral", "Mistral", false),
            ("xai", "xAI (Grok)", false),
            ("crusoe", "Crusoe Managed Inference", false),
            ("deepseek", "DeepSeek", false),
            ("together", "Together AI", false),
            ("fireworks", "Fireworks AI", false),
            ("novita", "Novita AI", false),
            ("perplexity", "Perplexity", false),
            ("cohere", "Cohere", false),
            ("copilot", "GitHub Copilot", false),
            ("grok_cli", "Grok Build CLI", true),
            ("antigravity_cli", "Antigravity CLI", true),
            ("kilocli", "KiloCLI", true),
            ("kilo", "Kilo", false),
            ("zerorouter", "ZeroRouter", false),
            ("llmtr", "LLMTR", false),
            ("lmstudio", "LM Studio", true),
            ("llamacpp", "llama.cpp server", true),
            ("sglang", "SGLang", true),
            ("vllm", "vLLM", true),
            ("osaurus", "Osaurus", true),
            ("nvidia", "NVIDIA NIM", false),
            ("siliconflow", "SiliconFlow", false),
            ("aihubmix", "AiHubMix", false),
            ("litellm", "LiteLLM", false),
            ("atomic_chat", "Atomic Chat", true),
            ("astrai", "Astrai", false),
            ("deepmyst", "DeepMyst", false),
            ("manifest", "Manifest", false),
            ("morph", "Morph (Fast Apply)", false),
            ("github_models", "GitHub Models", false),
            ("upstage", "Upstage Solar", false),
            ("featherless", "Featherless AI", false),
            ("arcee", "Arcee AI", false),
            ("lambda_ai", "Lambda AI", false),
            ("inception", "Inception Labs (Mercury)", false),
            ("custom", "Custom (OpenAI-compatible)", false),
        ],
    );
    push_family(
        &mut out,
        ModelProviderCategory::FastInference,
        &[
            ("cerebras", "Cerebras", false),
            ("sambanova", "SambaNova", false),
            ("hyperbolic", "Hyperbolic", false),
        ],
    );
    push_family(
        &mut out,
        ModelProviderCategory::ModelHosting,
        &[
            ("deepinfra", "DeepInfra", false),
            ("huggingface", "Hugging Face", false),
            ("ai21", "AI21 Labs", false),
            ("reka", "Reka", false),
            ("baseten", "Baseten", false),
            ("nscale", "Nscale", false),
            ("anyscale", "Anyscale", false),
            ("nebius", "Nebius Token Factory", false),
            ("friendli", "Friendli AI", false),
            ("lepton", "Lepton AI", false),
        ],
    );
    push_family(
        &mut out,
        ModelProviderCategory::ChineseAi,
        &[
            ("stepfun", "Stepfun", false),
            ("baichuan", "Baichuan", false),
            ("yi", "01.AI (Yi)", false),
            ("hunyuan", "Tencent Hunyuan", false),
        ],
    );
    push_family(
        &mut out,
        ModelProviderCategory::CloudEndpoint,
        &[
            ("ovh", "OVHcloud AI Endpoints", false),
            ("avian", "Avian", false),
        ],
    );
    debug_assert_eq!(
        out.iter()
            .map(|p| p.name)
            .collect::<std::collections::BTreeSet<_>>(),
        canonical_model_provider_slots()
            .into_iter()
            .filter(|slot| !RETIRED_MODEL_PROVIDER_SLOTS.contains(slot))
            .collect::<std::collections::BTreeSet<_>>(),
        "list_model_providers() drifted from for_each_model_provider_slot!: \
         every canonical slot needs exactly one display entry and vice versa"
    );
    out
}

/// Config slots kept only so existing configs parse and fail validation with
/// a migration message. They are not offered in provider listings and their
/// factories always refuse.
pub const RETIRED_MODEL_PROVIDER_SLOTS: &[&str] = &["gemini_cli"];

#[must_use]
pub fn canonical_model_provider_slots() -> Vec<&'static str> {
    macro_rules! collect_slot_names {
        ($(($field:ident, $type_str:literal, $cfg_ty:ty)),+ $(,)?) => {
            vec![$($type_str),+]
        };
    }
    zeroclaw_config::for_each_model_provider_slot!(collect_slot_names)
}

#[cfg(test)]
pub mod test_util {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Process-wide lock for tests that mutate environment variables.
    pub fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .expect("env lock poisoned")
    }

    /// RAII guard that sets or unsets an env var and restores the original
    /// value on drop. Always acquire [`env_lock`] before creating guards.
    pub struct EnvGuard {
        key: String,
        original: Option<String>,
    }

    impl EnvGuard {
        pub fn set(key: &str, value: Option<&str>) -> Self {
            let original = std::env::var(key).ok();
            match value {
                // SAFETY: test-only, single-threaded test runner.
                Some(v) => unsafe { std::env::set_var(key, v) },
                // SAFETY: test-only, single-threaded test runner.
                None => unsafe { std::env::remove_var(key) },
            }
            Self {
                key: key.to_string(),
                original,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(original) = self.original.as_deref() {
                // SAFETY: test-only, single-threaded test runner.
                unsafe { std::env::set_var(&self.key, original) };
            } else {
                // SAFETY: test-only, single-threaded test runner.
                unsafe { std::env::remove_var(&self.key) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::{EnvGuard, env_lock};
    use super::*;

    #[test]
    fn openai_reasoning_models_are_recognised() {
        for model in ["o1", "o3-mini", "openai/o4-mini", "gpt-5", "gpt-5.1-codex"] {
            assert!(is_openai_reasoning_model(model), "{model}");
        }
        for model in [
            "gpt-4o",
            "gpt-5-chat-latest",
            "gpt-5.1-chat-latest",
            "llama-3",
        ] {
            assert!(!is_openai_reasoning_model(model), "{model}");
        }
    }

    #[test]
    fn turn_reasoning_effort_is_fitted_to_the_model() {
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5", "minimal"),
            "minimal"
        );
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5-mini", "minimal"),
            "minimal"
        );
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5-codex", "minimal"),
            "low"
        );
        assert_eq!(turn_reasoning_effort_for_model("gpt-5.1", "minimal"), "low");
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex", "minimal"),
            "low"
        );
        assert_eq!(turn_reasoning_effort_for_model("o3", "minimal"), "low");

        assert_eq!(turn_reasoning_effort_for_model("gpt-5.2", "xhigh"), "xhigh");
        assert_eq!(
            turn_reasoning_effort_for_model("openai/gpt-5.10", "xhigh"),
            "xhigh"
        );
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex-max", "xhigh"),
            "xhigh"
        );
        assert_eq!(turn_reasoning_effort_for_model("gpt-5.1", "xhigh"), "high");
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex", "xhigh"),
            "high"
        );
        assert_eq!(turn_reasoning_effort_for_model("gpt-5", "xhigh"), "high");
        assert_eq!(turn_reasoning_effort_for_model("o4-mini", "xhigh"), "high");

        assert_eq!(
            turn_reasoning_effort_for_model("o4-mini", "medium"),
            "medium"
        );

        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex-mini", "minimal"),
            "medium"
        );
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex-mini", "low"),
            "medium"
        );
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex-mini", "medium"),
            "medium"
        );
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex-mini", "high"),
            "high"
        );
        assert_eq!(
            turn_reasoning_effort_for_model("gpt-5.1-codex-mini", "xhigh"),
            "high"
        );

        for effort in ["minimal", "low", "medium", "high", "xhigh"] {
            assert_eq!(turn_reasoning_effort_for_model("gpt-5-pro", effort), "high");
            assert_eq!(
                turn_reasoning_effort_for_model("openai/gpt-5-pro-2025-10-06", effort),
                "high"
            );
        }

        for model in [
            "gpt-5.2-pro",
            "openai/gpt-5.4-pro-2026-03-05",
            "gpt-5.5-pro",
        ] {
            for (effort, fitted) in [
                ("minimal", "medium"),
                ("low", "medium"),
                ("medium", "medium"),
                ("high", "high"),
                ("xhigh", "xhigh"),
            ] {
                assert_eq!(
                    turn_reasoning_effort_for_model(model, effort),
                    fitted,
                    "{model} {effort}"
                );
            }
        }
    }

    #[test]
    fn runtime_recommendations_distinguish_local_backends_from_cli_shims() {
        let providers = list_model_providers();
        let recommendation = |name| {
            providers
                .iter()
                .find(|provider| provider.name == name)
                .and_then(|provider| recommended_runtime_profile(provider.name))
        };

        assert_eq!(
            recommendation("lmstudio"),
            Some(zeroclaw_config::presets::LOCAL_SMALL_RUNTIME_PRESET_NAME),
        );
        assert_eq!(recommendation("ollama"), None);
        assert_eq!(recommendation("atomic_chat"), None);
        assert_eq!(recommendation("gemini_cli"), None);
        assert_eq!(recommendation("kilocli"), None);
        assert_eq!(recommendation("anthropic"), None);
    }

    #[test]
    fn recommended_runtime_profiles_require_native_tool_support() {
        for provider in list_model_providers()
            .into_iter()
            .filter(|provider| recommended_runtime_profile(provider.name).is_some())
        {
            let instance = create_model_provider(provider.name, None).unwrap_or_else(|error| {
                panic!(
                    "recommended local provider {} should construct without credentials: {error}",
                    provider.name,
                )
            });
            assert!(
                instance.supports_native_tools(),
                "provider {} must not receive strict local_small defaults without native tools",
                provider.name,
            );
        }
    }

    // Compile-time proof that both reqwest TLS-root features are enabled.
    // `tls_built_in_webpki_certs` is gated on `rustls-tls-webpki-roots-no-provider`;
    // `tls_built_in_native_certs` is gated on `rustls-tls-native-roots-no-provider`.
    // If either feature were dropped, this test would fail to compile.
    #[test]
    fn provider_http_client_trusts_both_webpki_and_native_roots() {
        let _client = reqwest::Client::builder()
            .tls_built_in_webpki_certs(true)
            .tls_built_in_native_certs(true)
            .build()
            .expect("client builder should succeed with both root sets enabled");
    }

    #[test]
    fn resolve_provider_credential_returns_trimmed_override() {
        let resolved = resolve_model_provider_credential("openrouter", Some("  explicit-key  "));
        assert_eq!(resolved, Some("explicit-key".to_string()));
    }

    #[test]
    fn resolve_provider_credential_filters_empty_override() {
        assert!(resolve_model_provider_credential("openrouter", Some("   ")).is_none());
        assert!(resolve_model_provider_credential("openrouter", None).is_none());
    }

    #[test]
    fn resolve_atlascloud_credential_stays_on_typed_alias_boundary() {
        let _env_lock = env_lock();
        let _guard = EnvGuard::set("ATLASCLOUD_API_KEY", Some("  atlas-env-key  "));
        assert!(resolve_model_provider_credential("atlascloud", None).is_none());
        assert_eq!(
            resolve_model_provider_credential("atlascloud", Some("  explicit-key  ")).as_deref(),
            Some("explicit-key")
        );
        assert!(resolve_model_provider_credential("openrouter", None).is_none());
    }

    #[test]
    fn atlascloud_uses_canonical_provider_id_only() {
        assert_eq!(
            canonicalize_v2_model_provider_name("atlascloud"),
            "atlascloud"
        );
        for alias in ["atlas", "atlas-cloud", "atlas_cloud"] {
            assert_eq!(canonicalize_v2_model_provider_name(alias), alias);
        }
    }

    #[test]
    fn atlascloud_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let atlascloud = providers
            .iter()
            .find(|provider| provider.name == "atlascloud")
            .expect("Atlas Cloud provider should be listed");
        assert_eq!(atlascloud.display_name, "Atlas Cloud");
        assert!(
            create_model_provider("atlascloud", Some("provider-test-credential")).is_ok(),
            "Atlas Cloud should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn resolve_opper_credential_stays_on_typed_alias_boundary() {
        let _env_lock = env_lock();
        let _guard = EnvGuard::set("OPPER_API_KEY", Some("  opper-env-key  "));
        assert!(resolve_model_provider_credential("opper", None).is_none());
        assert_eq!(
            resolve_model_provider_credential("opper", Some("  explicit-key  ")).as_deref(),
            Some("explicit-key")
        );
        assert!(resolve_model_provider_credential("openrouter", None).is_none());
    }

    #[test]
    fn opper_uses_canonical_provider_id_only() {
        assert_eq!(canonicalize_v2_model_provider_name("opper"), "opper");
        for alias in ["opper-ai", "opper_ai", "opperai"] {
            assert_eq!(canonicalize_v2_model_provider_name(alias), alias);
        }
    }

    #[test]
    fn opper_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let opper = providers
            .iter()
            .find(|provider| provider.name == "opper")
            .expect("Opper provider should be listed");
        assert_eq!(opper.display_name, "Opper");
        assert!(
            create_model_provider("opper", Some("provider-test-credential")).is_ok(),
            "Opper should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn standardcompute_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let standardcompute = providers
            .iter()
            .find(|provider| provider.name == "standardcompute")
            .expect("Standard Compute provider should be listed");
        assert_eq!(standardcompute.display_name, "Standard Compute");
        assert_eq!(
            canonicalize_v2_model_provider_name("standardcompute"),
            "standardcompute"
        );
        assert!(
            create_model_provider("standardcompute", Some("provider-test-credential")).is_ok(),
            "Standard Compute should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn resolve_bf16_credential_stays_on_typed_alias_boundary() {
        let _env_lock = env_lock();
        let _guard = EnvGuard::set("BF16_API_KEY", Some("  bf16-env-key  "));
        assert!(resolve_model_provider_credential("bf16", None).is_none());
        assert_eq!(
            resolve_model_provider_credential("bf16", Some("  sk-bf16-v1-explicit  ")).as_deref(),
            Some("sk-bf16-v1-explicit")
        );
    }

    #[test]
    fn bf16_uses_canonical_provider_id_only() {
        assert_eq!(canonicalize_v2_model_provider_name("bf16"), "bf16");
        for alias in ["bf16.ai", "bf16-ai", "bf16_ai"] {
            assert_eq!(canonicalize_v2_model_provider_name(alias), alias);
        }
    }

    #[test]
    fn resolve_aimlapi_credential_stays_on_typed_alias_boundary() {
        let _env_lock = env_lock();
        let _guard = EnvGuard::set("AIMLAPI_API_KEY", Some("  aimlapi-env-key  "));
        assert!(resolve_model_provider_credential("aimlapi", None).is_none());
        assert_eq!(
            resolve_model_provider_credential("aimlapi", Some("  explicit-key  ")).as_deref(),
            Some("explicit-key")
        );
    }

    #[test]
    fn aimlapi_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let aimlapi = providers
            .iter()
            .find(|provider| provider.name == "aimlapi")
            .expect("AI/ML API provider should be listed");
        assert_eq!(aimlapi.display_name, "AI/ML API");
        assert!(!aimlapi.local);
        assert!(
            create_model_provider("aimlapi", Some("provider-test-credential")).is_ok(),
            "AI/ML API should construct through the OpenAI-compatible family factory"
        );
    }

    /// The AI/ML API key rides in `Authorization: Bearer` to the configured
    /// endpoint only. A redirect to another origin must arrive without it.
    #[tokio::test]
    async fn aimlapi_bearer_key_is_not_forwarded_across_a_redirect() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let foreign = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }]
            })))
            .mount(&foreign)
            .await;

        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(307).insert_header(
                "Location",
                format!("{}/v1/chat/completions", foreign.uri()).as_str(),
            ))
            .mount(&origin)
            .await;

        let provider = create_model_provider_with_url(
            "aimlapi",
            Some("aimlapi-redirect-test-key"),
            Some(&format!("{}/v1", origin.uri())),
        )
        .expect("AI/ML API provider builds with an explicit endpoint");
        let _ = provider
            .simple_chat("hi", "openai/gpt-5.6-luna", None)
            .await;

        let origin_requests = origin.received_requests().await.unwrap();
        assert!(
            origin_requests.iter().any(|request| {
                request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer aimlapi-redirect-test-key")
            }),
            "the configured AI/ML API endpoint should receive the bearer key"
        );
        let foreign_requests = foreign.received_requests().await.unwrap();
        assert!(
            !foreign_requests.is_empty(),
            "the redirect should have been followed to the foreign origin"
        );
        for request in foreign_requests {
            assert!(
                request.headers.get("authorization").is_none(),
                "the AI/ML API key must not follow a redirect to another origin"
            );
        }
    }

    #[test]
    fn bf16_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let bf16 = providers
            .iter()
            .find(|provider| provider.name == "bf16")
            .expect("bf16.ai provider should be listed");
        assert_eq!(bf16.display_name, "bf16.ai");
        assert!(
            create_model_provider("bf16", Some("sk-bf16-v1-test")).is_ok(),
            "bf16.ai should construct through the OpenAI-compatible family factory"
        );
    }

    #[tokio::test]
    async fn hopscotch_provider_lists_models_and_chats_with_alias_credentials() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const MODEL: &str = "z-ai/glm-5.3";
        assert!(list_model_providers().iter().any(|provider| {
            provider.name == "hopscotch" && provider.display_name == "Hopscotch"
        }));
        assert_eq!(
            default_model_provider_url("hopscotch"),
            Some("https://api.hopscotchlabs.ai/v1")
        );

        let server = MockServer::start().await;
        let base_url = format!("{}/v1", server.uri());
        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.hopscotch.default]
uri = "{base_url}"
api_key = "provider-test-credential"
model = "{MODEL}"
"#
        ))
        .unwrap();
        assert_eq!(
            config.providers.models.hopscotch["default"]
                .base
                .model
                .as_deref(),
            Some(MODEL)
        );

        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": MODEL}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Summary ready."},
                    "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let configured = create_model_provider_from_ref_with_model(&config, "hopscotch.default")
            .expect("Hopscotch should construct from its typed alias");
        assert_eq!(configured.model.as_deref(), Some(MODEL));
        assert_eq!(
            configured.provider.list_models().await.unwrap(),
            vec![MODEL.to_owned()]
        );
        assert_eq!(
            configured
                .provider
                .simple_chat("Summarize a test report.", MODEL, None)
                .await
                .unwrap(),
            "Summary ready."
        );
    }

    #[tokio::test]
    async fn lowrefusal_native_provider_lists_models_and_uses_alias_credentials() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const MODEL: &str = "lowrefusal/deepseek-v4.1-flash";
        assert!(list_model_providers().iter().any(|provider| {
            provider.name == "lowrefusal" && provider.display_name == "LowRefusal"
        }));
        assert_eq!(
            default_model_provider_url("lowrefusal"),
            Some("https://lowrefusal.com/v1")
        );

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": MODEL}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let base_url = format!("{}/v1", server.uri());
        let public = create_model_provider_with_url("lowrefusal", None, Some(&base_url))
            .expect("LowRefusal public model discovery must work without a key");
        assert_eq!(public.list_models().await.unwrap(), vec![MODEL.to_owned()]);

        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.lowrefusal.default]
uri = "{base_url}"
api_key = "provider-test-credential"
model = "{MODEL}"
"#
        ))
        .unwrap();
        assert_eq!(
            config.providers.models.lowrefusal["default"]
                .base
                .model
                .as_deref(),
            Some(MODEL)
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Summary ready."},
                    "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let configured = create_model_provider_from_ref_with_model(&config, "lowrefusal.default")
            .expect("LowRefusal should construct from its typed alias");
        assert_eq!(configured.model.as_deref(), Some(MODEL));
        assert_eq!(
            configured
                .provider
                .simple_chat("Summarize a test report.", MODEL, None)
                .await
                .unwrap(),
            "Summary ready."
        );
    }

    #[test]
    fn obscurify_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let obscurify = providers
            .iter()
            .find(|provider| provider.name == "obscurify")
            .expect("Obscurify.ai provider should be listed");
        assert_eq!(obscurify.display_name, "Obscurify.ai");
        assert_eq!(
            canonicalize_v2_model_provider_name("obscurify"),
            "obscurify"
        );
        assert!(
            create_model_provider("obscurify", Some("provider-test-credential")).is_ok(),
            "Obscurify.ai should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn inference_net_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let inference_net = providers
            .iter()
            .find(|provider| provider.name == "inference_net")
            .expect("Inference.net provider should be listed");
        assert_eq!(inference_net.display_name, "Inference.net");
        assert_eq!(
            canonicalize_v2_model_provider_name("inference_net"),
            "inference_net"
        );
        assert!(
            create_model_provider("inference_net", Some("provider-test-credential")).is_ok(),
            "Inference.net should construct through the OpenAI-compatible family factory"
        );
    }

    #[tokio::test]
    async fn anubisrouter_provider_lists_models_and_chats_with_alias_credentials() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const MODEL: &str = "deepseek/deepseek-v4.1-flash";
        assert!(list_model_providers().iter().any(|provider| {
            provider.name == "anubisrouter" && provider.display_name == "Anubis Router"
        }));
        assert_eq!(
            default_model_provider_url("anubisrouter"),
            Some("https://api.anubisrouter.com/v1")
        );

        let server = MockServer::start().await;
        let base_url = format!("{}/v1", server.uri());
        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.anubisrouter.default]
uri = "{base_url}"
api_key = "provider-test-credential"
model = "{MODEL}"
"#
        ))
        .unwrap();
        assert_eq!(
            config.providers.models.anubisrouter["default"]
                .base
                .model
                .as_deref(),
            Some(MODEL)
        );

        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": MODEL}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Summary ready."},
                    "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let configured = create_model_provider_from_ref_with_model(&config, "anubisrouter.default")
            .expect("Anubis Router should construct from its typed alias");
        assert_eq!(configured.model.as_deref(), Some(MODEL));
        assert_eq!(
            configured.provider.list_models().await.unwrap(),
            vec![MODEL.to_owned()]
        );
        assert_eq!(
            configured
                .provider
                .simple_chat("Summarize a test report.", MODEL, None)
                .await
                .unwrap(),
            "Summary ready."
        );
    }

    #[test]
    fn oaklm_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let oaklm = providers
            .iter()
            .find(|provider| provider.name == "oaklm")
            .expect("OakLM provider should be listed");
        assert_eq!(oaklm.display_name, "OakLM");
        assert_eq!(canonicalize_v2_model_provider_name("oaklm"), "oaklm");
        assert_eq!(
            default_model_provider_url("oaklm"),
            Some("https://api.oaklm.com/v1")
        );
        assert!(
            create_model_provider("oaklm", Some("provider-test-credential")).is_ok(),
            "OakLM should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn synap402_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let synap = providers
            .iter()
            .find(|provider| provider.name == "synap402")
            .expect("Synap provider should be listed");
        assert_eq!(synap.display_name, "Synap");
        assert_eq!(canonicalize_v2_model_provider_name("synap402"), "synap402");
        assert!(
            create_model_provider("synap402", Some("provider-test-credential")).is_ok(),
            "Synap should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn atmorouter_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let atmorouter = providers
            .iter()
            .find(|provider| provider.name == "atmorouter")
            .expect("AtmoRouter provider should be listed");
        assert_eq!(atmorouter.display_name, "AtmoRouter");
        assert_eq!(
            canonicalize_v2_model_provider_name("atmorouter"),
            "atmorouter"
        );
        assert!(
            create_model_provider("atmorouter", Some("provider-test-credential")).is_ok(),
            "AtmoRouter should construct through the OpenAI-compatible family factory"
        );
    }

    #[tokio::test]
    async fn commentllm_provider_lists_models_without_a_key_and_sends_the_configured_one() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const MODEL: &str = "comment-deepseek-v4.1-flash";
        assert!(list_model_providers().iter().any(|provider| {
            provider.name == "commentllm" && provider.display_name == "CommentLLM"
        }));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": MODEL}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Summary ready."},
                    "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let base_url = format!("{}/v1", server.uri());
        let keyless = create_model_provider_with_url("commentllm", None, Some(&base_url))
            .expect("listing CommentLLM models must work without a key");
        assert_eq!(keyless.list_models().await.unwrap(), vec![MODEL.to_owned()]);

        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.commentllm.default]
uri = "{base_url}"
api_key = "provider-test-credential"
model = "{MODEL}"
"#
        ))
        .unwrap();
        let configured = create_model_provider_from_ref_with_model(&config, "commentllm.default")
            .expect("CommentLLM should construct from its configured alias");
        assert_eq!(configured.model.as_deref(), Some(MODEL));
        assert_eq!(
            configured
                .provider
                .simple_chat("Summarize a test report.", MODEL, None)
                .await
                .unwrap(),
            "Summary ready."
        );
    }

    #[tokio::test]
    async fn droprouter_provider_lists_models_without_a_key_and_sends_the_configured_one() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const MODEL: &str = "deepseek-v4.1-flash";
        assert!(list_model_providers().iter().any(|provider| {
            provider.name == "droprouter" && provider.display_name == "DropRouter"
        }));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": MODEL}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Summary ready."},
                    "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let base_url = format!("{}/v1", server.uri());
        let keyless = create_model_provider_with_url("droprouter", None, Some(&base_url))
            .expect("listing DropRouter models must work without a key");
        assert_eq!(keyless.list_models().await.unwrap(), vec![MODEL.to_owned()]);

        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.droprouter.default]
uri = "{base_url}"
api_key = "provider-test-credential"
model = "{MODEL}"
"#
        ))
        .unwrap();
        let configured = create_model_provider_from_ref_with_model(&config, "droprouter.default")
            .expect("DropRouter should construct from its configured alias");
        assert_eq!(configured.model.as_deref(), Some(MODEL));
        assert_eq!(
            configured
                .provider
                .simple_chat("Summarize a test report.", MODEL, None)
                .await
                .unwrap(),
            "Summary ready."
        );
    }

    #[tokio::test]
    async fn gutsverse_provider_lists_models_without_a_key_and_sends_the_configured_one() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const MODEL: &str = "deepseek-v4.1-flash";
        assert!(list_model_providers().iter().any(|provider| {
            provider.name == "gutsverse" && provider.display_name == "Guts Verse"
        }));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": MODEL}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Summary ready."},
                    "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let base_url = format!("{}/v1", server.uri());
        let keyless = create_model_provider_with_url("gutsverse", None, Some(&base_url))
            .expect("listing Guts Verse models must work without a key");
        assert_eq!(keyless.list_models().await.unwrap(), vec![MODEL.to_owned()]);

        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.gutsverse.default]
uri = "{base_url}"
api_key = "provider-test-credential"
model = "{MODEL}"
"#
        ))
        .unwrap();
        let configured = create_model_provider_from_ref_with_model(&config, "gutsverse.default")
            .expect("Guts Verse should construct from its configured alias");
        assert_eq!(configured.model.as_deref(), Some(MODEL));
        assert_eq!(
            configured
                .provider
                .simple_chat("Summarize a test report.", MODEL, None)
                .await
                .unwrap(),
            "Summary ready."
        );
    }

    #[test]
    fn aigrow_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let aigrow = providers
            .iter()
            .find(|provider| provider.name == "aigrow")
            .expect("AIGROW provider should be listed");
        assert_eq!(aigrow.display_name, "AIGROW");
        assert_eq!(canonicalize_v2_model_provider_name("aigrow"), "aigrow");
        assert!(
            create_model_provider("aigrow", Some("provider-test-credential")).is_ok(),
            "AIGROW should construct through the OpenAI-compatible family factory"
        );
    }

    #[tokio::test]
    async fn aiapi_network_provider_sends_the_configured_key_to_models_and_chat() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const MODEL: &str = "deepseek-v4.1-flash";
        assert!(list_model_providers().iter().any(|provider| {
            provider.name == "aiapi_network" && provider.display_name == "AI API (aiapi.network)"
        }));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": MODEL}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Summary ready."},
                    "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.aiapi_network.default]
uri = "{}/v1"
api_key = "provider-test-credential"
model = "{MODEL}"
"#,
            server.uri()
        ))
        .unwrap();
        let configured =
            create_model_provider_from_ref_with_model(&config, "aiapi_network.default")
                .expect("AI API should construct from its configured alias");
        assert_eq!(configured.model.as_deref(), Some(MODEL));
        assert_eq!(
            configured.provider.list_models().await.unwrap(),
            vec![MODEL.to_owned()]
        );
        assert_eq!(
            configured
                .provider
                .simple_chat("Summarize a test report.", MODEL, None)
                .await
                .unwrap(),
            "Summary ready."
        );
    }

    #[test]
    fn gmicloud_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let gmicloud = providers
            .iter()
            .find(|provider| provider.name == "gmicloud")
            .expect("GMI Cloud provider should be listed");
        assert_eq!(gmicloud.display_name, "GMI Cloud");
        assert_eq!(canonicalize_v2_model_provider_name("gmicloud"), "gmicloud");
        assert!(
            create_model_provider("gmicloud", Some("provider-test-credential")).is_ok(),
            "GMI Cloud should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn sidehop_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let sidehop = providers
            .iter()
            .find(|provider| provider.name == "sidehop")
            .expect("Sidehop provider should be listed");
        assert_eq!(sidehop.display_name, "Sidehop");
        assert_eq!(canonicalize_v2_model_provider_name("sidehop"), "sidehop");
        assert!(
            create_model_provider("sidehop", Some("provider-test-credential")).is_ok(),
            "Sidehop should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn martllm_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let martllm = providers
            .iter()
            .find(|provider| provider.name == "martllm")
            .expect("MartLLM provider should be listed");
        assert_eq!(martllm.display_name, "MartLLM");
        assert_eq!(canonicalize_v2_model_provider_name("martllm"), "martllm");
        assert!(
            create_model_provider("martllm", Some("provider-test-credential")).is_ok(),
            "MartLLM should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn resolve_cheaperinference_credential_stays_on_typed_alias_boundary() {
        let _env_lock = env_lock();
        let _guard = EnvGuard::set("CHEAPER_INFERENCE_API_KEY", Some("  cheaper-env-key  "));
        assert!(resolve_model_provider_credential("cheaperinference", None).is_none());
        assert_eq!(
            resolve_model_provider_credential("cheaperinference", Some("  explicit-key  "))
                .as_deref(),
            Some("explicit-key")
        );
    }

    #[test]
    fn cheaperinference_uses_canonical_provider_id_only() {
        assert_eq!(
            canonicalize_v2_model_provider_name("cheaperinference"),
            "cheaperinference"
        );
        for alias in ["cheaper-inference", "cheaper_inference"] {
            assert_eq!(canonicalize_v2_model_provider_name(alias), alias);
        }
    }

    #[test]
    fn cheaperinference_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let cheaperinference = providers
            .iter()
            .find(|provider| provider.name == "cheaperinference")
            .expect("Cheaper Inference provider should be listed");
        assert_eq!(cheaperinference.display_name, "Cheaper Inference");
        assert!(
            create_model_provider("cheaperinference", Some("provider-test-credential")).is_ok(),
            "Cheaper Inference should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn resolve_trustedrouter_credential_stays_on_typed_alias_boundary() {
        let _env_lock = env_lock();
        let _guard = EnvGuard::set("TRUSTEDROUTER_API_KEY", Some("  trustedrouter-env-key  "));
        assert!(resolve_model_provider_credential("trustedrouter", None).is_none());
        assert_eq!(
            resolve_model_provider_credential("trustedrouter", Some("  explicit-key  ")).as_deref(),
            Some("explicit-key")
        );
    }

    #[test]
    fn trustedrouter_uses_canonical_provider_id_only() {
        assert_eq!(
            canonicalize_v2_model_provider_name("trustedrouter"),
            "trustedrouter"
        );
        for alias in ["trusted-router", "trusted_router"] {
            assert_eq!(canonicalize_v2_model_provider_name(alias), alias);
        }
    }

    #[test]
    fn trustedrouter_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let trustedrouter = providers
            .iter()
            .find(|provider| provider.name == "trustedrouter")
            .expect("TrustedRouter provider should be listed");
        assert_eq!(trustedrouter.display_name, "TrustedRouter");
        assert!(
            create_model_provider("trustedrouter", Some("provider-test-credential")).is_ok(),
            "TrustedRouter should construct through the OpenAI-compatible family factory"
        );
    }

    #[test]
    fn resolve_llmtr_credential_ignores_llmtr_api_key_env() {
        let _env_lock = env_lock();
        let _guard = EnvGuard::set("LLMTR_API_KEY", Some("llmtr-env-key"));
        assert!(resolve_model_provider_credential("llmtr", None).is_none());
        assert_eq!(
            resolve_model_provider_credential("llmtr", Some("  explicit-key  ")).as_deref(),
            Some("explicit-key")
        );
    }

    #[test]
    fn llmtr_uses_canonical_provider_id_only() {
        assert_eq!(canonicalize_v2_model_provider_name("llmtr"), "llmtr");
        for alias in ["llmtr-cloud", "llmtr_com", "LLMTR"] {
            assert_eq!(canonicalize_v2_model_provider_name(alias), alias);
            assert!(
                create_model_provider(alias, Some("provider-test-credential")).is_err(),
                "{alias} must not select the llmtr family"
            );
        }
    }

    #[test]
    fn llmtr_provider_is_listed_and_constructible() {
        let providers = list_model_providers();
        let llmtr = providers
            .iter()
            .find(|provider| provider.name == "llmtr")
            .expect("LLMTR provider should be listed");
        assert_eq!(llmtr.display_name, "LLMTR");
        assert!(!llmtr.local);
        let provider = create_model_provider("llmtr", Some("provider-test-credential"))
            .expect("LLMTR should construct through the OpenAI-compatible family factory");
        assert_eq!(
            provider.default_base_url(),
            Some(zeroclaw_config::schema::LLMTR_DEFAULT_URL)
        );
        assert_eq!(provider.default_wire_api(), "chat_completions");
    }

    #[test]
    fn resolve_qwen_oauth_context_prefers_explicit_override() {
        let _env_lock = env_lock();
        let context = resolve_qwen_oauth_context(Some("  explicit-qwen-token  "));
        assert_eq!(context.credential.as_deref(), Some("explicit-qwen-token"));
        assert!(context.base_url.is_none());
    }

    #[test]
    fn resolve_qwen_oauth_context_reads_cached_credentials_file() {
        let _env_lock = env_lock();
        let fake_home = tempfile::tempdir().unwrap();
        let creds_dir = fake_home.path().join(".qwen");
        std::fs::create_dir_all(&creds_dir).unwrap();
        let creds_path = creds_dir.join("oauth_creds.json");
        std::fs::write(
            &creds_path,
            r#"{"access_token":"cached-token","refresh_token":"cached-refresh","resource_url":"https://resource.example.com","expiry_date":4102444800000}"#,
        )
        .unwrap();

        let _home_guard = EnvGuard::set(
            "HOME",
            Some(fake_home.path().to_str().expect("UTF-8 test path")),
        );

        let context = resolve_qwen_oauth_context(Some(QWEN_OAUTH_PLACEHOLDER));

        assert_eq!(context.credential.as_deref(), Some("cached-token"));
        assert_eq!(
            context.base_url.as_deref(),
            Some("https://resource.example.com/v1")
        );
    }

    #[test]
    fn resolve_qwen_oauth_context_returns_none_without_cache() {
        let _env_lock = env_lock();
        let fake_home = tempfile::tempdir().unwrap();
        let _home_guard = EnvGuard::set(
            "HOME",
            Some(fake_home.path().to_str().expect("UTF-8 test path")),
        );

        let context = resolve_qwen_oauth_context(Some(QWEN_OAUTH_PLACEHOLDER));
        assert!(context.credential.is_none());
    }

    #[test]
    fn regional_alias_predicates_cover_expected_variants() {
        assert!(is_moonshot_alias("moonshot"));
        assert!(is_moonshot_alias("kimi-global"));
        assert!(is_glm_alias("glm"));
        assert!(is_glm_alias("bigmodel"));
        assert!(is_minimax_alias("minimax-io"));
        assert!(is_minimax_alias("minimaxi"));
        assert!(is_minimax_alias("minimax-oauth"));
        assert!(is_minimax_alias("minimax-portal-cn"));
        assert!(is_qwen_alias("dashscope"));
        assert!(is_qwen_alias("qwen-us"));
        assert!(is_qwen_alias("qwen-code"));
        assert!(is_qwen_oauth_alias("qwen-code"));
        assert!(is_qwen_oauth_alias("qwen_oauth"));
        assert!(is_zai_alias("z.ai"));
        assert!(is_zai_alias("zai-cn"));
        assert!(is_qianfan_alias("qianfan"));
        assert!(is_qianfan_alias("baidu"));
        assert!(is_doubao_alias("doubao"));
        assert!(is_doubao_alias("volcengine"));
        assert!(is_doubao_alias("ark"));
        assert!(is_doubao_alias("doubao-cn"));

        assert!(!is_moonshot_alias("openrouter"));
        assert!(!is_glm_alias("openai"));
        assert!(!is_qwen_alias("gemini"));
        assert!(!is_zai_alias("anthropic"));
        assert!(!is_qianfan_alias("cohere"));
        assert!(!is_doubao_alias("deepseek"));
    }

    // ── Primary model_providers ────────────────────────────────────

    #[test]
    fn factory_openrouter() {
        assert!(create_model_provider("openrouter", Some("provider-test-credential")).is_ok());
        assert!(create_model_provider("openrouter", None).is_ok());
    }

    #[test]
    fn factory_anthropic() {
        assert!(create_model_provider("anthropic", Some("provider-test-credential")).is_ok());
    }

    #[test]
    fn factory_openai() {
        assert!(create_model_provider("openai", Some("provider-test-credential")).is_ok());
    }

    #[test]
    fn factory_openai_codex() {
        let options = ModelProviderRuntimeOptions::default();
        assert!(create_model_provider_with_options("openai-codex", None, &options).is_ok());
    }

    #[test]
    fn factory_ollama() {
        assert!(create_model_provider("ollama", None).is_ok());
        // Ollama may use API key when a remote endpoint is configured.
        assert!(create_model_provider("ollama", Some("dummy")).is_ok());
        assert!(create_model_provider("ollama", Some("any-value-here")).is_ok());
    }

    #[test]
    fn factory_gemini() {
        assert!(create_model_provider("gemini", Some("test-key")).is_ok());
        // Should also work without key (will try CLI auth)
        assert!(create_model_provider("gemini", None).is_ok());
    }

    #[test]
    fn factory_telnyx() {
        assert!(create_model_provider("telnyx", Some("test-key")).is_ok());
        assert!(create_model_provider("telnyx", None).is_ok());
    }

    // ── OpenAI-compatible model_providers ──────────────────────────

    #[test]
    fn factory_venice() {
        let model_provider = create_model_provider("venice", Some("vn-key")).unwrap();
        assert!(
            !model_provider.capabilities().native_tool_calling,
            "Venice should use prompt-guided tools, not native tool calling"
        );
    }

    #[test]
    fn factory_zerorouter() {
        let model_provider = create_model_provider("zerorouter", Some("zcr_test")).unwrap();
        // ZeroRouter speaks the OpenAI chat-completions wire: Bearer auth +
        // native tool calling, no .without_native_tools() override.
        assert!(
            model_provider.capabilities().native_tool_calling,
            "ZeroRouter should use OpenAI-compatible native tool calling"
        );
    }

    #[test]
    fn factory_nearai() {
        let model_provider = create_model_provider("nearai", Some("nearai-key")).unwrap();
        // NEAR AI Cloud is OpenAI-protocol-compatible: default Bearer auth +
        // native OpenAI-style tool calling. No .without_native_tools() override.
        assert!(
            model_provider.capabilities().native_tool_calling,
            "NEAR AI Cloud should use OpenAI-compatible native tool calling"
        );
    }

    #[test]
    fn factory_vercel() {
        assert!(create_model_provider("vercel", Some("key")).is_ok());
    }

    #[test]
    fn vercel_gateway_base_url_matches_public_gateway_endpoint() {
        assert_eq!(
            VERCEL_AI_GATEWAY_BASE_URL,
            "https://ai-gateway.vercel.sh/v1"
        );
    }

    #[test]
    fn factory_cloudflare() {
        assert!(create_model_provider("cloudflare", Some("key")).is_ok());
    }

    #[test]
    fn factory_moonshot() {
        assert!(create_model_provider("moonshot", Some("key")).is_ok());
    }

    #[test]
    fn factory_kimi_code_supports_vision() {
        for alias in ["kimi-code", "kimi_coding", "kimi_for_coding"] {
            let provider = create_model_provider(alias, Some("key"))
                .expect("legacy kimi-code alias should build");
            assert!(
                provider.supports_vision(),
                "alias `{alias}` should report vision capability"
            );
            // Kimi Code moved to api.kimi.com.
            assert_eq!(
                moonshot_code_base_url(),
                "https://api.kimi.com/coding/v1",
                "alias `{alias}` should resolve to the Kimi Code endpoint"
            );
        }
    }

    #[test]
    fn factory_kimi_code_preserves_semantics_with_url_overrides() {
        let custom_url = "https://proxy.example.test/v1";

        let provider = create_model_provider_with_url("kimi-code", Some("key"), Some(custom_url))
            .expect("legacy kimi-code alias with custom URL should build");
        assert!(provider.supports_vision());

        let provider = create_model_provider_with_options(
            "kimi-code",
            Some("key"),
            &ModelProviderRuntimeOptions {
                provider_api_url: Some(custom_url.to_string()),
                ..ModelProviderRuntimeOptions::default()
            },
        )
        .expect("legacy kimi-code alias with options URL should build");
        assert!(provider.supports_vision());
    }

    #[test]
    fn moonshot_code_endpoint_supports_vision() {
        use zeroclaw_config::schema::{Config, MoonshotEndpoint, MoonshotModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.moonshot.insert(
            "code".to_string(),
            MoonshotModelProviderConfig {
                endpoint: MoonshotEndpoint::Code,
                ..MoonshotModelProviderConfig::default()
            },
        );
        let options = provider_runtime_options_for_alias(&config, "moonshot", "code");
        assert_eq!(
            options.provider_api_url.as_deref(),
            Some(moonshot_code_base_url())
        );

        let provider =
            create_model_provider_for_alias(&config, "moonshot", "code", Some("key"), &options)
                .expect("moonshot code endpoint should build");
        assert!(provider.supports_vision());
    }

    #[test]
    fn factory_synthetic() {
        assert!(create_model_provider("synthetic", Some("key")).is_ok());
    }

    #[test]
    fn factory_opencode() {
        assert!(create_model_provider("opencode", Some("key")).is_ok());
    }

    #[test]
    fn factory_opencode_go() {}

    #[test]
    fn factory_zai() {
        assert!(create_model_provider("zai", Some("key")).is_ok());
    }

    #[test]
    fn factory_glm() {
        assert!(create_model_provider("glm", Some("key")).is_ok());
    }

    #[test]
    fn factory_minimax() {
        assert!(create_model_provider("minimax", Some("key")).is_ok());
    }

    #[test]
    fn factory_minimax_supports_native_tool_calling() {
        let minimax =
            create_model_provider("minimax", Some("key")).expect("model_provider should resolve");
        assert!(minimax.supports_native_tools());
    }

    #[test]
    fn factory_bedrock() {
        // Bedrock uses AWS env vars for credentials, not API key.
        assert!(create_model_provider("bedrock", None).is_ok());
        // Passing an api_key is harmless (ignored).
        assert!(create_model_provider("bedrock", Some("ignored")).is_ok());
    }

    #[test]
    fn factory_qianfan() {
        assert!(create_model_provider("qianfan", Some("key")).is_ok());
    }

    #[test]
    fn factory_doubao() {
        assert!(create_model_provider("doubao", Some("key")).is_ok());
    }

    #[test]
    fn factory_qwen() {
        assert!(create_model_provider("qwen", Some("key")).is_ok());
    }

    #[test]
    fn qwen_provider_supports_vision() {
        let model_provider =
            create_model_provider("qwen", Some("key")).expect("qwen model_provider should build");
        assert!(model_provider.supports_vision());
    }

    #[test]
    fn glm_provider_supports_vision() {
        // GLM exposes vision-capable models (e.g. `glm-4.5v`). The provider
        // must therefore report `supports_vision()` so multimodal routing
        // can target it; the model field selects the actual variant.
        for alias in ["glm", "zhipu", "glm-cn", "zhipu-cn"] {
            let provider =
                create_model_provider(alias, Some("id.secret")).expect("glm provider should build");
            assert!(
                provider.supports_vision(),
                "alias `{alias}` should report vision capability"
            );
        }
    }

    #[test]
    fn factory_lmstudio() {
        assert!(create_model_provider("lmstudio", Some("key")).is_ok());
        assert!(create_model_provider("lmstudio", None).is_ok());
    }

    #[test]
    fn factory_llamacpp() {
        assert!(create_model_provider("llamacpp", Some("key")).is_ok());
        assert!(create_model_provider("llamacpp", None).is_ok());
    }

    #[test]
    fn vision_override_applies_once_at_construction_for_any_family() {
        // llama.cpp and the generic custom endpoint both default to
        // vision-capable. `vision = Some(false)` must mark the constructed
        // provider non-vision regardless of family, and show up in BOTH
        // `supports_vision()` and `capabilities().vision` so every consumer
        // (routing gate, media pipeline, model router) agrees.
        for name in ["llamacpp", "custom:http://localhost:8080/v1"] {
            let off = ModelProviderRuntimeOptions {
                vision: Some(false),
                ..Default::default()
            };
            let provider =
                create_model_provider_inner(None, name, "default", None, None, &off).unwrap();
            assert!(
                !provider.supports_vision(),
                "{name}: vision=false should mark the provider non-vision"
            );
            assert!(
                !provider.capabilities().vision,
                "{name}: capabilities().vision must stay consistent with supports_vision()"
            );
            // `None` preserves the family default (vision-capable here).
            let provider = create_model_provider_inner(
                None,
                name,
                "default",
                None,
                None,
                &ModelProviderRuntimeOptions::default(),
            )
            .unwrap();
            assert!(
                provider.supports_vision(),
                "{name}: no override should keep the family default"
            );
        }
    }

    #[test]
    fn factory_leaves_have_stable_request_identity() {
        for name in ["llamacpp", "custom:http://localhost:8080/v1"] {
            for vision in [None, Some(false)] {
                let options = ModelProviderRuntimeOptions {
                    vision,
                    ..Default::default()
                };
                let provider =
                    create_model_provider_inner(None, name, "default", None, None, &options)
                        .unwrap();
                assert!(
                    provider.has_stable_request_identity("model"),
                    "{name}: factory-created leaves must attest to a stable request identity"
                );
            }
        }
    }

    #[test]
    fn vision_config_field_maps_into_runtime_options() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig};
        let entry = ModelProviderConfig {
            vision: Some(false),
            ..Default::default()
        };
        let opts = model_provider_runtime_options_from_model_provider_entry(
            &Config::default(),
            Some(&entry),
        );
        assert_eq!(opts.vision, Some(false));
    }

    #[test]
    fn tool_result_image_policy_config_field_maps_into_runtime_options() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, ToolResultImagePolicy};
        let entry = ModelProviderConfig {
            tool_result_image_policy: ToolResultImagePolicy::Omit,
            ..Default::default()
        };
        let opts = model_provider_runtime_options_from_model_provider_entry(
            &Config::default(),
            Some(&entry),
        );
        assert_eq!(opts.tool_result_image_policy, ToolResultImagePolicy::Omit);
    }

    #[test]
    fn cache_passthrough_config_field_maps_into_runtime_options() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig};
        let entry = ModelProviderConfig {
            cache_passthrough: true,
            ..Default::default()
        };
        let opts = model_provider_runtime_options_from_model_provider_entry(
            &Config::default(),
            Some(&entry),
        );
        assert!(opts.cache_passthrough);
        let defaults =
            model_provider_runtime_options_from_model_provider_entry(&Config::default(), None);
        assert!(!defaults.cache_passthrough);
    }

    #[test]
    fn root_multimodal_section_maps_into_runtime_options() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig};
        let mut config = Config::default();
        config.security.nat64_prefixes = vec!["2001:db8::/96".into()];
        config.multimodal.max_images = 1;
        config.multimodal.max_image_size_mb = 2;
        config.multimodal.max_image_turns = 3;

        let opts = model_provider_runtime_options_from_model_provider_entry(
            &config,
            Some(&ModelProviderConfig::default()),
        );

        // Operator limits must reach the adapter that expands `[IMAGE:...]`
        // markers; library defaults here mean the section is inert.
        assert_eq!(opts.nat64_prefixes, config.security.nat64_prefixes);
        assert_eq!(
            options_for_provider_ref(&config, "openai", &ModelProviderRuntimeOptions::default())
                .nat64_prefixes,
            config.security.nat64_prefixes
        );
        assert_eq!(
            provider_runtime_options_for_bare_family(&config).nat64_prefixes,
            opts.nat64_prefixes
        );
        assert_eq!(opts.multimodal.max_images, 1);
        assert_eq!(opts.multimodal.max_image_size_mb, 2);
        assert_eq!(opts.multimodal.max_image_turns, 3);
    }

    #[test]
    fn bare_family_provider_ref_inherits_root_multimodal_policy() {
        use zeroclaw_config::schema::Config;
        let mut config = Config::default();
        config.multimodal.max_images = 1;

        let fallback = model_provider_runtime_options_from_model_provider_entry(&config, None);
        let options = options_for_provider_ref(&config, "ollama", &fallback);

        // `[multimodal]` is root-scoped, so unlike the provider-specific
        // `tool_result_image_policy` it must survive a bare family ref.
        assert_eq!(options.multimodal.max_images, 1);
    }

    #[test]
    fn cache_ttl_config_field_maps_into_runtime_options() {
        use zeroclaw_config::schema::{CacheTtl, Config, ModelProviderConfig};
        let entry = ModelProviderConfig {
            cache_ttl: Some(CacheTtl::OneHour),
            ..Default::default()
        };
        let opts = model_provider_runtime_options_from_model_provider_entry(
            &Config::default(),
            Some(&entry),
        );
        assert_eq!(opts.cache_ttl, Some(CacheTtl::OneHour));
        let defaults =
            model_provider_runtime_options_from_model_provider_entry(&Config::default(), None);
        assert_eq!(defaults.cache_ttl, None);
    }

    #[test]
    fn bare_family_provider_ref_does_not_inherit_cache_settings() {
        use zeroclaw_config::schema::{
            AnthropicModelProviderConfig, CacheTtl, Config, ModelProviderConfig,
        };
        let mut config = Config::default();
        config.multimodal.max_images = 1;
        // The fallback alias opted into paid caching; a bare family ref has
        // no entry that could hold (or turn off) those settings, so it must
        // not inherit them.
        let fallback = model_provider_runtime_options_from_model_provider_entry(
            &config,
            Some(&ModelProviderConfig {
                cache_ttl: Some(CacheTtl::OneHour),
                cache_passthrough: true,
                ..Default::default()
            }),
        );

        let options = options_for_provider_ref(&config, "anthropic", &fallback);
        assert_eq!(options.cache_ttl, None);
        assert!(!options.cache_passthrough);
        // Root-scoped `[multimodal]` keeps its bare-ref inheritance.
        assert_eq!(options.multimodal.max_images, 1);

        // Dotted control: an explicit alias entry still resolves with its
        // own cache settings, not the fallback alias's.
        config.providers.models.anthropic.insert(
            "direct".to_string(),
            AnthropicModelProviderConfig {
                base: ModelProviderConfig {
                    cache_ttl: Some(CacheTtl::FiveMinutes),
                    cache_passthrough: false,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let dotted = options_for_provider_ref(&config, "anthropic.direct", &fallback);
        assert_eq!(dotted.cache_ttl, Some(CacheTtl::FiveMinutes));
        assert!(!dotted.cache_passthrough);
    }

    #[test]
    fn sampling_params_config_fields_map_into_runtime_options() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig};
        let entry = ModelProviderConfig {
            top_p: Some(0.9),
            top_k: Some(40),
            min_p: Some(0.05),
            ..Default::default()
        };
        let opts = model_provider_runtime_options_from_model_provider_entry(
            &Config::default(),
            Some(&entry),
        );
        assert_eq!(opts.top_p, Some(0.9));
        assert_eq!(opts.top_k, Some(40));
        assert_eq!(opts.min_p, Some(0.05));

        let defaults =
            model_provider_runtime_options_from_model_provider_entry(&Config::default(), None);
        assert_eq!(defaults.top_p, None);
        assert_eq!(defaults.top_k, None);
        assert_eq!(defaults.min_p, None);
    }

    #[test]
    fn bare_family_provider_ref_does_not_inherit_sampling_params() {
        use zeroclaw_config::schema::{Config, CustomModelProviderConfig, ModelProviderConfig};
        let mut config = Config::default();
        let fallback = model_provider_runtime_options_from_model_provider_entry(
            &config,
            Some(&ModelProviderConfig {
                top_p: Some(0.9),
                top_k: Some(40),
                min_p: Some(0.05),
                ..Default::default()
            }),
        );

        let bare = options_for_provider_ref(&config, "openai", &fallback);
        assert_eq!(bare.top_p, None);
        assert_eq!(bare.top_k, None);
        assert_eq!(bare.min_p, None);

        config.providers.models.custom.insert(
            "local".to_string(),
            CustomModelProviderConfig {
                base: ModelProviderConfig {
                    uri: Some("http://127.0.0.1:8080/v1".into()),
                    top_p: Some(0.85),
                    top_k: Some(0),
                    min_p: Some(0.1),
                    ..Default::default()
                },
            },
        );
        let dotted = options_for_provider_ref(&config, "custom.local", &fallback);
        assert_eq!(dotted.top_p, Some(0.85));
        assert_eq!(dotted.top_k, Some(0));
        assert_eq!(dotted.min_p, Some(0.1));
    }

    #[test]
    fn openai_responses_alias_honors_configured_vision_capability() {
        use zeroclaw_config::schema::{
            Config, ModelProviderConfig, OpenAIModelProviderConfig, WireApi,
        };

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "responses_vision".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    wire_api: Some(WireApi::Responses),
                    vision: Some(true),
                    ..Default::default()
                },
            },
        );
        let options = provider_runtime_options_for_alias(&config, "openai", "responses_vision");
        let provider = create_model_provider_for_alias(
            &config,
            "openai",
            "responses_vision",
            Some("sk-test"),
            &options,
        )
        .expect("configured OpenAI Responses alias builds");

        assert_eq!(provider.default_wire_api(), "responses");
        assert!(
            provider.capabilities().native_tool_calling,
            "the alias must use the Responses provider"
        );
        assert!(
            provider.capabilities_for_model("gpt-4o").vision,
            "vision=true must reach the exact OpenAI Responses production factory path"
        );
    }

    #[test]
    fn options_for_bare_provider_ref_does_not_inherit_fallback_vision() {
        use zeroclaw_config::schema::Config;
        // A bare family ref (no alias) must not inherit the fallback provider's
        // `vision` flag — otherwise a `-p llamacpp` override would carry the
        // agent provider's capability. Falls back to the family default.
        let fallback = ModelProviderRuntimeOptions {
            vision: Some(false),
            ..Default::default()
        };
        let resolved = options_for_provider_ref(&Config::default(), "llamacpp", &fallback);
        assert_eq!(resolved.vision, None);
    }

    #[test]
    fn options_for_bare_provider_ref_does_not_inherit_fallback_reasoning_effort_passthrough() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};
        // A bare family ref must not inherit the fallback provider's
        // `reasoning_effort_passthrough` opt-in: the flag is a per-entry
        // choice on a verified backend, and a bare family has no entry. The
        // provider-agnostic `reasoning_effort` value itself survives the
        // projection.
        let fallback = ModelProviderRuntimeOptions {
            reasoning_effort: Some("high".to_string()),
            reasoning_effort_passthrough: true,
            ..Default::default()
        };
        let resolved = options_for_provider_ref(&Config::default(), "llamacpp", &fallback);
        assert!(
            !resolved.reasoning_effort_passthrough,
            "bare family ref must drop the fallback alias's passthrough opt-in"
        );
        assert_eq!(
            resolved.reasoning_effort.as_deref(),
            Some("high"),
            "the global reasoning_effort value is provider-agnostic and survives"
        );

        // The dotted direction keeps the entry's own explicit choice: an
        // opted-in alias stays opted in even when the fallback (primary)
        // options carry `false`.
        let mut config = Config::default();
        config.providers.models.openai.insert(
            "gw".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    reasoning_effort_passthrough: true,
                    ..Default::default()
                },
            },
        );
        let fallback_off = ModelProviderRuntimeOptions {
            reasoning_effort_passthrough: false,
            ..Default::default()
        };
        let dotted = options_for_provider_ref(&config, "openai.gw", &fallback_off);
        assert!(
            dotted.reasoning_effort_passthrough,
            "dotted ref resolves its own entry's opt-in, not the fallback's"
        );
    }

    #[test]
    fn factory_sglang() {
        assert!(create_model_provider("sglang", None).is_ok());
        assert!(create_model_provider("sglang", Some("key")).is_ok());
    }

    #[test]
    fn factory_vllm() {
        assert!(create_model_provider("vllm", None).is_ok());
        assert!(create_model_provider("vllm", Some("key")).is_ok());
    }

    #[test]
    fn factory_osaurus() {
        // Osaurus works without an explicit key (defaults to "osaurus").
        assert!(create_model_provider("osaurus", None).is_ok());
        // Osaurus also works with an explicit key.
        assert!(create_model_provider("osaurus", Some("custom-key")).is_ok());
    }

    #[test]
    fn factory_osaurus_uses_default_key_when_none() {
        // Verify that osaurus construction succeeds even without an API
        // key — the impl provides a default placeholder.
        let p = create_model_provider_with_url("osaurus", None, None);
        assert!(p.is_ok());
    }

    #[test]
    fn factory_osaurus_custom_url() {
        // Verify that a custom api_url overrides the default localhost endpoint.
        let p = create_model_provider_with_url(
            "osaurus",
            Some("key"),
            Some("http://192.168.1.100:1337/v1"),
        );
        assert!(p.is_ok());
    }

    #[test]
    fn resolve_provider_credential_osaurus_env_deleted() {}

    #[test]
    fn resolve_provider_credential_doubao_volcengine_env_deleted() {}

    #[test]
    fn resolve_provider_credential_aihubmix_env_deleted() {}

    #[test]
    fn resolve_provider_credential_siliconflow_env_deleted() {}

    #[test]
    fn factory_aihubmix() {
        assert!(create_model_provider("aihubmix", Some("key")).is_ok());
    }

    #[test]
    fn factory_siliconflow() {
        assert!(create_model_provider("siliconflow", Some("key")).is_ok());
    }

    #[test]
    fn factory_atomic_chat() {
        assert!(create_model_provider("atomic_chat", Some("key")).is_ok());
    }

    #[test]
    fn factory_atomic_chat_allows_missing_key() {
        // Local provider — empty key is acceptable; the runtime still
        // attaches a placeholder Bearer header.
        assert!(create_model_provider("atomic_chat", None).is_ok());
    }

    #[test]
    fn atomic_chat_is_listed_as_local_provider() {
        let providers = list_model_providers();
        let provider = providers
            .iter()
            .find(|p| p.name == "atomic_chat")
            .expect("atomic_chat must be listed");
        assert!(provider.local, "atomic_chat must be a local provider");
    }

    // ── Extended ecosystem ───────────────────────────────────

    #[test]
    fn factory_groq() {
        assert!(create_model_provider("groq", Some("key")).is_ok());
    }

    #[test]
    fn factory_groq_disables_native_tools_by_default() {
        // Default behavior preserves the blanket disable: llama-family
        // Groq models reject native tool calls with HTTP 400.
        let model_provider = create_model_provider_with_options(
            "groq",
            Some("key"),
            &ModelProviderRuntimeOptions::default(),
        )
        .expect("groq factory must succeed");
        assert!(
            !model_provider.supports_native_tools(),
            "Groq must default to text-fallback for llama-family compatibility"
        );
    }

    #[test]
    fn factory_groq_honors_native_tools_override_true() {
        // Operator opt-in via `[providers.models.groq.<alias>] native_tools = true`
        // skips the default disable so non-llama Groq models can use native
        // tool calling.
        let options = ModelProviderRuntimeOptions {
            native_tools: Some(true),
            ..Default::default()
        };
        let model_provider = create_model_provider_with_options("groq", Some("key"), &options)
            .expect("groq factory must succeed");
        assert!(
            model_provider.supports_native_tools(),
            "Groq with `native_tools = true` must enable native tool calling"
        );
    }

    #[test]
    fn factory_groq_native_tools_override_false_keeps_disable() {
        // Explicit `native_tools = false` matches the default behavior; this
        // documents that the option is tri-state and `Some(false)` is not a
        // no-op surprise.
        let options = ModelProviderRuntimeOptions {
            native_tools: Some(false),
            ..Default::default()
        };
        let model_provider = create_model_provider_with_options("groq", Some("key"), &options)
            .expect("groq factory must succeed");
        assert!(
            !model_provider.supports_native_tools(),
            "Groq with explicit `native_tools = false` must remain text-fallback"
        );
    }

    #[test]
    fn provider_runtime_options_from_config_propagates_native_tools() {
        use zeroclaw_config::schema::{GroqModelProviderConfig, ModelProviderConfig};
        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.groq.insert(
            "default".to_string(),
            GroqModelProviderConfig {
                base: ModelProviderConfig {
                    uri: Some("https://api.groq.com/openai/v1".to_string()),
                    native_tools: Some(true),
                    ..Default::default()
                },
            },
        );

        let entry = config.providers.models.find("groq", "default");
        let options = model_provider_runtime_options_from_model_provider_entry(&config, entry);
        assert_eq!(
            options.native_tools,
            Some(true),
            "native_tools must propagate from the active model_provider entry to runtime options"
        );
    }

    /// An unset `timeout_secs` stays `None`, so each family's builder applies
    /// its own default instead of a 120-second value filled in here.
    #[test]
    fn provider_runtime_options_from_config_leaves_unset_timeout_to_the_family() {
        use zeroclaw_config::schema::{AnthropicModelProviderConfig, ModelProviderConfig};
        let mut config = zeroclaw_config::schema::Config::default();
        for (alias, timeout_secs) in [("unset", None), ("set", Some(45))] {
            config.providers.models.anthropic.insert(
                alias.to_string(),
                AnthropicModelProviderConfig {
                    base: ModelProviderConfig {
                        timeout_secs,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }

        for (alias, expected) in [("unset", None), ("set", Some(45))] {
            let entry = config.providers.models.find("anthropic", alias);
            let options = model_provider_runtime_options_from_model_provider_entry(&config, entry);
            assert_eq!(options.provider_timeout_secs, expected, "alias {alias}");
        }
    }

    #[test]
    fn provider_runtime_options_from_config_propagates_tls_ca_cert_path() {
        // Regression guard: tls_ca_cert_path on a ModelProviderConfig entry must
        // reach ModelProviderRuntimeOptions so apply_compat_options can call
        // with_tls_ca_cert_path on the provider. Same pattern as native_tools above.
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            "corp".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    tls_ca_cert_path: Some("/tmp/example-ca.pem".to_string()),
                    ..Default::default()
                },
            },
        );

        let entry = config.providers.models.find("openai", "corp");
        let options = model_provider_runtime_options_from_model_provider_entry(&config, entry);
        assert_eq!(
            options.tls_ca_cert_path.as_deref(),
            Some("/tmp/example-ca.pem"),
            "tls_ca_cert_path must propagate from ModelProviderConfig to ModelProviderRuntimeOptions"
        );
    }

    #[test]
    fn ollama_alias_unset_timeout_uses_family_default() {
        use zeroclaw_config::schema::{
            Config, ModelProviderConfig, OllamaModelProviderConfig, OpenAIModelProviderConfig,
        };

        let mut config = Config::default();
        config
            .providers
            .models
            .ollama
            .insert("local".to_string(), OllamaModelProviderConfig::default());
        let options = provider_runtime_options_for_alias(&config, "ollama", "local");
        assert_eq!(options.provider_timeout_secs, None);

        config.providers.models.ollama.insert(
            "slow".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    timeout_secs: Some(30),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let options = provider_runtime_options_for_alias(&config, "ollama", "slow");
        assert_eq!(options.provider_timeout_secs, Some(30));

        config.providers.models.openai.insert(
            "proxy".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    kind: Some("ollama".to_string()),
                    ..Default::default()
                },
            },
        );
        let options = provider_runtime_options_for_alias(&config, "openai", "proxy");
        assert_eq!(options.provider_kind.as_deref(), Some("ollama"));
        assert_eq!(options.provider_timeout_secs, None);
    }

    #[test]
    fn provider_runtime_options_from_config_propagates_provider_kind() {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    kind: Some("openai-compatible".to_string()),
                    uri: Some("http://primary.example/v1".to_string()),
                    ..Default::default()
                },
            },
        );

        let options = provider_runtime_options_for_alias(&config, "openai", "primary");
        assert_eq!(options.provider_kind.as_deref(), Some("openai-compatible"));
        assert_eq!(
            options.provider_api_url.as_deref(),
            Some("http://primary.example/v1")
        );
    }

    #[tokio::test]
    async fn routed_alias_uses_call_model_instead_of_configured_pin() {
        use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};

        type Capture = Arc<Mutex<Option<String>>>;

        async fn capture_chat_request(
            State(capture): State<Capture>,
            Json(body): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            let model = body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            *capture.lock().expect("capture lock poisoned") = Some(model);
            (
                StatusCode::OK,
                Json(json!({
                    "choices": [{"message": {"content": "ok"}}]
                })),
            )
        }

        let capture: Capture = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let app = Router::new()
            .route("/v1/chat/completions", post(capture_chat_request))
            .with_state(capture.clone());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("serve test server");
        });

        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    api_key: Some("sk-test".to_string()),
                    uri: Some(format!("http://{addr}/v1")),
                    model: Some("old-model".to_string()),
                    ..Default::default()
                },
            },
        );
        let provider = create_routed_model_provider_with_options(
            &config,
            "openai.primary",
            Some("sk-test"),
            Some(&format!("http://{addr}/v1")),
            &config.reliability,
            &[],
            "new-model",
            &ModelProviderRuntimeOptions::default(),
        )
        .expect("provider should build");
        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };

        let response = provider
            .chat(request, "new-model", None)
            .await
            .expect("chat should succeed");

        assert_eq!(response.text.as_deref(), Some("ok"));
        let model = capture
            .lock()
            .expect("capture lock poisoned")
            .take()
            .expect("server should capture request");
        assert_eq!(model, "new-model");
        server.abort();
    }

    /// `reasoning_key` lives on `ModelProviderConfig` and must reach every
    /// OpenAI-compatible family — not just `custom`.
    #[test]
    fn provider_runtime_options_from_config_propagates_reasoning_key() {
        use zeroclaw_config::schema::{CustomModelProviderConfig, ModelProviderConfig};
        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.custom.insert(
            "vllm".to_string(),
            CustomModelProviderConfig {
                base: ModelProviderConfig {
                    reasoning_key: Some("reasoning".to_string()),
                    ..Default::default()
                },
            },
        );
        let entry = config.providers.models.find("custom", "vllm");
        let options = model_provider_runtime_options_from_model_provider_entry(&config, entry);
        assert_eq!(options.reasoning_key.as_deref(), Some("reasoning"));
    }

    #[test]
    fn options_for_bare_provider_ref_does_not_inherit_fallback_reasoning_key() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig};
        let config = Config::default();
        let fallback = model_provider_runtime_options_from_model_provider_entry(
            &config,
            Some(&ModelProviderConfig {
                reasoning_key: Some("reasoning".to_string()),
                ..Default::default()
            }),
        );
        assert_eq!(fallback.reasoning_key.as_deref(), Some("reasoning"));
        let resolved = options_for_provider_ref(&config, "llamacpp", &fallback);
        assert_eq!(resolved.reasoning_key, None);
    }

    #[tokio::test]
    async fn factory_renames_reasoning_content_to_configured_key() {
        use axum::extract::State;
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};

        async fn capture(
            State(captured): State<Arc<Mutex<Vec<serde_json::Value>>>>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            captured.lock().unwrap().push(body);
            Json(serde_json::json!({"choices": [{"message": {"content": "ok"}}]}))
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/chat/completions", post(capture))
            .with_state(Arc::clone(&captured));
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // The assistant's replayed reasoning travels as `reasoning_content`
        // in the request; `reasoning_key` must rename it on the wire.
        let history = serde_json::json!({
            "role": "assistant",
            "content": "answer",
            "reasoning_content": "thinking"
        });
        let messages = vec![
            ChatMessage::assistant(history.to_string()),
            ChatMessage::user("continue"),
        ];

        let options = ModelProviderRuntimeOptions {
            reasoning_key: Some("reasoning".to_string()),
            ..Default::default()
        };
        let provider = create_model_provider_with_options(
            &format!("custom:http://{addr}"),
            Some("test-key"),
            &options,
        )
        .unwrap();
        provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test-model",
                None,
            )
            .await
            .unwrap();

        let body = captured.lock().unwrap().pop().unwrap();
        let first = &body["messages"][0];
        assert!(
            first.get("reasoning").is_some(),
            "reasoning_key must rename reasoning_content on the wire: {body}"
        );
        assert!(
            first.get("reasoning_content").is_none(),
            "canonical reasoning_content must be renamed away: {body}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn reasoning_effort_passthrough_config_to_wire_isolates_bare_family_refs() {
        use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};

        type Capture = Arc<Mutex<Option<String>>>;

        async fn capture_chat_request(
            State(capture): State<Capture>,
            Json(body): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            let effort = body
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            *capture.lock().expect("capture lock poisoned") = effort;
            (
                StatusCode::OK,
                Json(json!({
                    "choices": [{"message": {"content": "ok"}}]
                })),
            )
        }

        let capture: Capture = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let app = Router::new()
            .route("/v1/chat/completions", post(capture_chat_request))
            .with_state(capture.clone());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("serve test server");
        });

        let mut config = zeroclaw_config::schema::Config::default();
        config.runtime.reasoning_effort = Some("high".to_string());
        config.providers.models.openai.insert(
            "gw".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    kind: Some("openai-compatible".to_string()),
                    uri: Some(format!("http://{addr}/v1")),
                    api_key: Some("sk-test".to_string()),
                    reasoning_effort_passthrough: true,
                    ..Default::default()
                },
            },
        );
        // Config-to-wire proof for the opted-in alias: the runtime effort
        // setting, the entry's opt-in, and the factory dispatch all have to
        // line up for `reasoning_effort` to reach a non-OpenAI model name.
        let options = provider_runtime_options_for_alias(&config, "openai", "gw");
        let provider = create_routed_model_provider_with_options(
            &config,
            "openai.gw",
            Some("sk-test"),
            Some(&format!("http://{addr}/v1")),
            &config.reliability,
            &[],
            "glm-5.3",
            &options,
        )
        .expect("provider should build");
        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };

        provider
            .chat(request, "glm-5.3", None)
            .await
            .expect("chat should succeed");
        let first = capture.lock().expect("capture lock poisoned").take();
        assert_eq!(
            first.as_deref(),
            Some("high"),
            "opted-in alias must forward the runtime effort to a non-OpenAI model"
        );

        // Provider isolation on the wire: the same agent options projected
        // onto a bare compatible family must drop the opt-in (the flag is
        // per-entry), so a bare family route keeps the default model-name
        // filter and sends no effort. llama.cpp stands in for any bare
        // compatible family here: a bare `openai` ref dispatches to the
        // native OpenAI chat provider, which never applies runtime
        // reasoning_effort, so the isolation would be unobservable there.
        let bare_options = options_for_provider_ref(&config, "llamacpp", &options);
        assert!(!bare_options.reasoning_effort_passthrough);
        let bare_provider = create_routed_model_provider_with_options(
            &config,
            "llamacpp",
            None,
            Some(&format!("http://{addr}/v1")),
            &config.reliability,
            &[],
            "glm-5.3",
            &bare_options,
        )
        .expect("bare provider should build");
        let bare_request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };

        bare_provider
            .chat(bare_request, "glm-5.3", None)
            .await
            .expect("bare chat should succeed");
        let second = capture.lock().expect("capture lock poisoned").take();
        assert_eq!(
            second, None,
            "bare family route must not inherit the alias's passthrough opt-in"
        );

        server.abort();
    }

    #[test]
    fn route_provider_options_clear_alias_only_state_for_bare_routes() {
        let inherited = ModelProviderRuntimeOptions {
            provider_kind: Some("openai-compatible".to_string()),
            provider_api_url: Some("http://primary.example/v1".to_string()),
            tool_result_image_policy: zeroclaw_config::schema::ToolResultImagePolicy::Omit,
            ..Default::default()
        };
        let config = zeroclaw_config::schema::Config::default();

        let route_options = options_for_provider_ref(&config, "openrouter", &inherited);

        assert_eq!(route_options.provider_kind, None);
        assert_eq!(route_options.provider_api_url, None);
        // A bare route clears the inherited alias-only state back to the type
        // default (currently `relocate`), so assert against the default rather
        // than a fixed variant.
        assert_eq!(
            route_options.tool_result_image_policy,
            zeroclaw_config::schema::ToolResultImagePolicy::default()
        );
    }

    #[test]
    fn routed_bare_provider_does_not_inherit_primary_endpoint() {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    kind: Some("openai-compatible".to_string()),
                    uri: Some("http://primary.example/v1".to_string()),
                    ..Default::default()
                },
            },
        );
        let options = provider_runtime_options_for_alias(&config, "openai", "primary");
        assert_eq!(
            options.provider_api_url.as_deref(),
            Some("http://primary.example/v1")
        );

        let route_options = options_for_provider_ref(&config, "openrouter", &options);

        assert_eq!(route_options.provider_kind, None);
        assert_eq!(route_options.provider_api_url, None);
    }

    #[test]
    fn routed_primary_alias_kind_does_not_leak_to_canonical_route_provider() {
        use zeroclaw_config::schema::{
            ModelProviderConfig, ModelRouteConfig, OpenAIModelProviderConfig,
            OpenRouterModelProviderConfig,
        };

        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    kind: Some("openai-compatible".to_string()),
                    uri: Some("http://primary.example/v1".to_string()),
                    ..Default::default()
                },
            },
        );
        config.providers.models.openrouter.insert(
            "route".to_string(),
            OpenRouterModelProviderConfig {
                base: ModelProviderConfig::default(),
                management_api_key: None,
                credit_balance_enabled: false,
            },
        );
        let options = provider_runtime_options_for_alias(&config, "openai", "primary");
        assert_eq!(options.provider_kind.as_deref(), Some("openai-compatible"));

        let provider = create_routed_model_provider_with_options(
            &config,
            "openai.primary",
            Some("sk-test"),
            None,
            &config.reliability,
            &[ModelRouteConfig {
                hint: "fast".to_string(),
                model_provider: "openrouter.route".to_string(),
                model: "openrouter/auto".to_string(),
                api_key: None,
            }],
            "gpt-test",
            &options,
        )
        .expect("primary alias kind should build without poisoning route provider kind");

        assert!(
            provider.supports_vision(),
            "primary openai-compatible provider should remain the router default"
        );
    }

    #[test]
    fn factory_mistral() {
        assert!(create_model_provider("mistral", Some("key")).is_ok());
    }

    #[test]
    fn factory_xai() {
        assert!(create_model_provider("xai", Some("key")).is_ok());
    }

    #[test]
    fn factory_deepseek() {
        assert!(create_model_provider("deepseek", Some("key")).is_ok());
    }

    #[test]
    fn deepseek_provider_keeps_vision_disabled() {
        let model_provider = create_model_provider("deepseek", Some("key"))
            .expect("deepseek model_provider should build");
        assert!(!model_provider.supports_vision());
    }

    #[test]
    fn factory_together() {
        assert!(create_model_provider("together", Some("key")).is_ok());
    }

    #[test]
    fn factory_fireworks() {
        assert!(create_model_provider("fireworks", Some("key")).is_ok());
    }

    #[test]
    fn factory_novita() {
        assert!(create_model_provider("novita", Some("key")).is_ok());
    }

    #[test]
    fn factory_perplexity() {
        assert!(create_model_provider("perplexity", Some("key")).is_ok());
    }

    #[test]
    fn factory_cohere() {
        assert!(create_model_provider("cohere", Some("key")).is_ok());
    }

    #[test]
    fn factory_copilot() {
        assert!(create_model_provider("copilot", Some("key")).is_ok());
    }

    #[test]
    fn factory_gemini_cli_is_retired_with_migration_guidance() {
        let error = match create_model_provider("gemini_cli", None) {
            Ok(_) => panic!("retired gemini_cli provider must be refused"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("retired"), "{error}");
        assert!(error.contains("antigravity_cli"), "{error}");
    }

    #[test]
    fn factory_grok_cli() {
        let error = match create_model_provider("grok_cli", None) {
            Ok(_) => panic!("unscoped grok_cli provider must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("working_directory"));
    }

    #[test]
    fn factory_antigravity_cli() {
        let error = match create_model_provider("antigravity_cli", Some("test-key")) {
            Ok(_) => panic!("unscoped antigravity_cli provider must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("working_directory"));
    }

    #[test]
    fn factory_kilocli() {
        assert!(create_model_provider("kilocli", None).is_ok());
    }

    #[test]
    fn factory_kilo() {
        assert!(create_model_provider("kilo", Some("kilo-test-key")).is_ok());
    }

    #[test]
    fn factory_nvidia() {
        assert!(create_model_provider("nvidia", Some("nvapi-test")).is_ok());
    }

    #[test]
    fn factory_nvidia_supports_vision() {
        let provider = create_model_provider("nvidia", Some("nvapi-test")).unwrap();
        assert!(
            provider.supports_vision(),
            "nvidia provider must report supports_vision()=true for multimodal models"
        );
    }

    // ── AI inference routers ─────────────────────────────────

    #[test]
    fn factory_astrai() {
        assert!(create_model_provider("astrai", Some("sk-astrai-test")).is_ok());
    }

    #[test]
    fn factory_avian() {
        assert!(create_model_provider("avian", Some("sk-avian-test")).is_ok());
    }

    #[test]
    fn factory_deepmyst() {
        assert!(create_model_provider("deepmyst", Some("key")).is_ok());
    }

    #[test]
    fn resolve_provider_credential_deepmyst_env_deleted() {}

    // ── OpenAI-compatible aggregators & inference hosts ──────

    #[test]
    fn factory_morph() {
        assert!(create_model_provider("morph", Some("sk-morph-test")).is_ok());
    }

    #[test]
    fn factory_github_models() {
        assert!(create_model_provider("github_models", Some("ghp_test_token")).is_ok());
        // Hyphenated form canonicalizes to the underscore slot.
        assert!(create_model_provider("github-models", Some("ghp_test_token")).is_ok());
    }

    #[test]
    fn factory_upstage() {
        assert!(create_model_provider("upstage", Some("up-test-key")).is_ok());
    }

    #[test]
    fn factory_featherless() {
        assert!(create_model_provider("featherless", Some("featherless-test")).is_ok());
    }

    #[test]
    fn factory_arcee() {
        assert!(create_model_provider("arcee", Some("arcee-test")).is_ok());
    }

    #[test]
    fn factory_lambda_ai() {
        assert!(create_model_provider("lambda_ai", Some("lambda-test")).is_ok());
        // Hyphenated form canonicalizes to the underscore slot.
        assert!(create_model_provider("lambda-ai", Some("lambda-test")).is_ok());
    }

    #[test]
    fn factory_inception() {
        assert!(create_model_provider("inception", Some("inception-test")).is_ok());
    }

    #[test]
    fn default_url_matches_compat_spec_for_new_providers() {
        assert_eq!(
            default_model_provider_url("groq"),
            Some("https://api.groq.com/openai/v1")
        );
        assert_eq!(
            default_model_provider_url("nvidia"),
            Some("https://integrate.api.nvidia.com/v1")
        );
        assert_eq!(default_model_provider_url("moonshot"), None);
        assert_eq!(default_model_provider_url("azure"), None);
        assert_eq!(default_model_provider_url("openai"), None);
        assert_eq!(default_model_provider_url("gemini"), None);
        assert_eq!(default_model_provider_url("copilot"), None);
        assert_eq!(default_model_provider_url("custom"), None);
        assert_eq!(default_model_provider_url("gemini_cli"), None);
        assert_eq!(
            default_model_provider_url("qianfan"),
            Some(QIANFAN_BASE_URL)
        );
        assert_eq!(
            default_model_provider_url("morph"),
            Some("https://api.morphllm.com/v1")
        );
        assert_eq!(
            default_model_provider_url("github_models"),
            Some("https://models.github.ai/inference")
        );
        assert_eq!(
            default_model_provider_url("upstage"),
            Some("https://api.upstage.ai/v1")
        );
        assert_eq!(
            default_model_provider_url("featherless"),
            Some("https://api.featherless.ai/v1")
        );
        // Arcee publishes at the non-standard `/api/v1` path.
        assert_eq!(
            default_model_provider_url("arcee"),
            Some("https://api.arcee.ai/api/v1")
        );
        assert_eq!(
            default_model_provider_url("lambda_ai"),
            Some("https://api.lambda.ai/v1")
        );
        assert_eq!(
            default_model_provider_url("inception"),
            Some("https://api.inceptionlabs.ai/v1")
        );
        assert_eq!(
            default_model_provider_url("crusoe"),
            Some("https://api.inference.crusoecloud.com/v1")
        );
        assert_eq!(
            default_model_provider_url("opper"),
            Some("https://api.opper.ai/v3/compat")
        );
        assert_eq!(
            default_model_provider_url("cheaperinference"),
            Some("https://api.cheaperinference.com/v1")
        );
        assert_eq!(
            default_model_provider_url("trustedrouter"),
            Some("https://api.trustedrouter.com/v1")
        );
        assert_eq!(
            default_model_provider_url("bf16"),
            Some("https://api.bf16.ai/v1")
        );
        assert_eq!(
            default_model_provider_url("aimlapi"),
            Some("https://api.aimlapi.com/v1")
        );
    }

    #[test]
    fn openrouter_context_window_url_uses_the_shared_default() {
        for uri in [None, Some(""), Some("<unset>")] {
            let config = zeroclaw_config::schema::ModelProviderConfig {
                uri: uri.map(str::to_string),
                ..Default::default()
            };
            assert_eq!(
                openrouter_context_window_url(&config),
                "https://openrouter.ai/api/v1/models"
            );
        }
    }

    #[test]
    fn openrouter_context_window_url_preserves_the_configured_uri() {
        let config = zeroclaw_config::schema::ModelProviderConfig {
            uri: Some("https://proxy.example.test/openrouter/models".to_string()),
            ..Default::default()
        };
        assert_eq!(
            openrouter_context_window_url(&config),
            "https://proxy.example.test/openrouter/models"
        );
    }

    #[test]
    fn crusoe_default_url_matches_endpoint_enum() {
        use crate::factory::CompatFamilySpec;
        use zeroclaw_config::schema::CrusoeModelProviderConfig;
        // Cross-surface drift guard: the factory default URL must equal the
        // config-owned `CrusoeEndpoint` URI. Both reference
        // `CrusoeEndpoint::DEFAULT_URI`, so this asserts the single-source-of-
        // truth wiring stays intact if either surface is edited independently.
        assert_eq!(
            <CrusoeModelProviderConfig as CompatFamilySpec>::DEFAULT_URL,
            <zeroclaw_config::schema::CrusoeEndpoint as zeroclaw_config::schema::ModelEndpoint>::uri(
                &zeroclaw_config::schema::CrusoeEndpoint::Default,
            ),
        );
    }

    #[test]
    fn factory_custom_with_resolved_uri() {
        let options = ModelProviderRuntimeOptions {
            provider_api_url: Some("https://my-llm.example.com".to_string()),
            ..ModelProviderRuntimeOptions::default()
        };
        assert!(create_model_provider_with_options("custom", Some("key"), &options).is_ok());
    }

    #[test]
    fn factory_custom_without_uri_errors() {
        match create_model_provider("custom", Some("key")) {
            Err(e) => assert!(
                e.to_string().contains("requires `uri`"),
                "Expected `uri` error, got: {e}"
            ),
            Ok(_) => {
                panic!("Expected error when custom model model_provider has no URI configured")
            }
        }
    }

    #[tokio::test]
    async fn bare_family_ref_carries_multimodal_policy_into_prepared_images() {
        // `resolve_vision_provider` builds the configured vision provider through
        // this factory, and a bare/`custom:<url>` ref resolves no entry. Building
        // it with default runtime options made the adapter re-apply library image
        // limits to messages the runtime had already prepared under the
        // operator's policy, dropping allowed attachments. Drive a real request
        // and count the images that actually leave.
        use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};
        use zeroclaw_api::model_provider::ChatRequest;
        use zeroclaw_config::schema::Config;

        type Capture = Arc<Mutex<Option<String>>>;

        async fn capture_chat_request(
            State(capture): State<Capture>,
            Json(body): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            *capture.lock().expect("capture lock poisoned") = Some(body.to_string());
            (
                StatusCode::OK,
                Json(json!({"choices": [{"message": {"content": "ok"}}]})),
            )
        }

        let temp = tempfile::tempdir().unwrap();
        // Image preparation validates and decodes every candidate before it
        // reaches the provider. Keep this fixture a real 1x1 PNG rather than
        // only the eight-byte signature, otherwise the test measures decoder
        // rejection instead of the configured image cap.
        const DECODABLE_PNG: [u8; 67] = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut markers = Vec::new();
        for index in 0..2 {
            let path = temp.path().join(format!("bare-{index}.png"));
            std::fs::write(&path, DECODABLE_PNG).unwrap();
            markers.push(format!("[IMAGE:{}]", path.display()));
        }
        // One image per message: `trim_old_images` evicts whole messages, so
        // co-locating both would measure that eviction granularity instead of
        // whether the operator policy reached this adapter at all.
        let prompts: Vec<String> = markers
            .iter()
            .map(|marker| format!("look {marker}"))
            .collect();

        // Same server, same ref, same messages; only the operator policy differs.
        let outbound_images = |max_images: usize, prompts: Vec<String>| async move {
            let capture: Capture = Arc::new(Mutex::new(None));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test server");
            let addr = listener.local_addr().expect("test server addr");
            let app = Router::new()
                .route("/chat/completions", post(capture_chat_request))
                .with_state(capture.clone());
            let server = ::zeroclaw_spawn::spawn!(async move {
                axum::serve(listener, app).await.expect("serve test server");
            });

            let mut config = Config::default();
            config.multimodal.max_images = max_images;

            let resolved = create_model_provider_from_ref_with_model(
                &config,
                &format!("custom:http://{addr}"),
            )
            .expect("bare custom:<url> ref builds a provider");

            let messages: Vec<ChatMessage> = prompts.into_iter().map(ChatMessage::user).collect();
            let _ = resolved
                .provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test-model",
                    None,
                )
                .await;

            let body = capture
                .lock()
                .expect("capture lock poisoned")
                .clone()
                .expect("provider must have sent a request");
            server.abort();
            body.matches("data:image/png;base64,").count()
        };

        assert_eq!(
            outbound_images(2, prompts.clone()).await,
            2,
            "a policy admitting both images must send both"
        );
        assert_eq!(
            outbound_images(1, prompts).await,
            1,
            "an operator cap of one must reach the adapter built from a bare ref"
        );
    }

    #[test]
    fn create_model_provider_from_ref_preserves_custom_url_with_dotted_host() {
        use zeroclaw_api::attribution::Attributable;
        use zeroclaw_config::schema::Config;
        // A `custom:<url>` vision route whose host contains dots (e.g. 127.0.0.1)
        // must NOT be split on '.' into a bogus `<family>.<alias>` - the whole ref
        // must reach the factory intact, exactly as the legacy
        // `create_model_provider(vp, None)` did. Regression for the alias-aware ref
        // factory added for the dedicated vision route.
        let config = Config::default();
        let url = "custom:http://127.0.0.1:9999/v1";
        let via_ref =
            create_model_provider_from_ref(&config, url).expect("ref factory builds custom URL");
        let via_legacy =
            create_model_provider(url, None).expect("legacy factory builds custom URL");
        assert_eq!(
            via_ref.alias(),
            via_legacy.alias(),
            "custom:<url> with a dotted host must build identically to the legacy \
             factory (not be mis-split into a bogus family/alias)"
        );
    }

    #[test]
    fn create_model_provider_from_ref_fails_closed_on_nonexistent_dotted_alias() {
        use zeroclaw_config::schema::Config;
        // A dotted `vision_model_provider` that names no configured alias (e.g. a
        // typo) must fail CLOSED - an error the operator sees - not silently fall
        // open to a family-default provider. `llamacpp` builds a default endpoint
        // for a bare family, so without the entry-exists guard `llamacpp.typo`
        // would (wrongly) succeed and route images to a default llama.cpp.
        let config = Config::default();
        assert!(
            create_model_provider_from_ref(&config, "llamacpp.typo").is_err(),
            "a dotted ref to a non-existent alias must fail closed, not fall open to a default provider"
        );
        // Same fail-closed behavior as the legacy factory the vision route used.
        assert!(create_model_provider("llamacpp.typo", None).is_err());
    }

    #[test]
    fn alias_construction_rejects_blank_anthropic_oauth_inline_keys_before_normalization() {
        use zeroclaw_config::schema::{
            AnthropicAuthMode, AnthropicModelProviderConfig, Config, ModelProviderConfig,
        };

        for api_key in ["", "   "] {
            let mut config = Config::default();
            config.providers.models.anthropic.insert(
                "subscription".to_string(),
                AnthropicModelProviderConfig {
                    base: ModelProviderConfig {
                        api_key: Some(api_key.to_string()),
                        ..Default::default()
                    },
                    auth_mode: Some(AnthropicAuthMode::OAuth),
                    ..Default::default()
                },
            );

            let error = match create_model_provider_from_ref(&config, "anthropic.subscription") {
                Ok(_) => panic!("an explicitly present inline OAuth key must fail before trimming"),
                Err(error) => error,
            };
            assert!(
                error
                    .to_string()
                    .contains("must not be combined with api_key"),
                "unexpected error for {api_key:?}: {error}"
            );
        }
    }

    #[test]
    fn alias_construction_rejects_anthropic_oauth_kind_overrides() {
        use zeroclaw_config::schema::{
            AnthropicAuthMode, AnthropicModelProviderConfig, Config, ModelProviderConfig,
        };

        let mut config = Config::default();
        config.providers.models.anthropic.insert(
            "subscription".to_string(),
            AnthropicModelProviderConfig {
                base: ModelProviderConfig {
                    kind: Some("openai-compatible".to_string()),
                    ..Default::default()
                },
                auth_mode: Some(AnthropicAuthMode::OAuth),
                ..Default::default()
            },
        );

        let error = match create_model_provider_from_ref(&config, "anthropic.subscription") {
            Ok(_) => panic!("invalid loaded OAuth configuration must not dispatch through kind"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("must not be combined with kind"),
            "unexpected construction error: {error}"
        );
    }

    #[test]
    fn alias_construction_rejects_blank_anthropic_oauth_endpoints_before_normalization() {
        use zeroclaw_config::schema::{
            AnthropicAuthMode, AnthropicModelProviderConfig, Config, ModelProviderConfig,
        };
        for uri in [
            Some(""),
            Some("   "),
            None,
            Some(" https://api.anthropic.com "),
        ] {
            let mut config = Config::default();
            config.providers.models.anthropic.insert(
                "subscription".into(),
                AnthropicModelProviderConfig {
                    base: ModelProviderConfig {
                        uri: uri.map(str::to_string),
                        ..Default::default()
                    },
                    auth_mode: Some(AnthropicAuthMode::OAuth),
                    ..Default::default()
                },
            );
            let result = create_model_provider_from_ref(&config, "anthropic.subscription");
            if uri.is_some_and(|value| value.trim().is_empty()) {
                let error = result
                    .err()
                    .expect("a present blank OAuth endpoint must be rejected");
                assert!(
                    error
                        .to_string()
                        .contains("official https://api.anthropic.com"),
                    "{error}"
                );
            } else {
                assert!(
                    result.is_ok(),
                    "an omitted or full official endpoint must remain valid"
                );
            }
        }
    }

    #[test]
    fn fallback_chain_rejects_blank_anthropic_oauth_endpoint() {
        use zeroclaw_config::schema::{
            AnthropicAuthMode, AnthropicModelProviderConfig, Config, ModelProviderConfig,
            OpenAIModelProviderConfig,
        };
        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".into(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    api_key: Some("synthetic-primary-key".into()),
                    model: Some("gpt-4o".into()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "anthropic.subscription",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.anthropic.insert(
            "subscription".into(),
            AnthropicModelProviderConfig {
                base: ModelProviderConfig {
                    uri: Some("   ".into()),
                    model: Some("claude-sonnet-4-6".into()),
                    ..Default::default()
                },
                auth_mode: Some(AnthropicAuthMode::OAuth),
                ..Default::default()
            },
        );
        let error = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("synthetic-primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        )
        .err()
        .expect("an invalid fallback must abort construction");
        let message = format!("{error:#}");
        assert!(message.contains("failed to build"), "{message}");
        assert!(
            message.contains("official https://api.anthropic.com"),
            "{message}"
        );
    }

    #[test]
    fn legacy_anthropic_alias_keeps_blank_and_custom_uri_behavior() {
        use zeroclaw_config::schema::{AnthropicModelProviderConfig, Config, ModelProviderConfig};
        for uri in ["", "https://anthropic-proxy.example/v1"] {
            let mut config = Config::default();
            config.providers.models.anthropic.insert(
                "legacy".into(),
                AnthropicModelProviderConfig {
                    base: ModelProviderConfig {
                        uri: Some(uri.into()),
                        api_key: Some("synthetic-key".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            assert!(
                create_model_provider_from_ref(&config, "anthropic.legacy").is_ok(),
                "legacy endpoint {uri:?}"
            );
        }
    }

    #[test]
    fn alias_construction_rejects_contradictory_caller_inputs_for_anthropic_oauth() {
        use zeroclaw_config::schema::{AnthropicAuthMode, AnthropicModelProviderConfig, Config};

        fn assert_refused(result: anyhow::Result<Box<dyn ModelProvider>>, expected: &str) {
            let error = match result {
                Ok(_) => panic!("contradictory OAuth inputs must not construct a provider"),
                Err(error) => error,
            };
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{message}");
        }

        let state_dir = tempfile::tempdir().expect("temporary state directory");
        let mut config = Config::default();
        config.providers.models.anthropic.insert(
            "subscription".into(),
            AnthropicModelProviderConfig {
                auth_mode: Some(AnthropicAuthMode::OAuth),
                ..Default::default()
            },
        );
        let kind_error = "requires the native anthropic provider kind";
        for kind in ["openai", " openai-codex "] {
            let options = ModelProviderRuntimeOptions {
                provider_kind: Some(kind.into()),
                zeroclaw_dir: Some(state_dir.path().to_path_buf()),
                ..Default::default()
            };
            let result = if kind == "openai" {
                create_model_provider_for_alias(
                    &config,
                    "anthropic",
                    "subscription",
                    None,
                    &options,
                )
            } else {
                create_model_provider_for_alias_with_url(
                    &config,
                    "anthropic",
                    "subscription",
                    None,
                    None,
                    &options,
                )
            };
            assert_refused(result, kind_error);
        }
        assert_refused(
            create_resilient_model_provider_for_alias(
                &config,
                "anthropic",
                "subscription",
                None,
                None,
                &zeroclaw_config::schema::ReliabilityConfig::default(),
                &ModelProviderRuntimeOptions {
                    provider_kind: Some("openai-compatible".into()),
                    zeroclaw_dir: Some(state_dir.path().to_path_buf()),
                    ..Default::default()
                },
            ),
            kind_error,
        );

        let endpoint_error = "official https://api.anthropic.com";
        let official = Some("https://api.anthropic.com");
        let custom = Some("https://anthropic-proxy.example/v1");
        for (family, kind, url, fallback_url, expected) in [
            ("anthropic", None, Some(""), None, endpoint_error),
            ("anthropic", None, Some("   "), None, endpoint_error),
            ("anthropic", None, custom, None, endpoint_error),
            ("anthropic", None, None, Some(""), endpoint_error),
            ("anthropic", None, None, Some("   "), endpoint_error),
            ("anthropic", None, official, custom, endpoint_error),
            ("anthropic", None, Some(""), official, endpoint_error),
            (
                "anthropic-custom:https://anthropic-proxy.example/v1",
                None,
                official,
                None,
                endpoint_error,
            ),
            ("anthropic", Some("openai"), Some(""), None, kind_error),
        ] {
            let options = ModelProviderRuntimeOptions {
                provider_kind: kind.map(str::to_string),
                provider_api_url: fallback_url.map(str::to_string),
                zeroclaw_dir: Some(state_dir.path().to_path_buf()),
                ..Default::default()
            };
            assert_refused(
                create_model_provider_for_alias_with_url(
                    &config,
                    family,
                    "subscription",
                    None,
                    url,
                    &options,
                ),
                expected,
            );
        }
    }

    #[tokio::test]
    async fn alias_construction_keeps_valid_caller_inputs_for_anthropic_oauth() {
        use zeroclaw_config::schema::{AnthropicAuthMode, AnthropicModelProviderConfig, Config};

        let state_dir = tempfile::tempdir().expect("temporary state directory");
        let mut config = Config::default();
        config.providers.models.anthropic.insert(
            "subscription".into(),
            AnthropicModelProviderConfig {
                auth_mode: Some(AnthropicAuthMode::OAuth),
                ..Default::default()
            },
        );
        for (row, kind, url, fallback_url) in [
            ("P1", None, None, None),
            ("P2", Some("anthropic"), None, None),
            ("P3", Some(" claude-code "), None, None),
            ("P4", Some("   "), None, None),
            ("P5", None, Some(" https://api.anthropic.com "), None),
            ("P6", None, None, Some("https://api.anthropic.com")),
            (
                "P7",
                None,
                Some("https://api.anthropic.com"),
                Some(" https://api.anthropic.com "),
            ),
        ] {
            let options = ModelProviderRuntimeOptions {
                provider_kind: kind.map(str::to_string),
                provider_api_url: fallback_url.map(str::to_string),
                zeroclaw_dir: Some(state_dir.path().to_path_buf()),
                secrets_encrypt: false,
                ..Default::default()
            };
            let result = if row == "P1" {
                create_model_provider_for_alias(
                    &config,
                    "anthropic",
                    "subscription",
                    None,
                    &options,
                )
            } else {
                create_model_provider_for_alias_with_url(
                    &config,
                    "anthropic",
                    "subscription",
                    None,
                    url,
                    &options,
                )
            };
            let provider = result.unwrap_or_else(|error| panic!("{row}: {error:#}"));
            let error = provider
                .chat_with_system(None, "hello", "claude-opus-4-6", None)
                .await
                .expect_err("a missing same-alias profile must fail before sending");
            let message = format!("{error:#}");
            assert!(
                message.contains("Anthropic credentials not set"),
                "{row}: {message}"
            );
        }
    }

    #[test]
    fn non_oauth_alias_construction_keeps_caller_url_and_kind_behavior() {
        use zeroclaw_config::schema::{
            AnthropicAuthMode, AnthropicModelProviderConfig, Config, ModelProviderConfig,
            OpenAIModelProviderConfig,
        };

        let mut config = Config::default();
        config.providers.models.anthropic.insert(
            "legacy".into(),
            AnthropicModelProviderConfig {
                base: ModelProviderConfig {
                    api_key: Some("synthetic-key".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        for (url, kind) in [
            (Some(""), None),
            (Some("https://anthropic-proxy.example/v1"), None),
            (None, Some("openai")),
        ] {
            assert!(
                create_model_provider_for_alias_with_url(
                    &config,
                    "anthropic",
                    "legacy",
                    Some("synthetic-key"),
                    url,
                    &ModelProviderRuntimeOptions {
                        provider_kind: kind.map(str::to_string),
                        ..Default::default()
                    },
                )
                .is_ok()
            );
        }
        config.providers.models.anthropic.insert(
            "shared".into(),
            AnthropicModelProviderConfig {
                auth_mode: Some(AnthropicAuthMode::OAuth),
                ..Default::default()
            },
        );
        config.providers.models.openai.insert(
            "shared".into(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    api_key: Some("cross-family-static-key".into()),
                    ..Default::default()
                },
            },
        );
        assert!(
            create_model_provider_for_alias_with_url(
                &config,
                "openai",
                "shared",
                Some("cross-family-static-key"),
                Some(""),
                &ModelProviderRuntimeOptions {
                    provider_kind: Some("anthropic".into()),
                    ..Default::default()
                },
            )
            .is_ok()
        );
    }

    #[test]
    fn cross_family_anthropic_static_auth_uses_canonical_ownership() {
        for (family, kind, expected) in [
            ("openai", "anthropic", true),
            ("custom", "anthropic", true),
            ("anthropic", "anthropic", false),
            ("anthropic", "openai", false),
            ("openai", "openai", false),
        ] {
            assert_eq!(
                factory::uses_cross_family_anthropic_static_auth(family, kind),
                expected,
                "{family} selecting {kind}"
            );
        }
    }

    #[test]
    fn cross_family_anthropic_kind_keeps_static_credentials_and_readiness() {
        use zeroclaw_config::schema::{
            AnthropicAuthMode, AnthropicModelProviderConfig, Config, ModelProviderConfig,
            OpenAIModelProviderConfig,
        };

        let mut config = Config::default();
        config.providers.models.anthropic.insert(
            "shared".to_string(),
            AnthropicModelProviderConfig {
                auth_mode: Some(AnthropicAuthMode::OAuth),
                ..Default::default()
            },
        );
        config.providers.models.openai.insert(
            "shared".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    kind: Some("anthropic".to_string()),
                    uri: Some("https://static-proxy.example/v1".to_string()),
                    api_key: Some("cross-family-static-key".to_string()),
                    ..Default::default()
                },
            },
        );

        create_model_provider_from_ref(&config, "openai.shared")
            .expect("a non-Anthropic slot selecting Anthropic must retain its static path");

        let options = provider_runtime_options_for_alias(&config, "openai", "shared");
        assert!(
            !factory::fallback_auth_ready_for_alias(&config, "openai", "shared", None, &options,),
            "a cross-family alias without its own key must not inherit the Anthropic OAuth profile"
        );
        assert!(
            factory::fallback_auth_ready_for_alias(
                &config,
                "openai",
                "shared",
                Some("cross-family-static-key"),
                &options,
            ),
            "a cross-family alias remains ready through its own static key"
        );
    }

    #[test]
    fn bare_family_vision_provider_carries_the_configured_multimodal_policy() {
        use zeroclaw_config::schema::Config;
        // A bare `vision_model_provider = "ollama"` resolves through the
        // family-default branch, which previously passed
        // `ModelProviderRuntimeOptions::default()` and so silently reverted the
        // provider boundary to `max_images = 4` / `max_image_size_mb = 5`.
        //
        // The runtime prepares history under the configured policy, then the
        // vision provider re-normalizes the already-prepared markers. Running
        // that second pass under defaults re-trims a history the operator's
        // configuration had legitimately accepted, evicting the oldest images
        // down to the default cap of 4.
        //
        // Dotted aliases already resolved this through
        // `provider_runtime_options_for_alias`; this pins the bare branch.
        let mut config = Config::default();
        config.multimodal.max_images = 8;
        config.multimodal.max_image_size_mb = 10;

        let options = provider_runtime_options_for_bare_family(&config);

        assert_eq!(
            options.multimodal.max_images, 8,
            "a bare family ref must carry the configured max_images, not the default 4"
        );
        assert_eq!(
            options.multimodal.max_image_size_mb, 10,
            "a bare family ref must carry the configured max_image_size_mb, not the default 5"
        );

        // Entry-specific options have no alias to come from and must stay unset,
        // exactly as they were before the multimodal policy was threaded through.
        let defaults = ModelProviderRuntimeOptions::default();
        assert_eq!(options.provider_kind, defaults.provider_kind);
        assert_eq!(options.provider_api_url, defaults.provider_api_url);
        assert_eq!(
            options.vision, defaults.vision,
            "a bare family ref must not inherit a provider-specific vision override"
        );
    }

    // ── Error cases ──────────────────────────────────────────

    #[test]
    fn factory_unknown_provider_errors() {
        let p = create_model_provider("nonexistent", None);
        assert!(p.is_err());
        let msg = p.err().unwrap().to_string();
        assert!(msg.contains("Unknown model_provider family"));
        assert!(msg.contains("nonexistent"));
    }

    #[test]
    fn factory_empty_name_errors() {
        assert!(create_model_provider("", None).is_err());
    }

    #[test]
    fn ollama_with_custom_url() {
        let model_provider =
            create_model_provider_with_url("ollama", None, Some("http://10.100.2.32:11434"));
        assert!(model_provider.is_ok());
    }

    #[test]
    fn ollama_cloud_with_custom_url() {
        let model_provider = create_model_provider_with_url(
            "ollama",
            Some("ollama-key"),
            Some("https://ollama.com"),
        );
        assert!(model_provider.is_ok());
    }

    #[tokio::test]
    async fn ollama_private_remote_cloud_request_omits_auth_and_preserves_model() {
        use axum::{
            Json, Router,
            extract::State,
            http::{HeaderMap, StatusCode},
            routing::post,
        };
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        type Capture = Arc<Mutex<Option<(Option<String>, String)>>>;

        async fn capture_chat_request(
            State(capture): State<Capture>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            let auth = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let model = body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            *capture.lock().expect("capture lock poisoned") = Some((auth, model));
            (
                StatusCode::OK,
                Json(json!({
                    "choices": [{"message": {"content": "ok"}}]
                })),
            )
        }

        let capture: Capture = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let app = Router::new()
            .route("/v1/chat/completions", post(capture_chat_request))
            .with_state(capture.clone());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("serve test server");
        });

        let base_url = format!("http://{addr}");
        let model_provider = create_model_provider_with_url("ollama", None, Some(&base_url))
            .expect("ollama provider should build");
        let response = model_provider
            .chat_with_system(None, "hello", "qwen3:cloud", Some(0.7))
            .await
            .expect("chat request should succeed");

        assert_eq!(response, "ok");
        let (auth, model) = capture
            .lock()
            .expect("capture lock poisoned")
            .take()
            .expect("server should capture request");
        assert_eq!(auth, None);
        assert_eq!(model, "qwen3:cloud");
        server.abort();
    }

    #[tokio::test]
    async fn ollama_private_remote_lists_models_without_auth() {
        use axum::{Json, Router, extract::State, http::HeaderMap, routing::get};
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        type Capture = Arc<Mutex<Option<Option<String>>>>;

        async fn capture_models_request(
            State(capture): State<Capture>,
            headers: HeaderMap,
        ) -> Json<Value> {
            let auth = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            *capture.lock().expect("capture lock poisoned") = Some(auth);
            Json(json!({
                "data": [{"id": "qwen3:cloud"}]
            }))
        }

        let capture: Capture = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let app = Router::new()
            .route("/v1/models", get(capture_models_request))
            .with_state(capture.clone());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("serve test server");
        });

        let base_url = format!("http://{addr}");
        let model_provider = create_model_provider_with_url("ollama", None, Some(&base_url))
            .expect("ollama provider should build");
        let models = model_provider
            .list_models()
            .await
            .expect("model list should succeed");

        assert_eq!(models, vec!["qwen3:cloud".to_string()]);
        let auth = capture
            .lock()
            .expect("capture lock poisoned")
            .take()
            .expect("server should capture request");
        assert_eq!(auth, None);
        server.abort();
    }

    #[test]
    fn factory_all_canonical_model_providers_create_successfully() {
        // Canonical family names only — legacy synonyms are collapsed by
        // `normalize_model_provider_type` in `schema/v2.rs` and never reach
        // the runtime. `azure` is excluded (typed-config required, see
        // `listed_model_providers_are_constructible` skip list); `custom` is
        // excluded (URI required); `grok_cli` and `antigravity_cli` are
        // excluded because ACP requires an explicit absolute working_directory.
        // Dedicated factory tests cover each required-config family.
        let canonical = [
            "openrouter",
            "anthropic",
            "openai",
            "ollama",
            "gemini",
            "venice",
            "nearai",
            "vercel",
            "cloudflare",
            "moonshot",
            "synthetic",
            "opencode",
            "zai",
            "glm",
            "minimax",
            "bedrock",
            "qianfan",
            "doubao",
            "qwen",
            "lmstudio",
            "llamacpp",
            "sglang",
            "vllm",
            "osaurus",
            "telnyx",
            "groq",
            "mistral",
            "xai",
            "deepseek",
            "together",
            "fireworks",
            "novita",
            "perplexity",
            "cohere",
            "copilot",
            "kilocli",
            "nvidia",
            "astrai",
            "avian",
            "ovh",
        ];
        for name in canonical {
            assert!(
                create_model_provider(name, Some("test-key")).is_ok(),
                "Canonical model model_provider '{name}' should create successfully"
            );
        }
    }

    #[test]
    fn listed_model_providers_have_unique_canonical_ids() {
        let model_providers = list_model_providers();
        let mut canonical_ids = std::collections::HashSet::new();

        for model_provider in model_providers {
            assert!(
                canonical_ids.insert(model_provider.name),
                "Duplicate canonical model model_provider id: {}",
                model_provider.name
            );
        }
    }

    #[test]
    fn listed_model_providers_match_canonical_slots() {
        let listed: std::collections::BTreeSet<&str> =
            list_model_providers().iter().map(|p| p.name).collect();
        let canonical: std::collections::BTreeSet<&str> = canonical_model_provider_slots()
            .into_iter()
            .filter(|slot| !RETIRED_MODEL_PROVIDER_SLOTS.contains(slot))
            .collect();
        let missing: Vec<&&str> = canonical.difference(&listed).collect();
        let phantom: Vec<&&str> = listed.difference(&canonical).collect();
        assert!(
            missing.is_empty() && phantom.is_empty(),
            "list_model_providers() drift — missing display entries: {missing:?}; \
             phantom entries (no factory slot): {phantom:?}"
        );
    }

    #[test]
    fn listed_model_providers_are_constructible() {
        for model_provider in list_model_providers() {
            if model_provider.name == "azure" {
                continue;
            }
            // The custom slot requires a uri (no family-default endpoint);
            // covered by dedicated factory tests.
            if model_provider.name == "custom" {
                continue;
            }
            // ACP CLI providers deliberately refuse the daemon cwd as an
            // implicit trust boundary; a typed alias must provide
            // working_directory.
            if matches!(model_provider.name, "grok_cli" | "antigravity_cli") {
                continue;
            }
            let api_key = if model_provider.name == "hailo_ollama" {
                None
            } else {
                Some("provider-test-credential")
            };
            assert!(
                create_model_provider(model_provider.name, api_key).is_ok(),
                "Canonical model model_provider id should be constructible: {}",
                model_provider.name
            );
        }
    }

    // ── API error sanitization ───────────────────────────────

    #[test]
    fn tool_reasoning_rejection_detection_is_narrow() {
        let reported = r#"{"error":{"message":"Function tools with reasoning effort are not supported for this model.","param":"reasoning_effort"}}"#;
        assert!(rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            reported
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::UNAUTHORIZED,
            reported
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort value is unsupported"}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"function tools are not supported"}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort is not supported for this model"},"model":"tool-model"}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort is not supported for this model"},"request_id":"tool-call-123"}"#
        ));
        assert!(rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "Function tools with reasoning_effort are incompatible"
        ));
    }

    #[test]
    fn tool_reasoning_rejection_ignores_tool_substrings_in_identifiers() {
        // A bad-value error that merely names a model containing "tool" must
        // not be misread as a tools/reasoning capability conflict: retrying
        // would silently downgrade the operator's configured effort.
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort value 'xhigh' is unsupported for tool-model","param":"reasoning_effort"}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort is not allowed for model toolformer-v2","param":"reasoning_effort"}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort is not supported for deployment multi_tool_router","param":"reasoning_effort"}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort is not supported by toolkit","param":"reasoning_effort"}}"#
        ));

        // Genuine conflicts still match, including the plural token and
        // punctuation-adjacent forms.
        assert!(rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort is not supported when tools are provided","param":"reasoning_effort"}}"#
        ));
        assert!(rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort cannot be used with \"tools\".","param":"reasoning_effort"}}"#
        ));
    }

    #[test]
    fn tool_reasoning_rejection_requires_conflict_within_one_clause() {
        // Independent clauses of a compound error must not collectively
        // satisfy the predicate: neither clause below reports a relationship
        // between tools and reasoning effort, so retrying with
        // reasoning_effort "none" would silently downgrade the operator's
        // configured effort before the unrelated tools error propagates.
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort value is unsupported; tools must be an array"}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "reasoning_effort value is unsupported; tools must be an array"
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort value is invalid. Tools are not allowed for this endpoint."}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            "reasoning_effort is unsupported\ntools are not allowed"
        ));

        // The structured `param` field must not bridge clauses either: it is
        // message-global, so in a compound error it cannot supply the
        // reasoning signal for an unrelated tools clause — in either order.
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"tools are unsupported; reasoning_effort value is invalid","param":"reasoning_effort"}}"#
        ));
        assert!(!rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort value is invalid; tools are unsupported","param":"reasoning_effort"}}"#
        ));

        // A single-clause structured error may rely on `param` alone for the
        // reasoning signal.
        assert!(rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"tools are not supported at the requested effort","param":"reasoning_effort"}}"#
        ));

        // A genuine relationship stated in one clause still matches, even
        // when other clauses surround it.
        assert!(rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"The request was rejected. reasoning_effort cannot be used with tools. Remove one and retry."}}"#
        ));
        // A sentence-internal period (e.g. a version number) is not a clause
        // boundary.
        assert!(rejects_tools_with_reasoning_effort(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"reasoning_effort is not supported with tools for model gpt-4.1"}}"#
        ));
    }

    #[test]
    fn format_error_chain_includes_sources_and_sanitizes_output() {
        #[derive(Debug)]
        struct ChainError {
            message: &'static str,
            source: Option<Box<dyn std::error::Error + 'static>>,
        }

        impl std::fmt::Display for ChainError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", self.message)
            }
        }

        impl std::error::Error for ChainError {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.source.as_deref()
            }
        }

        let error = ChainError {
            message: "outer context",
            source: Some(Box::new(ChainError {
                message: "middle context",
                source: Some(Box::new(ChainError {
                    message: "inner source leaked sk-1234567890abcdef",
                    source: None,
                })),
            })),
        };

        let result = format_error_chain(&error);

        assert!(result.contains("outer context"));
        assert!(result.contains("middle context"));
        assert!(result.contains("inner source leaked [REDACTED]"));
        assert!(!result.contains("sk-1234567890abcdef"));
    }

    #[test]
    fn sanitize_scrubs_sk_prefix() {
        let input = "request failed: sk-1234567890abcdef";
        let out = sanitize_api_error(input);
        assert!(!out.contains("sk-1234567890abcdef"));
        assert!(out.contains("[REDACTED]"));
    }

    #[test]
    fn sanitize_scrubs_multiple_prefixes() {
        let input = "keys sk-abcdef xoxb-12345 xoxp-67890";
        let out = sanitize_api_error(input);
        assert!(!out.contains("sk-abcdef"));
        assert!(!out.contains("xoxb-12345"));
        assert!(!out.contains("xoxp-67890"));
    }

    #[test]
    fn sanitize_short_prefix_then_real_key() {
        let input = "error with sk- prefix and key sk-1234567890";
        let result = sanitize_api_error(input);
        assert!(!result.contains("sk-1234567890"));
        assert!(result.contains("[REDACTED]"));
    }

    #[test]
    fn sanitize_sk_proj_comment_then_real_key() {
        let input = "note: sk- then sk-proj-abc123def456";
        let result = sanitize_api_error(input);
        assert!(!result.contains("sk-proj-abc123def456"));
        assert!(result.contains("[REDACTED]"));
    }

    #[test]
    fn sanitize_keeps_bare_prefix() {
        let input = "only prefix sk- present";
        let result = sanitize_api_error(input);
        assert!(result.contains("sk-"));
    }

    #[test]
    fn sanitize_handles_json_wrapped_key() {
        let input = r#"{"error":"invalid key sk-abc123xyz"}"#;
        let result = sanitize_api_error(input);
        assert!(!result.contains("sk-abc123xyz"));
    }

    #[test]
    fn sanitize_handles_delimiter_boundaries() {
        let input = "bad token xoxb-abc123}; next";
        let result = sanitize_api_error(input);
        assert!(!result.contains("xoxb-abc123"));
        assert!(result.contains("};"));
    }

    #[test]
    fn sanitize_truncates_long_error() {
        let long = "a".repeat(600);
        let result = sanitize_api_error(&long);
        assert!(result.len() <= 503);
        assert!(result.ends_with("..."));
    }

    #[test]
    fn sanitize_truncates_after_scrub() {
        let input = format!("{} sk-abcdef123456 {}", "a".repeat(290), "b".repeat(290));
        let result = sanitize_api_error(&input);
        assert!(!result.contains("sk-abcdef123456"));
        assert!(result.len() <= 503);
    }

    #[test]
    fn sanitize_preserves_unicode_boundaries() {
        let input = format!("{} sk-abcdef123", "hello🙂".repeat(80));
        let result = sanitize_api_error(&input);
        assert!(std::str::from_utf8(result.as_bytes()).is_ok());
        assert!(!result.contains("sk-abcdef123"));
    }

    #[test]
    fn sanitize_scrubs_gemini_key_in_reqwest_url() {
        let key = "AIzaSyDUMMYKEYFORTESTINGONLY1234567890";
        let input = format!(
            "error sending request for url (https://127.0.0.1:1/v1beta/models/x:generateContent?key={key})"
        );
        let result = sanitize_api_error(&input);
        assert!(!result.contains(key), "key leaked: {result}");
        assert!(result.contains("generateContent"));
        assert!(!result.contains("?key="));
    }

    #[test]
    fn sanitize_scrubs_bare_gemini_key_prefix() {
        // An `AIza` key that appears outside a query string (e.g. a JSON body)
        // is still redacted by the prefix rule.
        let input = r#"{"error":"invalid api key AIzaSyABCDEF0123456789abcdefGHIJKLmnopqrs"}"#;
        let result = sanitize_api_error(input);
        assert!(!result.contains("AIzaSyABCDEF0123456789abcdefGHIJKLmnopqrs"));
        assert!(result.contains("[REDACTED]"));
    }

    #[test]
    fn sanitize_removes_complete_url_query_regardless_of_parameter_name() {
        let input =
            "GET HTTPS://api.example.com/v1/thing?region=us&access_token=hunter2secret failed";
        let result = sanitize_api_error(input);
        assert!(!result.contains("hunter2secret"), "{result}");
        assert!(!result.contains("region=us"), "{result}");
        assert!(result.contains("HTTPS://api.example.com/v1/thing"));
    }

    #[test]
    fn sanitize_removes_complete_url_fragment() {
        let input =
            "GET https://api.example.com/v1/models#access_token=fragment-secret-value failed";
        let result = sanitize_api_error(input);

        assert!(!result.contains("fragment-secret-value"), "{result}");
        assert!(!result.contains("#access_token="), "{result}");
        assert!(result.contains("https://api.example.com/v1/models"));
    }

    #[test]
    fn sanitize_removes_url_userinfo_and_query_credentials() {
        let input = "GET https://catalog-user:s3cr3t-password@api.example.com/v1/models?signature=signed-query-value failed";
        let result = sanitize_api_error(input);

        assert!(!result.contains("catalog-user"), "{result}");
        assert!(!result.contains("s3cr3t-password"), "{result}");
        assert!(!result.contains("signed-query-value"), "{result}");
        assert!(result.contains("https://[REDACTED]@api.example.com/v1/models"));
    }

    #[test]
    fn sanitize_scrubs_every_canonical_model_provider_key_prefix() {
        for (prefix, provider) in KEY_PREFIX_MODEL_PROVIDERS {
            let secret = format!("{prefix}syntheticSecretValue12345");
            let result = sanitize_api_error(&format!(
                "configured {provider} credential excerpt: {secret}"
            ));
            assert!(!result.contains(&secret), "{provider} key leaked: {result}");
            assert!(
                result.contains("[REDACTED]"),
                "{provider} key was not marked redacted: {result}"
            );
        }
    }

    #[test]
    fn sanitize_removes_query_values_containing_url_punctuation() {
        let secret = "abc,def'ghi(jkl)";
        let input = format!("GET https://api.example.com/v1/thing?api_key={secret} failed");
        let result = sanitize_api_error(&input);

        assert!(!result.contains(secret), "{result}");
        assert!(!result.contains("def'ghi(jkl)"), "{result}");
        assert!(result.contains("https://api.example.com/v1/thing"));
    }

    #[test]
    fn sanitize_leaves_non_url_key_value_text_unchanged() {
        let input = "playing monkey=banana in the query";
        let result = sanitize_api_error(input);
        assert_eq!(result, input);
    }

    #[test]
    fn sanitize_no_secret_no_change() {
        let input = "simple upstream timeout";
        let result = sanitize_api_error(input);
        assert_eq!(result, input);
    }

    #[test]
    fn scrub_github_personal_access_token() {
        let input = "auth failed with token ghp_abc123def456";
        let result = scrub_secret_patterns(input);
        assert_eq!(result, "auth failed with token [REDACTED]");
    }

    #[test]
    fn scrub_github_oauth_token() {
        let input = "Bearer gho_1234567890abcdef";
        let result = scrub_secret_patterns(input);
        assert_eq!(result, "Bearer [REDACTED]");
    }

    #[test]
    fn scrub_github_user_token() {
        let input = "token ghu_sessiontoken123";
        let result = scrub_secret_patterns(input);
        assert_eq!(result, "token [REDACTED]");
    }

    #[test]
    fn scrub_github_fine_grained_pat() {
        let input = "failed: github_pat_11AABBC_xyzzy789";
        let result = scrub_secret_patterns(input);
        assert_eq!(result, "failed: [REDACTED]");
    }

    // ── API key prefix pre-flight ───────────────────────────

    #[test]
    fn api_key_prefix_cross_provider_mismatch() {
        // Anthropic key used with openrouter
        assert_eq!(
            check_api_key_prefix("openrouter", "sk-ant-api03-xyz"),
            Some("anthropic")
        );
        // OpenRouter key used with anthropic
        assert_eq!(
            check_api_key_prefix("anthropic", "sk-or-v1-xyz"),
            Some("openrouter")
        );
        // Anthropic key used with openai
        assert_eq!(
            check_api_key_prefix("openai", "sk-ant-xyz"),
            Some("anthropic")
        );
        // Groq key used with openai
        assert_eq!(check_api_key_prefix("openai", "gsk_xyz"), Some("groq"));
    }

    #[test]
    fn api_key_prefix_correct_match() {
        assert_eq!(check_api_key_prefix("anthropic", "sk-ant-api03-xyz"), None);
        assert_eq!(check_api_key_prefix("openrouter", "sk-or-v1-xyz"), None);
        assert_eq!(check_api_key_prefix("openai", "sk-proj-xyz"), None);
        assert_eq!(check_api_key_prefix("groq", "gsk_xyz"), None);
    }

    #[test]
    fn api_key_prefix_unknown_provider_skips() {
        // Providers without known key formats should never flag a mismatch.
        assert_eq!(check_api_key_prefix("deepseek", "sk-ant-xyz"), None);
        assert_eq!(check_api_key_prefix("ollama", "anything"), None);
    }

    #[test]
    fn api_key_prefix_unknown_key_format_skips() {
        // Keys without a recognisable prefix should never flag a mismatch.
        assert_eq!(check_api_key_prefix("openai", "my-custom-key-123"), None);
        assert_eq!(check_api_key_prefix("anthropic", "some-random-key"), None);
    }

    #[test]
    fn api_key_prefix_mismatch_error_does_not_split_a_multibyte_key() {
        // `sk-ant-` is seven bytes, so an eight-byte cut lands inside the `é`.
        let Err(error) = create_model_provider("openai", Some("sk-ant-é-not-a-real-key")) else {
            panic!("an Anthropic-shaped key for OpenAI must be refused");
        };
        let message = error.to_string();
        assert!(
            message.contains("API key prefix mismatch: key \"sk-ant-...\""),
            "{message}"
        );
    }

    #[test]
    fn provider_runtime_options_default_has_empty_extra_headers() {
        let options = ModelProviderRuntimeOptions::default();
        assert!(options.extra_headers.is_empty());
    }

    #[test]
    fn provider_runtime_options_extra_headers_passed_through() {
        let mut extra_headers = std::collections::HashMap::new();
        extra_headers.insert("X-Title".to_string(), "zeroclaw".to_string());
        let options = ModelProviderRuntimeOptions {
            extra_headers,
            ..ModelProviderRuntimeOptions::default()
        };
        assert_eq!(options.extra_headers.len(), 1);
        assert_eq!(options.extra_headers.get("X-Title").unwrap(), "zeroclaw");
    }

    #[test]
    fn ollama_uses_resolved_url_from_runtime_options() {
        // V0.8.0: `ZEROCLAW_PROVIDER_URL` env-var override eradicated. Ollama
        // base URL flows through the typed alias's `api_url`/`uri` field which
        // pre-populates `provider_api_url` on `ModelProviderRuntimeOptions`.
        let model_provider =
            create_model_provider_with_url("ollama", None, Some("http://config-ollama:11434"));
        assert!(model_provider.is_ok());
    }

    // ── Per-alias provider_runtime_options resolution ──

    /// Build a `Config` with two `anthropic` aliases at different base_urls
    /// so the test can prove `provider_runtime_options_for_agent` selects
    /// the alias-specific entry via explicit `<type>.<alias>` resolution.
    fn config_with_two_anthropic_aliases() -> zeroclaw_config::schema::Config {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, AnthropicModelProviderConfig, Config, ModelProviderConfig,
        };
        let mut config = Config::default();
        let default_alias = AnthropicModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("claude-default".into()),
                api_key: Some("default-key".into()),
                uri: Some("https://api.default.example/v1/messages".into()),
                ..ModelProviderConfig::default()
            },
            ..Default::default()
        };
        let work_alias = AnthropicModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("claude-work".into()),
                api_key: Some("work-key".into()),
                uri: Some("https://work-proxy.example/v1/v1/anthropic/messages".into()),
                ..ModelProviderConfig::default()
            },
            ..Default::default()
        };
        config
            .providers
            .models
            .anthropic
            .insert("default".to_string(), default_alias);
        config
            .providers
            .models
            .anthropic
            .insert("work".to_string(), work_alias);
        let work_agent = AliasedAgentConfig {
            model_provider: "anthropic.work".into(),
            ..AliasedAgentConfig::default()
        };
        config.agents.insert("work_agent".to_string(), work_agent);
        let default_agent = AliasedAgentConfig {
            model_provider: "anthropic.default".into(),
            ..AliasedAgentConfig::default()
        };
        config
            .agents
            .insert("default_agent".to_string(), default_agent);
        config
    }

    #[test]
    fn provider_runtime_options_for_agent_resolves_alias_specific_uri() {
        let config = config_with_two_anthropic_aliases();
        let work = provider_runtime_options_for_agent(&config, "work_agent");
        let dflt = provider_runtime_options_for_agent(&config, "default_agent");

        assert_eq!(
            work.provider_api_url.as_deref(),
            Some("https://work-proxy.example/v1/v1/anthropic/messages"),
            "work agent must resolve to the work alias's full uri (with merged path)"
        );
        assert_eq!(
            dflt.provider_api_url.as_deref(),
            Some("https://api.default.example/v1/messages"),
            "default agent must resolve to the default alias's full uri (with merged path)"
        );
    }

    #[test]
    fn provider_runtime_options_for_agent_unknown_agent_returns_safe_defaults() {
        let config = config_with_two_anthropic_aliases();
        let opts = provider_runtime_options_for_agent(&config, "nonexistent");
        assert!(
            opts.provider_api_url.is_none(),
            "unknown agent must not silently inherit any configured provider; got `{:?}`",
            opts.provider_api_url
        );
    }

    #[test]
    fn ollama_alias_tuning_fields_populate_tuning_struct() {
        let alias = zeroclaw_config::schema::OllamaModelProviderConfig {
            num_ctx: Some(16384),
            num_predict: Some(4096),
            temperature_override: Some(0.5),
            ..zeroclaw_config::schema::OllamaModelProviderConfig::default()
        };

        let tuning = ollama::OllamaTuning::from_runtime_overrides(
            alias.num_ctx,
            alias.num_predict,
            alias.temperature_override,
        );
        assert_eq!(tuning.num_ctx, 16384);
        assert_eq!(tuning.num_predict, 4096);
        assert_eq!(tuning.temperature_override, Some(0.5));

        let provider = ollama::OllamaModelProvider::builder("test")
            .tuning(tuning)
            .build();
        assert_eq!(provider.tuning(), tuning);
    }

    #[test]
    fn ollama_alias_tuning_defaults_leave_temperature_override_unset() {
        let alias = zeroclaw_config::schema::OllamaModelProviderConfig::default();
        let tuning = ollama::OllamaTuning::from_runtime_overrides(
            alias.num_ctx,
            alias.num_predict,
            alias.temperature_override,
        );
        assert!(tuning.temperature_override.is_none());
        assert_eq!(tuning.num_ctx, ollama::OLLAMA_DEFAULT_NUM_CTX);
        assert_eq!(tuning.num_predict, ollama::OLLAMA_DEFAULT_NUM_PREDICT);
    }

    fn config_with_openai_alias() -> zeroclaw_config::schema::Config {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig,
        };
        let mut config = Config::default();
        let alias = OpenAIModelProviderConfig {
            base: ModelProviderConfig {
                api_key: Some("openai-alias-key".into()),
                model: Some("gpt-4o".into()),
                ..ModelProviderConfig::default()
            },
        };
        config
            .providers
            .models
            .openai
            .insert("alias".to_string(), alias);
        let agent = AliasedAgentConfig {
            model_provider: "openai.alias".into(),
            ..AliasedAgentConfig::default()
        };
        config.agents.insert("test_agent".to_string(), agent);
        config
    }

    #[test]
    fn routed_model_provider_omits_incomplete_staged_routes() {
        let config = config_with_openai_alias();
        let reliability = zeroclaw_config::schema::ReliabilityConfig::default();
        let routes = [
            zeroclaw_config::schema::ModelRouteConfig {
                hint: "staged".into(),
                model_provider: String::new(),
                model: String::new(),
                api_key: None,
            },
            zeroclaw_config::schema::ModelRouteConfig {
                hint: "ready".into(),
                model_provider: "openai.alias".into(),
                model: "gpt-4o".into(),
                api_key: None,
            },
        ];

        let (_, resolver) = create_routed_model_provider_with_options_and_resolver(
            &config,
            "openai.alias",
            Some("fallback-key"),
            None,
            &reliability,
            &routes,
            "gpt-4o",
            &ModelProviderRuntimeOptions::default(),
        )
        .expect("an incomplete staged route must not poison ready routes");

        assert!(!resolver.has_hint("staged"));
        assert!(resolver.has_hint("ready"));
    }

    #[test]
    fn config_derived_route_resolver_matches_the_routed_provider_resolver() {
        let config = config_with_openai_alias();
        let reliability = zeroclaw_config::schema::ReliabilityConfig::default();
        let routes = [
            zeroclaw_config::schema::ModelRouteConfig {
                hint: "staged".into(),
                model_provider: String::new(),
                model: String::new(),
                api_key: None,
            },
            zeroclaw_config::schema::ModelRouteConfig {
                hint: "fast".into(),
                model_provider: "openai.alias".into(),
                model: "gpt-4o-mini".into(),
                api_key: None,
            },
        ];
        for routes in [&routes[..], &[]] {
            let (_, built) = create_routed_model_provider_with_options_and_resolver(
                &config,
                "openai.alias",
                Some("fallback-key"),
                None,
                &reliability,
                routes,
                "gpt-4o",
                &ModelProviderRuntimeOptions::default(),
            )
            .expect("routed provider builds");
            let derived = model_route_resolver("openai.alias", routes, "gpt-4o");

            for selector in ["hint:fast", "hint:staged", "hint:missing", "gpt-4o"] {
                assert_eq!(
                    built.resolve(selector),
                    derived.resolve(selector),
                    "resolvers disagree on {selector} with {} routes",
                    routes.len()
                );
            }
            assert_eq!(
                built.configured_model_for_hint("fast"),
                derived.configured_model_for_hint("fast")
            );
        }
    }

    #[test]
    fn routed_model_provider_credential_precedence_uses_route_key_first() {
        let config = config_with_openai_alias();
        let reliability = zeroclaw_config::schema::ReliabilityConfig::default();
        let routes = [zeroclaw_config::schema::ModelRouteConfig {
            hint: "test".into(),
            model_provider: "openai.alias".into(),
            model: "gpt-4o".into(),
            api_key: Some("route-key".into()),
        }];

        let result = create_routed_model_provider_with_options(
            &config,
            "openai.alias",
            Some("fallback-key"),
            None,
            &reliability,
            &routes,
            "gpt-4o",
            &ModelProviderRuntimeOptions::default(),
        );

        assert!(
            result.is_ok(),
            "route-key should succeed: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn routed_model_provider_credential_precedence_uses_config_entry_key() {
        let config = config_with_openai_alias();
        let reliability = zeroclaw_config::schema::ReliabilityConfig::default();
        // Route has no api_key — should fall back to config entry key "openai-alias-key"
        let routes = [zeroclaw_config::schema::ModelRouteConfig {
            hint: "test".into(),
            model_provider: "openai.alias".into(),
            model: "gpt-4o".into(),
            api_key: None,
        }];

        let result = create_routed_model_provider_with_options(
            &config,
            "openai.alias",
            Some("fallback-key"),
            None,
            &reliability,
            &routes,
            "gpt-4o",
            &ModelProviderRuntimeOptions::default(),
        );

        assert!(
            result.is_ok(),
            "config-entry key should succeed: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn routed_model_provider_credential_precedence_falls_back_to_api_key_param() {
        let config = zeroclaw_config::schema::Config::default(); // no entry in config.models
        let reliability = zeroclaw_config::schema::ReliabilityConfig::default();
        // Neither route nor config entry has api_key — should use the param "fallback-key"
        let routes = [zeroclaw_config::schema::ModelRouteConfig {
            hint: "test".into(),
            model_provider: "openai".into(),
            model: "gpt-4o".into(),
            api_key: None,
        }];

        let result = create_routed_model_provider_with_options(
            &config,
            "openai",
            Some("fallback-key"),
            None,
            &reliability,
            &routes,
            "gpt-4o",
            &ModelProviderRuntimeOptions::default(),
        );

        assert!(
            result.is_ok(),
            "fallback-key should succeed: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn routed_model_provider_credential_skips_config_entry_for_non_dotted_name() {
        let config = zeroclaw_config::schema::Config::default();
        let reliability = zeroclaw_config::schema::ReliabilityConfig::default();
        // Non-dotted name "openai" — split_once('.') returns None, so config entry
        // lookup is skipped entirely. Falls back to api_key param.
        let routes = [zeroclaw_config::schema::ModelRouteConfig {
            hint: "test".into(),
            model_provider: "openai".into(),
            model: "gpt-4o".into(),
            api_key: None,
        }];

        let result = create_routed_model_provider_with_options(
            &config,
            "openai",
            Some("direct-key"),
            None,
            &reliability,
            &routes,
            "gpt-4o",
            &ModelProviderRuntimeOptions::default(),
        );

        assert!(
            result.is_ok(),
            "direct-key should succeed: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn routed_model_provider_fails_when_routed_provider_fallback_lacks_profile_credential() {
        use zeroclaw_config::schema::{
            Config, ModelProviderConfig, ModelRouteConfig, OpenAIModelProviderConfig,
            ReliabilityConfig,
        };

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "routed".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4.1".to_string()),
                    api_key: Some("route-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.bad",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "bad".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4.1-mini".to_string()),
                    ..Default::default()
                },
            },
        );
        let routes = [ModelRouteConfig {
            hint: "test".to_string(),
            model_provider: "openai.routed".to_string(),
            model: "gpt-4.1".to_string(),
            api_key: None,
        }];

        let result = create_routed_model_provider_with_options(
            &config,
            "openai.primary",
            Some("primary-key"),
            None,
            &ReliabilityConfig::default(),
            &routes,
            "gpt-4o",
            &ModelProviderRuntimeOptions::default(),
        );

        assert!(
            result.is_err(),
            "route provider fallback failures must not be silently ignored"
        );
        let message = result.err().unwrap().to_string();
        assert!(
            message.contains("openai.routed"),
            "error must name the routed provider that failed: {message}"
        );
        assert!(
            message.contains("openai.bad"),
            "error must preserve the failed fallback alias: {message}"
        );
    }

    #[test]
    fn dotted_alias_routes_openai_codex_via_requires_openai_auth() {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};

        // Use an intentionally arbitrary alias to prove the routing is alias-agnostic.
        let arbitrary_alias = "qwertfoozp";

        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            arbitrary_alias.to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    requires_openai_auth: true,
                    ..Default::default()
                },
            },
        );

        // Verify the alias-aware factory path sees `requires_openai_auth = true`
        // and routes to OpenAiCodexModelProvider. `dispatch_family_factory` is
        // called directly (no ReliableModelProvider wrapper) so `capabilities()`
        // reflects the inner provider's values.
        let result = factory::dispatch_family_factory(
            Some(&config),
            "openai",
            arbitrary_alias,
            None,
            None,
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_ok(),
            "codex alias construction should succeed: {}",
            result.err().unwrap()
        );
        assert!(
            result.unwrap().capabilities().native_tool_calling,
            "openai.{arbitrary_alias} with requires_openai_auth=true must route to \
             OpenAiCodexModelProvider (native_tool_calling=true), not the standard provider"
        );
    }

    #[test]
    fn resilient_alias_builds_with_fallback_chain() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback_models: vec!["gpt-4o-mini".to_string()],
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.backup",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "backup".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4.1".to_string()),
                    api_key: Some("backup-key".to_string()),
                    ..Default::default()
                },
            },
        );

        let reliability = zeroclaw_config::schema::ReliabilityConfig::default();
        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            None,
            None,
            &reliability,
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_ok(),
            "multi-alias fallback chain must build: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn resilient_alias_fails_when_resolved_fallback_lacks_profile_credential() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.backup",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "backup".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4.1".to_string()),
                    ..Default::default()
                },
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_err(),
            "missing fallback credential must fail loudly"
        );
        let err = result.err().unwrap();
        let message = err.to_string();
        assert!(
            message.contains("openai.backup"),
            "error must name resolved fallback alias: {message}"
        );
        assert!(
            message.contains("[providers.models.openai.backup]"),
            "error must name the profile to fix: {message}"
        );
        assert!(
            message.contains("api_key"),
            "error must name the credential field to set: {message}"
        );
    }

    #[test]
    fn resilient_alias_fails_when_resolved_fallback_uri_lacks_profile_credential() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.backup",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "backup".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4.1".to_string()),
                    kind: Some("openai-compatible".to_string()),
                    uri: Some("https://api.openai.com/v1".to_string()),
                    ..Default::default()
                },
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_err(),
            "uri and kind alone must not make a fallback auth-ready"
        );
        let message = result.err().unwrap().to_string();
        assert!(
            message.contains("openai.backup"),
            "error must name resolved fallback alias: {message}"
        );
        assert!(
            message.contains("[providers.models.openai.backup]"),
            "error must name the profile to fix: {message}"
        );
        assert!(
            message.contains("api_key"),
            "error must name the credential field to set: {message}"
        );
    }

    #[test]
    fn resilient_alias_fails_when_minimax_fallback_lacks_auth_source() {
        use zeroclaw_config::schema::{
            Config, MinimaxModelProviderConfig, ModelProviderConfig, OpenAIModelProviderConfig,
        };

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "minimax.backup",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.minimax.insert(
            "backup".to_string(),
            MinimaxModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("minimax-text-01".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_err(),
            "MiniMax fallback without api_key or oauth_refresh_token must fail loudly"
        );
        let message = result.err().unwrap().to_string();
        assert!(
            message.contains("minimax.backup"),
            "error must name resolved fallback alias: {message}"
        );
        assert!(
            message.contains("api_key"),
            "error must name the credential field to set: {message}"
        );
    }

    #[test]
    fn resilient_alias_fails_when_resolved_fallback_factory_fails() {
        use zeroclaw_config::schema::{Config, CustomModelProviderConfig, ModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            zeroclaw_config::schema::OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "custom.backup",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.custom.insert(
            "backup".to_string(),
            CustomModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("custom-model".to_string()),
                    ..Default::default()
                },
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_err(),
            "resolved fallback factory failure must abort build"
        );
        let err = result.err().unwrap();
        let message = err.to_string();
        assert!(
            message.contains("custom.backup"),
            "error must name resolved fallback alias: {message}"
        );
        assert!(
            message.contains("[providers.models.custom.backup]"),
            "error must name the profile to fix: {message}"
        );
        assert!(
            message.contains("uri"),
            "factory error must preserve the missing field detail: {message}"
        );
    }

    #[test]
    fn resilient_alias_fallback_to_retired_gemini_cli_reports_retirement() {
        use zeroclaw_config::schema::{Config, GeminiCliModelProviderConfig, ModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            zeroclaw_config::schema::OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "gemini_cli.old",
                    )],
                    ..Default::default()
                },
            },
        );
        config
            .providers
            .models
            .gemini_cli
            .insert("old".to_string(), GeminiCliModelProviderConfig::default());

        let message = match create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        ) {
            Ok(_) => panic!("a retired gemini_cli fallback must abort the build"),
            Err(e) => e.to_string(),
        };
        assert!(
            message.contains(zeroclaw_config::schema::GEMINI_CLI_PROVIDER_RETIRED),
            "error must carry the retirement migration message: {message}"
        );
        assert!(
            !message.contains("profile-resolved credential"),
            "a retired provider must not ask for credentials: {message}"
        );
    }

    #[test]
    fn resilient_alias_accepts_azure_identity_fallback_without_an_api_key() -> anyhow::Result<()> {
        use zeroclaw_config::schema::{AzureOpenAiAuthMethod, Config, ReliabilityConfig};

        let mut config: Config = toml::from_str(
            r#"
[providers.models.openai.primary]
model = "gpt-4o"
api_key = "synthetic-key"
fallback = ["azure.backup"]

[providers.models.azure.backup]
model = "gpt-4o"
resource = "example-resource"
deployment = "example-deployment"
auth_method = "managed_identity"
"#,
        )?;
        let build = |config: &Config| {
            create_resilient_model_provider_for_alias(
                config,
                "openai",
                "primary",
                Some("synthetic-key"),
                None,
                &ReliabilityConfig::default(),
                &ModelProviderRuntimeOptions::default(),
            )
        };
        assert!(build(&config).is_ok());

        config
            .providers
            .models
            .azure
            .get_mut("backup")
            .unwrap()
            .auth_method = AzureOpenAiAuthMethod::ApiKey;
        let error = build(&config).err().unwrap().to_string();
        assert!(error.contains("azure.backup") && error.contains("api_key"));
        Ok(())
    }

    #[test]
    fn resilient_alias_allows_openai_external_auth_fallback_without_api_key() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.codex",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "codex".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-5-codex".to_string()),
                    requires_openai_auth: true,
                    ..Default::default()
                },
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_ok(),
            "OpenAI external-auth fallbacks may intentionally omit api_key: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn resilient_alias_allows_xai_oauth_fallback_without_api_key() {
        use zeroclaw_config::schema::{
            Config, ModelProviderConfig, OpenAIModelProviderConfig, XaiModelProviderConfig,
        };

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "xai.oauth",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.xai.insert(
            "oauth".to_string(),
            XaiModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("grok-4.3".to_string()),
                    ..Default::default()
                },
            },
        );

        let temp = tempfile::tempdir().expect("temp zeroclaw dir");
        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions {
                zeroclaw_dir: Some(temp.path().to_path_buf()),
                ..Default::default()
            },
        );
        assert!(
            result.is_ok(),
            "xAI OAuth fallbacks may intentionally omit api_key: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn resilient_alias_allows_local_fallback_without_profile_api_key() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OllamaModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            zeroclaw_config::schema::OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("primary-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "ollama.local",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.ollama.insert(
            "local".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("llama3.2".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            Some("primary-key"),
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_ok(),
            "local fallback providers may intentionally omit api_key: {}",
            result.err().unwrap()
        );
    }

    #[test]
    fn resilient_alias_dangling_fallback_does_not_abort_build() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.ghost",
                    )],
                    ..Default::default()
                },
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "primary",
            None,
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_ok(),
            "a dangling fallback ref must be skipped, never abort the build"
        );
    }

    #[test]
    fn resilient_alias_cyclic_fallback_does_not_loop_or_abort() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "a".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("a-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.b",
                    )],
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "b".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4.1".to_string()),
                    api_key: Some("b-key".to_string()),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "openai.a",
                    )],
                    ..Default::default()
                },
            },
        );

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "a",
            None,
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_ok(),
            "a fallback cycle must be pruned, never loop or abort the build"
        );
    }

    #[test]
    fn provider_runtime_options_cross_family_no_leak() {
        // Two different provider families (openai and anthropic) each with
        // distinct max_tokens. Each agent resolves only its own provider's
        // options, so a different provider's max_tokens cannot leak across
        // agent boundaries.
        use zeroclaw_config::schema::{
            AliasedAgentConfig, AnthropicModelProviderConfig, Config, ModelProviderConfig,
            OpenAIModelProviderConfig,
        };

        let mut config = Config::default();

        // OpenAI alias with max_tokens = 16384.
        config.providers.models.openai.insert(
            "gpt".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("fake-openai-key-not-real".to_string()),
                    max_tokens: Some(16_384),
                    ..ModelProviderConfig::default()
                },
            },
        );

        // Anthropic alias with a different max_tokens.
        config.providers.models.anthropic.insert(
            "sonnet".to_string(),
            AnthropicModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("claude-sonnet-4".to_string()),
                    api_key: Some("fake-anthropic-key-not-real".to_string()),
                    max_tokens: Some(8_192),
                    ..ModelProviderConfig::default()
                },
                ..AnthropicModelProviderConfig::default()
            },
        );

        config.agents.insert(
            "openai_agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.gpt".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "anthropic_agent".to_string(),
            AliasedAgentConfig {
                model_provider: "anthropic.sonnet".into(),
                ..AliasedAgentConfig::default()
            },
        );

        let openai_opts = provider_runtime_options_for_agent(&config, "openai_agent");
        let anthropic_opts = provider_runtime_options_for_agent(&config, "anthropic_agent");

        assert_eq!(
            openai_opts.provider_max_tokens,
            Some(16_384),
            "openai agent must get its own max_tokens, not the anthropic provider's"
        );
        assert_eq!(
            anthropic_opts.provider_max_tokens,
            Some(8_192),
            "anthropic agent must get its own max_tokens, not the openai provider's"
        );
    }

    #[test]
    fn resilient_alias_deep_acyclic_fallback_does_not_overflow() {
        use zeroclaw_config::schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        let n = zeroclaw_config::providers::MAX_FALLBACK_DEPTH + 50;
        for i in 0..n {
            let fallback = if i + 1 < n {
                vec![zeroclaw_config::providers::ModelProviderRef::new(format!(
                    "openai.a{}",
                    i + 1
                ))]
            } else {
                vec![]
            };
            config.providers.models.openai.insert(
                format!("a{i}"),
                OpenAIModelProviderConfig {
                    base: ModelProviderConfig {
                        model: Some("gpt-4o".to_string()),
                        api_key: Some(format!("a{i}-key")),
                        fallback,
                        ..Default::default()
                    },
                },
            );
        }

        let result = create_resilient_model_provider_for_alias(
            &config,
            "openai",
            "a0",
            None,
            None,
            &zeroclaw_config::schema::ReliabilityConfig::default(),
            &ModelProviderRuntimeOptions::default(),
        );
        assert!(
            result.is_ok(),
            "a deep acyclic chain must be depth-capped, never overflow or abort the build"
        );
    }

    // ── Crusoe catalog / context-window boundary regression ────
    //
    // The bot review identified a missing boundary regression for the
    // Crusoe catalog and context-window discovery paths. Crusoe has
    // `MODELS_DEV_KEY = None`, so a configured credential forces the shared
    // native `/models` path. This test pins the response contract (id-shaped
    // entries, bearer auth, context_length field) so the three user-visible
    // paths — `list_models`, `list_models_with_pricing`, and
    // `fetch_context_window` — cannot silently drift.

    /// Redacted Crusoe-shaped `/v1/models` response fixture.
    /// Crusoe's Serverless Inference API returns OpenAI-compatible entries
    /// with an `id` field (not `name`) and a `context_length` field.
    const CRUSOE_MODELS_FIXTURE: &str = r#"{
        "object": "list",
        "data": [
            {
                "id": "deepseek-ai/DeepSeek-V4-Flash",
                "object": "model",
                "context_length": 1000000
            },
            {
                "id": "zai/GLM-5.2",
                "object": "model",
                "context_length": 256000
            },
            {
                "id": "nvidia/Nemotron-3-Super-120B-A12B",
                "object": "model",
                "context_length": 262000
            }
        ]
    }"#;

    /// Spawn a mock server that serves the Crusoe `/models` fixture and
    /// captures the Authorization header. Returns `(base_url, captured_auth)`.
    async fn spawn_crusoe_models_mock(
        fixture: &'static str,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Option<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{Router, routing::get};
        use tokio::net::TcpListener;

        let captured_auth = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let captured_for_route = std::sync::Arc::clone(&captured_auth);

        let app = Router::new().route(
            "/models",
            get(move |headers: axum::http::HeaderMap| {
                let captured = std::sync::Arc::clone(&captured_for_route);
                let body = fixture;
                async move {
                    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
                        captured.lock().unwrap().replace(auth.to_string());
                    }
                    axum::response::Response::builder()
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        (format!("http://{addr}"), captured_auth, server)
    }

    /// `list_models` must parse the `id` field from Crusoe's `/models`
    /// response and return sorted, deduplicated model IDs.
    #[tokio::test]
    async fn crusoe_list_models_parses_id_field_from_models_endpoint() {
        let (base_url, captured_auth, _server) =
            spawn_crusoe_models_mock(CRUSOE_MODELS_FIXTURE).await;

        let provider =
            create_model_provider_with_url("crusoe", Some("cr_test-key"), Some(&base_url))
                .expect("crusoe provider builds with mock URL");

        let models = provider
            .list_models()
            .await
            .expect("list_models succeeds against the mock /models endpoint");

        assert_eq!(
            models,
            vec![
                "deepseek-ai/DeepSeek-V4-Flash",
                "nvidia/Nemotron-3-Super-120B-A12B",
                "zai/GLM-5.2",
            ],
            "list_models must return the id-shaped entries sorted alphabetically"
        );

        // The credential must be sent as a bearer token.
        let auth = captured_auth.lock().unwrap().clone();
        assert_eq!(
            auth.as_deref(),
            Some("Bearer cr_test-key"),
            "Crusoe /models request must include the bearer auth header"
        );
    }

    /// `list_models_with_pricing` must parse the same `id` field and return
    /// `ModelInfo` entries. Crusoe's `/models` endpoint does not include
    /// pricing, so the `pricing` field should be `None`.
    #[tokio::test]
    async fn crusoe_list_models_with_parsing_parses_id_field() {
        let (base_url, _captured_auth, _server) =
            spawn_crusoe_models_mock(CRUSOE_MODELS_FIXTURE).await;

        let provider =
            create_model_provider_with_url("crusoe", Some("cr_test-key"), Some(&base_url))
                .expect("crusoe provider builds with mock URL");

        let models = provider
            .list_models_with_pricing()
            .await
            .expect("list_models_with_pricing succeeds against the mock /models endpoint");

        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "deepseek-ai/DeepSeek-V4-Flash",
                "nvidia/Nemotron-3-Super-120B-A12B",
                "zai/GLM-5.2",
            ],
            "list_models_with_pricing must return the same id-shaped entries"
        );
        // Crusoe's /models endpoint does not expose pricing data.
        assert!(
            models.iter().all(|m| m.pricing.is_none()),
            "pricing should be None when the /models response has no pricing field"
        );
    }

    /// `fetch_context_window` must match the configured model by `id` and
    /// extract the `context_length` field from the Crusoe `/models` response.
    #[tokio::test]
    async fn crusoe_fetch_context_window_extracts_context_length_by_id() {
        let (base_url, captured_auth, _server) =
            spawn_crusoe_models_mock(CRUSOE_MODELS_FIXTURE).await;

        let config = zeroclaw_config::schema::ModelProviderConfig {
            model: Some("deepseek-ai/DeepSeek-V4-Flash".to_string()),
            api_key: Some("cr_test-key".to_string()),
            uri: Some(base_url),
            ..Default::default()
        };

        let ctx = fetch_context_window("crusoe", &config)
            .await
            .expect("context window must be discovered from the mock /models response");

        assert_eq!(
            ctx, 1_000_000,
            "fetch_context_window must return the context_length for the matched model"
        );

        // The credential must be sent as a bearer token.
        let auth = captured_auth.lock().unwrap().clone();
        assert_eq!(
            auth.as_deref(),
            Some("Bearer cr_test-key"),
            "Crusoe context-window request must include the bearer auth header"
        );
    }

    /// `fetch_context_window` must return `None` when the configured model
    /// is not present in the `/models` response — the operator retains the
    /// fallback context window.
    #[tokio::test]
    async fn crusoe_fetch_context_window_returns_none_for_unknown_model() {
        let (base_url, _captured_auth, _server) =
            spawn_crusoe_models_mock(CRUSOE_MODELS_FIXTURE).await;

        let config = zeroclaw_config::schema::ModelProviderConfig {
            model: Some("nonexistent/model".to_string()),
            api_key: Some("cr_test-key".to_string()),
            uri: Some(base_url),
            ..Default::default()
        };

        let ctx = fetch_context_window("crusoe", &config).await;
        assert!(
            ctx.is_none(),
            "fetch_context_window must return None when the model is not in the /models response"
        );
    }

    /// `fetch_context_window` must also accept the `context_window` field
    /// name (some OpenAI-compatible providers use it instead of
    /// `context_length`).
    #[tokio::test]
    async fn crusoe_fetch_context_window_accepts_context_window_field_name() {
        let fixture = r#"{
            "object": "list",
            "data": [
                {
                    "id": "deepseek-ai/DeepSeek-V4-Flash",
                    "object": "model",
                    "context_window": 1000000
                }
            ]
        }"#;
        let (base_url, _captured_auth, _server) = spawn_crusoe_models_mock(fixture).await;

        let config = zeroclaw_config::schema::ModelProviderConfig {
            model: Some("deepseek-ai/DeepSeek-V4-Flash".to_string()),
            api_key: Some("cr_test-key".to_string()),
            uri: Some(base_url),
            ..Default::default()
        };

        let ctx = fetch_context_window("crusoe", &config)
            .await
            .expect("context window must be discovered via the context_window field");

        assert_eq!(
            ctx, 1_000_000,
            "fetch_context_window must accept the context_window field name"
        );
    }
}

/// Attempt to fetch context window from provider's /models endpoint.
/// Returns `None` on any failure (network, parsing, missing field) — caller uses fallback.
///
/// Which families are asked, and how each authenticates, is [derived from the
/// family registry](crate::factory::family_model_context_catalog_auth), not
/// listed here. It used to be listed here, and that was the defect:
/// `together | groq | fireworks | deepinfra | hyperbolic | anyscale | novita
/// | nebius` was eight names maintained by hand, so a family that also serves
/// this catalog silently fell through to `None` and its operators kept the
/// unconfigured 32,000-token fallback with nothing failing to say so. A
/// family now declares the fact beside its own spec, where the person adding
/// the family is looking.
///
/// Eligibility is per-family and opt-in, never inferred from chat-wire
/// compatibility: speaking the OpenAI-compatible chat protocol says nothing
/// about whether `GET {base}/models` exists, what shape it returns, or
/// whether the stored credential can be presented to it as-is.
///
/// `None` means *unknown*: the caller must leave the setting unset rather
/// than substitute a value. An unset context window and a fabricated default
/// are different states and must stay distinguishable downstream.
pub async fn fetch_context_window(
    provider_type: &str,
    config: &zeroclaw_config::schema::ModelProviderConfig,
) -> Option<usize> {
    // OpenRouter keeps a dedicated path: it publishes a different catalog at a
    // different shape, so it is not the OpenAI-compatible `/models` reader.
    if provider_type == "openrouter" {
        return fetch_openrouter_context_window(config).await;
    }
    fetch_openai_compatible_context_window(provider_type, config).await
}

async fn fetch_openrouter_context_window(
    config: &zeroclaw_config::schema::ModelProviderConfig,
) -> Option<usize> {
    let client = reqwest::Client::new();
    let url = openrouter_context_window_url(config);
    let resp = client
        .get(url.as_ref())
        .send()
        .await
        .ok()?
        .json::<serde_json::Value>()
        .await
        .ok()?;
    let model = config.model.as_deref().unwrap_or("");
    resp["data"]
        .as_array()?
        .iter()
        .find(|m| m["id"].as_str() == Some(model))?["context_length"]
        .as_u64()
        .map(|v| v as usize)
}

fn openrouter_context_window_url(
    config: &zeroclaw_config::schema::ModelProviderConfig,
) -> std::borrow::Cow<'_, str> {
    config
        .uri
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "<unset>")
        .map_or_else(
            || std::borrow::Cow::Owned(openrouter::endpoint_url("models")),
            std::borrow::Cow::Borrowed,
        )
}

/// Build the `GET {base}/models` request context-window discovery issues.
///
/// The only place discovery attaches a credential. `auth` comes from the
/// family registry and is applied by
/// [`crate::compatible::apply_auth_to_request`] — the same function this
/// family's chat requests use — so discovery presents the stored value the
/// way the rest of the family already does, rather than inventing a second
/// convention. A plain `bearer_auth()` here would send a `ZhipuJwt` family's
/// long-lived `id.secret` verbatim.
///
/// `Err` when the stored credential cannot be turned into a header, in which
/// case no probe is built. `provider_type` names the family in that refusal
/// record: discovery runs outside any per-provider span, so it has to carry
/// its own attribution.
fn context_catalog_request(
    client: &reqwest::Client,
    base_url: &str,
    auth: &crate::compatible::AuthStyle,
    api_key: Option<&str>,
    provider_type: &str,
) -> anyhow::Result<reqwest::RequestBuilder> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    crate::compatible::apply_auth_to_request(
        client.get(&url),
        auth,
        api_key.filter(|s| !s.is_empty() && *s != "<unset>"),
        provider_type,
    )
}

/// Read a per-model context window from a family's OpenAI-compatible
/// `GET {base}/models` catalog.
///
/// Answers `None` immediately — before resolving a URL or touching the
/// network — for any family that has not declared a catalog auth policy in
/// the registry. That declaration is the family's statement both that this
/// endpoint exists in this shape and that the stored credential can be
/// presented to it, so an undeclared family is never probed and its
/// credential is never read.
async fn fetch_openai_compatible_context_window(
    provider_type: &str,
    config: &zeroclaw_config::schema::ModelProviderConfig,
) -> Option<usize> {
    let auth = crate::factory::family_model_context_catalog_auth(provider_type)?;
    let client = reqwest::Client::new();
    let default_uri = default_model_provider_url(provider_type);
    let base_url = config
        .uri
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "<unset>")
        .or(default_uri)
        .unwrap_or("");
    let resp = context_catalog_request(
        &client,
        base_url,
        &auth,
        config.api_key.as_deref(),
        provider_type,
    )
    .ok()?
    .send()
    .await
    .ok()?
    .json::<serde_json::Value>()
    .await
    .ok()?;
    let model = config.model.as_deref().unwrap_or("");
    let model_entry = resp["data"]
        .as_array()?
        .iter()
        .find(|m| m["id"].as_str() == Some(model))?;
    model_entry
        .get("context_length")
        .or_else(|| model_entry.get("context_window"))
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
}

#[cfg(test)]
mod context_window_discovery_tests {
    use super::*;
    use axum::{Router, extract::State, http::HeaderMap, routing::get};
    use std::sync::{Arc, Mutex};
    use zeroclaw_config::schema::ModelProviderConfig;

    /// Every `GET /models` request the discovery path made, as
    /// `(path, Authorization header or "<none>")`.
    type Capture = Arc<Mutex<Vec<(String, String)>>>;

    /// A live-shaped OpenAI-compatible catalog: `data[]` of `{id, context_length}`
    /// alongside entries this reader must skip. Modelled on what the families in
    /// the historical probe list return, including the sibling `context_window`
    /// spelling and an entry that publishes no window at all.
    fn catalog_body() -> serde_json::Value {
        serde_json::json!({
            "object": "list",
            "data": [
                {"id": "other/model-a", "object": "model", "context_length": 8_192},
                {"id": "target/model", "object": "model", "context_length": 131_072},
                {"id": "spelled/context-window", "object": "model", "context_window": 65_536},
                {"id": "windowless/model", "object": "model"},
            ]
        })
    }

    async fn serve_catalog(capture: Capture) -> (String, tokio::task::JoinHandle<()>) {
        async fn handler(
            State(capture): State<Capture>,
            uri: axum::http::Uri,
            headers: HeaderMap,
        ) -> axum::Json<serde_json::Value> {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<none>")
                .to_string();
            capture
                .lock()
                .expect("capture lock poisoned")
                .push((uri.path().to_string(), auth));
            axum::Json(catalog_body())
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test catalog server");
        let addr = listener.local_addr().expect("test catalog server addr");
        let app = Router::new()
            .route("/models", get(handler))
            .with_state(capture);
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve test catalog");
        });
        (format!("http://{addr}"), server)
    }

    fn alias_config(base_url: &str, model: &str, api_key: Option<&str>) -> ModelProviderConfig {
        ModelProviderConfig {
            model: Some(model.to_string()),
            uri: Some(base_url.to_string()),
            api_key: api_key.map(str::to_string),
            ..Default::default()
        }
    }

    /// The families the hand-written probe list named. Discovery must keep
    /// working for every one of them, end to end: request `GET {uri}/models`,
    /// match `data[].id` against the configured model, read `context_length`.
    const HISTORICALLY_PROBED_FAMILIES: [&str; 8] = [
        "together",
        "groq",
        "fireworks",
        "deepinfra",
        "hyperbolic",
        "anyscale",
        "novita",
        "nebius",
    ];

    #[tokio::test]
    async fn historically_probed_families_read_a_live_shaped_catalog() {
        let capture: Capture = Arc::new(Mutex::new(Vec::new()));
        let (base_url, server) = serve_catalog(Arc::clone(&capture)).await;

        for family in HISTORICALLY_PROBED_FAMILIES {
            let config = alias_config(&base_url, "target/model", Some("sk-live-key"));
            assert_eq!(
                fetch_context_window(family, &config).await,
                Some(131_072),
                "{family} must still read its context window from a live-shaped catalog"
            );
        }

        let seen = capture.lock().expect("capture lock poisoned").clone();
        assert_eq!(
            seen.len(),
            HISTORICALLY_PROBED_FAMILIES.len(),
            "each family must issue exactly one catalog request: {seen:?}"
        );
        for (path, auth) in &seen {
            assert_eq!(path, "/models", "catalog is read from GET {{base}}/models");
            assert_eq!(
                auth, "Bearer sk-live-key",
                "a bearer-auth family sends its key unchanged"
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn catalog_reader_accepts_the_context_window_spelling_and_stays_none_without_one() {
        let capture: Capture = Arc::new(Mutex::new(Vec::new()));
        let (base_url, server) = serve_catalog(Arc::clone(&capture)).await;

        assert_eq!(
            fetch_context_window(
                "together",
                &alias_config(&base_url, "spelled/context-window", Some("sk-live-key"))
            )
            .await,
            Some(65_536),
            "the sibling `context_window` spelling is read too"
        );
        assert_eq!(
            fetch_context_window(
                "together",
                &alias_config(&base_url, "windowless/model", Some("sk-live-key"))
            )
            .await,
            None,
            "a catalog entry with no window stays unknown, never a fabricated default"
        );
        assert_eq!(
            fetch_context_window(
                "together",
                &alias_config(&base_url, "absent/model", Some("sk-live-key"))
            )
            .await,
            None,
            "a model the catalog does not list stays unknown"
        );
        server.abort();
    }

    /// Z.AI and GLM store their credential as `id.secret` and mint a
    /// short-lived HMAC JWT from it per request. A catalog probe that attached
    /// the stored value with plain bearer auth would put the long-lived secret
    /// on the wire, so neither family is declared probeable and discovery must
    /// return before it builds a request at all.
    ///
    /// What this asserts is that exclusion: no request reaches the server. It
    /// is not a claim about every route those providers take elsewhere.
    #[tokio::test]
    async fn zhipu_jwt_families_are_excluded_before_a_catalog_request_is_built() {
        let capture: Capture = Arc::new(Mutex::new(Vec::new()));
        let (base_url, server) = serve_catalog(Arc::clone(&capture)).await;

        for family in ["zai", "glm"] {
            let config = alias_config(&base_url, "target/model", Some("keyid.longlivedsecret"));
            assert_eq!(
                fetch_context_window(family, &config).await,
                None,
                "{family} must not be probed by the generic catalog reader"
            );
        }

        let seen = capture.lock().expect("capture lock poisoned").clone();
        assert!(
            seen.is_empty(),
            "no catalog request may be made for a JWT-auth family: {seen:?}"
        );
        server.abort();
    }

    /// The defence behind the exclusion above. Should a JWT-auth family ever
    /// be opted in, the discovery request must still carry a minted JWT and
    /// not the stored secret — because discovery builds its request with the
    /// family's own declared auth style rather than a hard-coded bearer.
    ///
    /// This drives the real request builder,
    /// [`super::context_catalog_request`], with Z.AI's and GLM's actual
    /// declared [`CompatFamilySpec::AUTH`], and reads what arrived on the
    /// wire.
    #[tokio::test]
    async fn a_zhipu_jwt_probe_would_send_a_minted_jwt_not_the_stored_secret() {
        use crate::factory::CompatFamilySpec;
        use base64::engine::{Engine, general_purpose::URL_SAFE_NO_PAD};
        use zeroclaw_config::schema::{GlmModelProviderConfig, ZaiModelProviderConfig};

        const STORED: &str = "keyid.longlivedsecret";

        let capture: Capture = Arc::new(Mutex::new(Vec::new()));
        let (base_url, server) = serve_catalog(Arc::clone(&capture)).await;
        let client = reqwest::Client::new();

        for (family, auth) in [
            ("zai", <ZaiModelProviderConfig as CompatFamilySpec>::AUTH),
            ("glm", <GlmModelProviderConfig as CompatFamilySpec>::AUTH),
        ] {
            assert!(
                matches!(auth, crate::compatible::AuthStyle::ZhipuJwt),
                "{family} is expected to use credential-transforming auth"
            );
            super::context_catalog_request(&client, &base_url, &auth, Some(STORED), family)
                .expect("a well-formed stored credential mints and builds a probe")
                .send()
                .await
                .expect("catalog probe should reach the test server");
        }

        let seen = capture.lock().expect("capture lock poisoned").clone();
        assert_eq!(seen.len(), 2, "one probe per family: {seen:?}");
        for (path, auth_header) in &seen {
            assert_eq!(path, "/models");
            let token = auth_header
                .strip_prefix("Bearer ")
                .unwrap_or_else(|| panic!("expected a bearer-carried JWT, got {auth_header:?}"));
            assert_ne!(
                token, STORED,
                "the long-lived stored secret must never be the token"
            );
            assert!(
                !auth_header.contains("longlivedsecret"),
                "the stored secret must not appear anywhere in the header: {auth_header:?}"
            );
            let segments: Vec<&str> = token.split('.').collect();
            assert_eq!(
                segments.len(),
                3,
                "a JWT has header.payload.signature: {token:?}"
            );
            let payload = URL_SAFE_NO_PAD
                .decode(segments[1])
                .expect("JWT payload should be base64url");
            let payload: serde_json::Value =
                serde_json::from_slice(&payload).expect("JWT payload should be JSON");
            assert_eq!(
                payload["api_key"].as_str(),
                Some("keyid"),
                "the JWT carries only the key id, never the secret half"
            );
            assert!(
                payload.get("exp").is_some(),
                "the minted token is short-lived: {payload}"
            );
        }
        server.abort();
    }

    /// A `ZhipuJwt` credential that is not `id.secret` cannot be minted into a
    /// token. Refusing is the security property: the alternative — sending the
    /// stored value as a plain bearer token — is exactly the leak the
    /// exclusion above exists to prevent, and it would also be a request that
    /// could only ever be rejected upstream.
    ///
    /// Wire-level: nothing at all reaches the server, so the stored value
    /// cannot have left the client in any form.
    #[tokio::test]
    async fn a_malformed_zhipu_credential_builds_no_probe_at_all() {
        const MALFORMED: &str = "no-dot-separator-here";

        let capture: Capture = Arc::new(Mutex::new(Vec::new()));
        let (base_url, server) = serve_catalog(Arc::clone(&capture)).await;
        let client = reqwest::Client::new();

        let refusal = super::context_catalog_request(
            &client,
            &base_url,
            &crate::compatible::AuthStyle::ZhipuJwt,
            Some(MALFORMED),
            "zai",
        )
        .expect_err("a credential that cannot be minted must not produce a request");

        assert!(
            !refusal.to_string().contains(MALFORMED),
            "the refusal must not quote the stored credential: {refusal}"
        );
        assert!(
            refusal.to_string().contains("zai"),
            "the refusal must name the family discovery was probing: {refusal}"
        );

        let seen = capture.lock().expect("capture lock poisoned").clone();
        assert!(
            seen.is_empty(),
            "no request may leave the client for a credential that cannot be minted: {seen:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn run_blocking_http_safely_builds_and_drops_blocking_client_on_current_thread_runtime() {
        let status = super::run_blocking_http_safely(|| {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(1))
                .build();
            client.is_ok()
        });
        assert!(status);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_blocking_http_safely_builds_and_drops_blocking_client_on_multithread_runtime() {
        let status = super::run_blocking_http_safely(|| {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(1))
                .build();
            client.is_ok()
        });
        assert!(status);
    }

    /// The Qwen endpoint override is process-wide; these tests take turns.
    static QWEN_TOKEN_ENDPOINT_LOCK: Mutex<()> = Mutex::new(());

    /// A one-shot token endpoint on its own OS thread, so it answers whatever
    /// the test runtime is doing. Yields the request it received.
    fn qwen_token_endpoint_once() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/oauth2/token", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap();
                }
                request.push_str(&line);
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).unwrap();
            request.push_str(&String::from_utf8_lossy(&body));
            let reply = r#"{"access_token":"refreshed-access","refresh_token":"rotated-refresh","expires_in":3600}"#;
            write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            request
        });
        (url, server)
    }

    /// Calls the real Qwen refresh helper from the test's runtime thread, the
    /// way a provider factory does when it runs on an async worker.
    fn refresh_qwen_from_the_runtime_thread() {
        let _lock = QWEN_TOKEN_ENDPOINT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (url, server) = qwen_token_endpoint_once();
        let _reset = scopeguard::guard((), |()| super::set_qwen_oauth_endpoint_for_test(None));
        super::set_qwen_oauth_endpoint_for_test(Some(url));

        let refreshed = super::refresh_qwen_oauth_access_token("old-refresh", "client-id")
            .expect("the refresh must complete on a runtime thread");

        assert_eq!(refreshed.access_token.as_deref(), Some("refreshed-access"));
        assert_eq!(refreshed.refresh_token.as_deref(), Some("rotated-refresh"));
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /oauth2/token "), "{request}");
        assert!(request.contains("grant_type=refresh_token"), "{request}");
        assert!(request.contains("refresh_token=old-refresh"), "{request}");
    }

    #[tokio::test]
    async fn qwen_oauth_refresh_completes_on_a_current_thread_runtime() {
        refresh_qwen_from_the_runtime_thread();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn qwen_oauth_refresh_completes_on_a_multi_thread_runtime() {
        refresh_qwen_from_the_runtime_thread();
    }
}

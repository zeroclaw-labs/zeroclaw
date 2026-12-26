pub mod live;

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::time::Duration;

use crate::transport::HttpTransportConfig;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::{
    header::HeaderValue,
    multipart::{Form, Part},
};

use zeroclaw_api::asr::AsrProvider;
use zeroclaw_api::capability::Capability;
use zeroclaw_config::provider_registry::{
    ModelDefinition, Override, ProviderConnection, ResolvedAsr,
};
#[cfg(test)]
use zeroclaw_config::providers::TranscriptionProviders;
use zeroclaw_config::schema::Config;
#[cfg(test)]
use zeroclaw_config::schema::TranscriptionConfig;

/// Maximum upload size accepted by most Whisper-compatible APIs (25 MB).
const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;

/// Request timeout for transcription API calls (seconds).
const TRANSCRIPTION_TIMEOUT_SECS: u64 = 120;

fn transcription_timeout(policy: &Option<Override<NonZeroU64>>) -> Option<Duration> {
    match policy {
        Some(Override::Set(value)) => Some(Duration::from_secs(value.get())),
        Some(Override::Clear) => None,
        None => Some(Duration::from_secs(TRANSCRIPTION_TIMEOUT_SECS)),
    }
}

fn apply_transcription_timeout(
    request: reqwest::RequestBuilder,
    policy: &Option<Override<NonZeroU64>>,
) -> reqwest::RequestBuilder {
    match transcription_timeout(policy) {
        Some(timeout) => request.timeout(timeout),
        None => request,
    }
}

const GOOGLE_STT_ENDPOINT: &str = "https://speech.googleapis.com/v1/speech:recognize";
const GOOGLE_API_KEY_HEADER: &str = "x-goog-api-key";

/// Canonical construction input for HTTP transcription protocols. The
/// connection resolver has already selected endpoint, authentication, headers
/// and timeout policy; protocol adapters only consume this value.
#[derive(Clone)]
pub(crate) struct AsrProviderConfig {
    pub transport: HttpTransportConfig,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub language: Option<String>,
    pub initial_prompt: Option<String>,
}

impl AsrProviderConfig {
    pub fn from_resolved(resolved: &ResolvedAsr<'_>) -> anyhow::Result<Self> {
        Ok(Self {
            transport: HttpTransportConfig::from_connection(
                resolved.selection.connection,
                resolved.request_timeout_secs.clone(),
            )?,
            endpoint: resolved.endpoint.clone(),
            model: resolved
                .selection
                .model
                .upstream_model()
                .map(ToOwned::to_owned),
            language: asr_override(&resolved.options.language),
            initial_prompt: asr_override(&resolved.options.initial_prompt),
        })
    }

    fn endpoint(&self) -> Result<String> {
        self.endpoint
            .clone()
            .map(Ok)
            .unwrap_or_else(|| self.transport.endpoint("audio/transcriptions"))
    }
}

// ── Audio utilities ─────────────────────────────────────────────

/// Map file extension to MIME type for Whisper-compatible transcription APIs.
/// Canonical accepted-extension predicate — channels reuse this instead of
/// keeping their own copy of the accepted set.
pub fn mime_for_audio(extension: &str) -> Option<&'static str> {
    match extension.to_ascii_lowercase().as_str() {
        "flac" => Some("audio/flac"),
        "mp3" | "mpeg" | "mpga" => Some("audio/mpeg"),
        "mp4" | "m4a" => Some("audio/mp4"),
        "ogg" | "oga" => Some("audio/ogg"),
        "opus" => Some("audio/opus"),
        "wav" => Some("audio/wav"),
        "webm" => Some("audio/webm"),
        _ => None,
    }
}

/// Canonical MIME → accepted-extension mapping, the inverse of
/// `mime_for_audio`. `None` when the MIME does not map to a format
/// `resolve_audio_format` accepts. Codec parameters (e.g.
/// "audio/ogg; codecs=opus") are stripped before matching.
pub fn extension_for_audio_mime(mime: &str) -> Option<&'static str> {
    let mime = mime.split(';').next().unwrap_or(mime).trim();
    match mime.to_ascii_lowercase().as_str() {
        "audio/flac" => Some("flac"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/ogg" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/wav" => Some("wav"),
        "audio/webm" => Some("webm"),
        _ => None,
    }
}

/// Normalize audio filename for Whisper-compatible APIs.
/// Groq validates the filename extension — `.oga` (Opus-in-Ogg) is not in
/// its accepted list, so we rewrite it to `.ogg`.
fn normalize_audio_filename(file_name: &str) -> String {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("oga") => format!("{stem}.ogg"),
        _ => file_name.to_string(),
    }
}

/// Resolve MIME type and normalize filename from extension.
/// No size check — callers enforce their own limits.
fn resolve_audio_format(file_name: &str) -> Result<(String, &'static str)> {
    let normalized_name = normalize_audio_filename(file_name);
    let extension = normalized_name
        .rsplit_once('.')
        .map(|(_, e)| e)
        .unwrap_or("");
    let mime = mime_for_audio(extension).ok_or_else(|| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"extension": extension})),
            "transcription: unsupported audio format"
        );
        // The same bytes fail this check deterministically: payload-specific,
        // terminal, safe to acknowledge upstream.
        anyhow::Error::from(TranscriptionError::permanent(format!(
            "Unsupported audio format '.{extension}'. \
             accepted: flac, mp3, mp4, mpeg, mpga, m4a, ogg, opus, wav, webm"
        )))
    })?;
    Ok((normalized_name, mime))
}

/// Validate audio data and resolve MIME type from file name.
/// Enforces the 25 MB cloud API cap. Returns `(normalized_filename, mime_type)` on success.
pub(crate) fn validate_audio(audio_data: &[u8], file_name: &str) -> Result<(String, &'static str)> {
    if audio_data.len() > MAX_AUDIO_BYTES {
        return Err(TranscriptionError::permanent(format!(
            "Audio file too large ({} bytes, max {MAX_AUDIO_BYTES})",
            audio_data.len()
        ))
        .into());
    }
    resolve_audio_format(file_name)
}

// ── Failure classification ──────────────────────────────────────

/// Whether retrying a failed transcription with the *same* audio payload can
/// ever succeed.
///
/// Channels that acknowledge vendor updates (Telegram long polling) must not
/// retry a rejection that is terminal for this audio: the update pins the
/// acknowledgement offset and head-of-line blocks every later message.
/// Classification is deliberately conservative - the same rule the
/// Telegram `getFile` classifier follows: only a substantiated,
/// payload-specific terminal rejection is `Permanent`. Credential,
/// configuration, rate-limit, and service-availability failures stay
/// `Transient`, because retrying a recoverable failure is safe while
/// skipping a recoverable one loses a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptionFailure {
    /// Retrying the same audio may succeed: transport failure, timeout,
    /// 408/429/5xx, 401/403 credentials, unrecognised or state-dependent 4xx,
    /// malformed vendor response, unclassified error.
    Transient,
    /// Retrying the same audio can never succeed: the vendor or the local
    /// pre-flight validation rejected *this payload* - over the size limit
    /// (413 or a local byte cap) or in an unsupported format (415 or a local
    /// extension check). Safe to acknowledge and move past.
    Permanent,
}

/// A transcription failure carrying its retry classification.
///
/// Providers return this inside the `anyhow` chain so channels can recover
/// the classification with [`failure_kind`] and choose between acknowledging
/// the update and retrying it.
#[derive(Debug)]
pub(crate) struct TranscriptionError {
    /// Retry classification read back with [`failure_kind`]; only compiled
    /// when a channel that acknowledges vendor updates consumes it.
    kind: TranscriptionFailure,
    message: String,
}

impl TranscriptionError {
    fn permanent(message: impl Into<String>) -> Self {
        Self {
            kind: TranscriptionFailure::Permanent,
            message: message.into(),
        }
    }

    /// Build a classified error from an HTTP status (see
    /// [`classify_transcription_http_status`]).
    fn from_status(status: reqwest::StatusCode, message: impl Into<String>) -> Self {
        Self {
            kind: classify_transcription_http_status(status),
            message: message.into(),
        }
    }

    /// Explicitly retryable error for steps that do NOT carry the raw audio
    /// payload. A 413/415 on an AssemblyAI `create`/`poll` JSON request is a
    /// metadata-level failure, not a payload rejection: classifying it as
    /// permanent would acknowledge and drop the audio on a transient fault.
    fn transient(message: impl Into<String>) -> Self {
        Self {
            kind: TranscriptionFailure::Transient,
            message: message.into(),
        }
    }
}

/// Extract an operator-readable detail string from a failed transcription
/// HTTP response WITHOUT assuming the body is JSON.
///
/// Upstream proxies, CDNs, and gateways answer 413/415 with plain-text or
/// HTML error pages; attempting `resp.json()` first would fail with an
/// untyped parse error and misclassify a permanent payload rejection as a
/// retryable transient one. When the body happens to be JSON, pull the
/// vendor error message out of it; otherwise keep the raw body text. Either
/// way the detail is capped: error pages can be arbitrarily large, and this
/// string only exists for the log line and the operator.
async fn error_body_detail(resp: reqwest::Response) -> String {
    const MAX_ERROR_DETAIL_CHARS: usize = 512;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let trimmed = body.trim();
    let message = serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|value| {
            value["err_msg"]
                .as_str()
                .or_else(|| value["error"].as_str())
                .or_else(|| value["error"]["message"].as_str())
                .map(str::to_string)
        })
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| trimmed.to_string());
    let message: String = message.chars().take(MAX_ERROR_DETAIL_CHARS).collect();
    format!("{status}: {message}")
}

impl std::fmt::Display for TranscriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TranscriptionError {}

/// Classify an HTTP status from a transcription endpoint.
///
/// Only 413 (Payload Too Large) and 415 (Unsupported Media Type) are
/// substantiated payload-specific terminal rejections: the same bytes will
/// be rejected again no matter how often they are resent. A blanket 4xx rule
/// would also swallow credential (401/403), rate-limit (409/425/429), and
/// ambiguous 400/404/422 responses that may resolve once the operator fixes
/// the deployment - exactly the distinction the acknowledgement contract
/// requires. Everything
/// unrecognised stays transient and is retried instead.
fn classify_transcription_http_status(status: reqwest::StatusCode) -> TranscriptionFailure {
    match status.as_u16() {
        413 | 415 => TranscriptionFailure::Permanent,
        _ => TranscriptionFailure::Transient,
    }
}

/// Recover the retry classification from a transcription error chain.
///
/// Defaults to `Transient` when no `TranscriptionError` is in the chain:
/// absence of evidence is not evidence of permanence, so transport errors,
/// timeouts, and legacy plain-string failures all stay retryable.
pub fn failure_kind(error: &anyhow::Error) -> TranscriptionFailure {
    error
        .downcast_ref::<TranscriptionError>()
        .map(|classified| classified.kind)
        .unwrap_or(TranscriptionFailure::Transient)
}

/// The Whisper `prompt` field biases recognition toward expected vocabulary;
/// a blank value would bias it toward nothing, so it is not sent.
fn non_empty_prompt(prompt: Option<&str>) -> Option<String> {
    prompt
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(ToOwned::to_owned)
}

// ── GroqProvider ────────────────────────────────────────────────

/// Groq Whisper API transcription_provider (default, backward-compatible with existing config).
pub struct GroqProvider {
    alias: String,
    client: crate::protocols::openai::audio::TranscriptionClient,
}

impl GroqProvider {
    fn from_canonical_config(alias: &str, config: &AsrProviderConfig) -> Result<Self> {
        anyhow::ensure!(
            config
                .transport
                .api_key
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty()),
            "Missing API key for canonical Groq transcription model"
        );
        Ok(Self {
            alias: alias.to_owned(),
            client: crate::protocols::openai::audio::TranscriptionClient {
                transport: config.transport.clone(),
                service_key: "transcription.groq",
                endpoint: config.endpoint()?,
                model: config
                    .model
                    .clone()
                    .filter(|model| !model.trim().is_empty())
                    .unwrap_or_else(|| "whisper-large-v3-turbo".into()),
                language: config.language.clone(),
                initial_prompt: non_empty_prompt(config.initial_prompt.as_deref()),
            },
        })
    }

    #[cfg(test)]
    pub fn from_config(alias: &str, config: &TranscriptionConfig) -> Result<Self> {
        let api_key = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .context(
                "Missing transcription API key: set `[transcription].api_key` (or via the \
                 schema-mirror grammar `ZEROCLAW_transcription__api_key=...`).",
            )?;

        Ok(Self {
            alias: alias.to_string(),
            client: crate::protocols::openai::audio::TranscriptionClient {
                endpoint: config.api_url.clone(),
                service_key: "transcription.groq",
                model: config.model.clone(),
                transport: HttpTransportConfig::with_base_url("", Some(api_key)),
                language: config.language.clone(),
                initial_prompt: non_empty_prompt(config.initial_prompt.as_deref()),
            },
        })
    }

    /// Build from a typed `[providers.transcription.groq.<alias>]` entry.
    #[cfg(test)]
    pub fn from_typed_config(
        alias: &str,
        cfg: &zeroclaw_config::schema::GroqTranscriptionProviderConfig,
    ) -> Result<Self> {
        let api_key = cfg
            .base
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "Missing API key for [providers.transcription.groq.{alias}]"
                ))
            })?;
        Ok(Self {
            alias: alias.to_string(),
            client: crate::protocols::openai::audio::TranscriptionClient {
                endpoint: "https://api.groq.com/openai/v1/audio/transcriptions".to_string(),
                service_key: "transcription.groq",
                model: cfg
                    .model
                    .clone()
                    .filter(|model| !model.trim().is_empty())
                    .unwrap_or_else(|| "whisper-large-v3-turbo".to_string()),
                transport: HttpTransportConfig::with_base_url("", Some(api_key)),
                language: cfg.base.language.clone(),
                initial_prompt: non_empty_prompt(cfg.base.initial_prompt.as_deref()),
            },
        })
    }
}

#[async_trait]
impl AsrProvider for GroqProvider {
    fn name(&self) -> &str {
        "groq"
    }

    async fn transcribe(&self, audio_data: &[u8], file_name: &str) -> Result<String> {
        self.client.transcribe(audio_data, file_name).await
    }
}

// ── OpenAiWhisperProvider ───────────────────────────────────────

/// OpenAI Whisper API transcription_provider.
pub struct OpenAiWhisperProvider {
    alias: String,
    client: crate::protocols::openai::audio::TranscriptionClient,
}

impl OpenAiWhisperProvider {
    fn from_canonical_config(alias: &str, config: &AsrProviderConfig) -> Result<Self> {
        Ok(Self {
            alias: alias.to_owned(),
            client: crate::protocols::openai::audio::TranscriptionClient {
                transport: config.transport.clone(),
                service_key: "transcription.openai",
                endpoint: config.endpoint()?,
                model: config
                    .model
                    .clone()
                    .filter(|model| !model.trim().is_empty())
                    .unwrap_or_else(|| "whisper-1".into()),
                language: config.language.clone(),
                initial_prompt: non_empty_prompt(config.initial_prompt.as_deref()),
            },
        })
    }

    #[cfg(test)]
    pub fn from_config(
        alias: &str,
        config: &zeroclaw_config::schema::OpenAiSttConfig,
    ) -> Result<Self> {
        let api_key = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .context("Missing OpenAI STT API key: set [transcription.openai].api_key")?;

        Ok(Self {
            alias: alias.to_string(),
            client: crate::protocols::openai::audio::TranscriptionClient {
                endpoint: "https://api.openai.com/v1/audio/transcriptions".to_string(),
                service_key: "transcription.openai",
                transport: HttpTransportConfig::with_base_url("", Some(api_key)),
                model: config.model.clone(),
                language: None,
                initial_prompt: None,
            },
        })
    }

    /// Build from a typed `[providers.transcription.openai.<alias>]` entry.
    #[cfg(test)]
    pub fn from_typed_config(
        alias: &str,
        cfg: &zeroclaw_config::schema::OpenAiTranscriptionProviderConfig,
    ) -> Result<Self> {
        let api_key = cfg
            .base
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "Missing API key for [providers.transcription.openai.{alias}]"
                ))
            })?;
        Ok(Self {
            alias: alias.to_string(),
            client: crate::protocols::openai::audio::TranscriptionClient {
                endpoint: "https://api.openai.com/v1/audio/transcriptions".to_string(),
                service_key: "transcription.openai",
                transport: HttpTransportConfig::with_base_url("", Some(api_key)),
                model: cfg
                    .model
                    .clone()
                    .filter(|model| !model.trim().is_empty())
                    .unwrap_or_else(|| "whisper-1".to_string()),
                language: cfg.base.language.clone(),
                initial_prompt: non_empty_prompt(cfg.base.initial_prompt.as_deref()),
            },
        })
    }
}

#[async_trait]
impl AsrProvider for OpenAiWhisperProvider {
    fn name(&self) -> &str {
        "openai"
    }

    async fn transcribe(&self, audio_data: &[u8], file_name: &str) -> Result<String> {
        self.client.transcribe(audio_data, file_name).await
    }
}

// ── DeepgramProvider ────────────────────────────────────────────

/// Deepgram STT API transcription_provider.
pub struct DeepgramProvider {
    alias: String,
    api_url: String,
    api_key: String,
    model: String,
    language: Option<String>,
    request_timeout_secs: Option<Override<NonZeroU64>>,
}

impl DeepgramProvider {
    fn from_canonical(
        alias: &str,
        api_key: Option<&str>,
        endpoint: Option<String>,
        model: Option<&str>,
        language: Option<String>,
        request_timeout_secs: Option<Override<NonZeroU64>>,
    ) -> Result<Self> {
        let api_key = api_key
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .context("Missing API key for canonical Deepgram transcription model")?;
        Ok(Self {
            alias: alias.to_owned(),
            api_url: endpoint
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "https://api.deepgram.com/v1/listen".into()),
            api_key,
            model: model
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("nova-2")
                .to_owned(),
            language,
            request_timeout_secs,
        })
    }

    #[cfg(test)]
    pub fn from_config(
        alias: &str,
        config: &zeroclaw_config::schema::DeepgramSttConfig,
    ) -> Result<Self> {
        let api_key = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .context("Missing Deepgram API key: set [transcription.deepgram].api_key")?;

        Ok(Self {
            alias: alias.to_string(),
            api_url: "https://api.deepgram.com/v1/listen".to_string(),
            api_key,
            model: config.model.clone(),
            language: None,
            request_timeout_secs: None,
        })
    }

    /// Build from a typed `[providers.transcription.deepgram.<alias>]` entry.
    #[cfg(test)]
    pub fn from_typed_config(
        alias: &str,
        cfg: &zeroclaw_config::schema::DeepgramTranscriptionProviderConfig,
    ) -> Result<Self> {
        let api_key = cfg
            .base
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "Missing API key for [providers.transcription.deepgram.{alias}]"
                ))
            })?;
        Ok(Self {
            alias: alias.to_string(),
            api_url: "https://api.deepgram.com/v1/listen".to_string(),
            api_key,
            model: cfg
                .model
                .clone()
                .filter(|model| !model.trim().is_empty())
                .unwrap_or_else(|| "nova-2".to_string()),
            language: cfg.base.language.clone(),
            request_timeout_secs: None,
        })
    }

    fn language_query(&self) -> (&str, &str) {
        self.language
            .as_deref()
            .map_or(("detect_language", "true"), |value| ("language", value))
    }
}

#[async_trait]
impl AsrProvider for DeepgramProvider {
    fn name(&self) -> &str {
        "deepgram"
    }

    async fn transcribe(&self, audio_data: &[u8], file_name: &str) -> Result<String> {
        let (_, mime) = validate_audio(audio_data, file_name)?;

        let client = zeroclaw_config::schema::build_runtime_proxy_client("transcription.deepgram");

        let url = reqwest::Url::parse_with_params(
            &self.api_url,
            [
                ("model", self.model.as_str()),
                ("punctuate", "true"),
                self.language_query(),
            ],
        )
        .context("Invalid Deepgram transcription endpoint")?;

        let resp = apply_transcription_timeout(
            client
                .post(url)
                .header("Authorization", format!("Token {}", self.api_key))
                .header("Content-Type", mime)
                .body(audio_data.to_vec()),
            &self.request_timeout_secs,
        )
        .send()
        .await
        .context("Failed to send transcription request to Deepgram")?;

        let status = resp.status();
        if !status.is_success() {
            return Err(TranscriptionError::from_status(
                status,
                format!("Deepgram API error ({})", error_body_detail(resp).await),
            )
            .into());
        }

        let body: serde_json::Value = resp
            .json()
            .await
            .context("Failed to parse Deepgram response")?;

        let text = body["results"]["channels"][0]["alternatives"][0]["transcript"]
            .as_str()
            .context("Deepgram response missing transcript field")?
            .to_string();

        Ok(text)
    }
}

// ── AssemblyAiProvider ──────────────────────────────────────────

/// AssemblyAI STT API transcription_provider.
pub struct AssemblyAiProvider {
    alias: String,
    api_key: String,
    base_url: String,
    transcript_url: String,
    request_timeout_secs: Option<Override<NonZeroU64>>,
}

impl AssemblyAiProvider {
    fn from_canonical(
        alias: &str,
        api_key: Option<&str>,
        endpoint: Option<String>,
        request_timeout_secs: Option<Override<NonZeroU64>>,
    ) -> Result<Self> {
        let api_key = api_key
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .context("Missing API key for canonical AssemblyAI transcription model")?;
        let transcript_url = endpoint
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "https://api.assemblyai.com/v2/transcript".to_owned())
            .trim_end_matches('/')
            .to_owned();
        let base_url = transcript_url
            .strip_suffix("/transcript")
            .unwrap_or(&transcript_url)
            .trim_end_matches('/')
            .to_owned();
        Ok(Self {
            alias: alias.to_owned(),
            api_key,
            base_url,
            transcript_url,
            request_timeout_secs,
        })
    }

    #[cfg(test)]
    pub fn from_config(
        alias: &str,
        config: &zeroclaw_config::schema::AssemblyAiSttConfig,
    ) -> Result<Self> {
        let api_key = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .context("Missing AssemblyAI API key: set [transcription.assemblyai].api_key")?;

        Ok(Self {
            alias: alias.to_string(),
            api_key,
            base_url: "https://api.assemblyai.com/v2".to_owned(),
            transcript_url: "https://api.assemblyai.com/v2/transcript".to_owned(),
            request_timeout_secs: None,
        })
    }

    /// Build from a typed `[providers.transcription.assemblyai.<alias>]` entry.
    #[cfg(test)]
    pub fn from_typed_config(
        alias: &str,
        cfg: &zeroclaw_config::schema::AssemblyAiTranscriptionProviderConfig,
    ) -> Result<Self> {
        let api_key = cfg
            .base
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "Missing API key for [providers.transcription.assemblyai.{alias}]"
                ))
            })?;
        Ok(Self {
            alias: alias.to_string(),
            api_key,
            base_url: "https://api.assemblyai.com/v2".to_owned(),
            transcript_url: "https://api.assemblyai.com/v2/transcript".to_owned(),
            request_timeout_secs: None,
        })
    }
}

#[async_trait]
impl AsrProvider for AssemblyAiProvider {
    fn name(&self) -> &str {
        "assemblyai"
    }

    async fn transcribe(&self, audio_data: &[u8], file_name: &str) -> Result<String> {
        let (_, _) = validate_audio(audio_data, file_name)?;

        let client =
            zeroclaw_config::schema::build_runtime_proxy_client("transcription.assemblyai");

        // Step 1: Upload the audio file.
        let upload_resp = apply_transcription_timeout(
            client
                .post(format!("{}/upload", self.base_url))
                .header("Authorization", &self.api_key)
                .header("Content-Type", "application/octet-stream")
                .body(audio_data.to_vec()),
            &self.request_timeout_secs,
        )
        .send()
        .await
        .context("Failed to upload audio to AssemblyAI")?;

        let upload_status = upload_resp.status();
        if !upload_status.is_success() {
            return Err(TranscriptionError::from_status(
                upload_status,
                format!(
                    "AssemblyAI upload error ({})",
                    error_body_detail(upload_resp).await
                ),
            )
            .into());
        }

        let upload_body: serde_json::Value = upload_resp
            .json()
            .await
            .context("Failed to parse AssemblyAI upload response")?;

        let upload_url = upload_body["upload_url"]
            .as_str()
            .context("AssemblyAI upload response missing 'upload_url'")?;

        // Step 2: Create transcription job.
        let transcript_req = serde_json::json!({
            "audio_url": upload_url,
        });

        let create_resp = apply_transcription_timeout(
            client
                .post(&self.transcript_url)
                .header("Authorization", &self.api_key)
                .json(&transcript_req),
            &self.request_timeout_secs,
        )
        .send()
        .await
        .context("Failed to create AssemblyAI transcription")?;

        let create_status = create_resp.status();
        if !create_status.is_success() {
            // Step 2 exchanges JSON metadata (no raw audio bytes): a 413/415
            // here is NOT a payload rejection and must stay retryable.
            return Err(TranscriptionError::transient(format!(
                "AssemblyAI transcription error ({})",
                error_body_detail(create_resp).await
            ))
            .into());
        }

        let create_body: serde_json::Value = create_resp
            .json()
            .await
            .context("Failed to parse AssemblyAI create response")?;

        let transcript_id = create_body["id"]
            .as_str()
            .context("AssemblyAI response missing 'id'")?;

        // Step 3: Poll for completion.
        let poll_url = format!("{}/{transcript_id}", self.transcript_url);
        let poll_interval = std::time::Duration::from_secs(3);
        let poll_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);

        while tokio::time::Instant::now() < poll_deadline {
            tokio::time::sleep(poll_interval).await;

            let poll_resp = apply_transcription_timeout(
                client.get(&poll_url).header("Authorization", &self.api_key),
                &self.request_timeout_secs,
            )
            .send()
            .await
            .context("Failed to poll AssemblyAI transcription")?;

            let poll_status = poll_resp.status();
            if !poll_status.is_success() {
                // Same as the create step: JSON polling carries no audio
                // payload, so even 413/415 stays a retryable failure.
                return Err(TranscriptionError::transient(format!(
                    "AssemblyAI poll error ({})",
                    error_body_detail(poll_resp).await
                ))
                .into());
            }

            let poll_body: serde_json::Value = poll_resp
                .json()
                .await
                .context("Failed to parse AssemblyAI poll response")?;

            let status_str = poll_body["status"].as_str().unwrap_or("unknown");

            match status_str {
                "completed" => {
                    let text = poll_body["text"]
                        .as_str()
                        .context("AssemblyAI response missing 'text'")?
                        .to_string();
                    return Ok(text);
                }
                "error" => {
                    let error_msg = poll_body["error"]
                        .as_str()
                        .unwrap_or("unknown transcription error");
                    bail!("AssemblyAI transcription failed: {}", error_msg);
                }
                _ => {}
            }
        }

        bail!("AssemblyAI transcription timed out after 180s")
    }
}

// ── GoogleSttProvider ───────────────────────────────────────────

/// Google Cloud Speech-to-Text API transcription_provider.
pub struct GoogleSttProvider {
    alias: String,
    api_key: String,
    endpoint: String,
    language_code: String,
    request_timeout_secs: Option<Override<NonZeroU64>>,
}

impl GoogleSttProvider {
    fn from_canonical(
        alias: &str,
        api_key: Option<&str>,
        endpoint: Option<String>,
        language: Option<String>,
        request_timeout_secs: Option<Override<NonZeroU64>>,
    ) -> Result<Self> {
        let api_key = api_key
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .context("Missing API key for canonical Google transcription model")?;
        Ok(Self {
            alias: alias.to_owned(),
            api_key,
            endpoint: endpoint
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| GOOGLE_STT_ENDPOINT.into()),
            language_code: language.unwrap_or_else(|| "en-US".into()),
            request_timeout_secs,
        })
    }

    #[cfg(test)]
    pub fn from_config(
        alias: &str,
        config: &zeroclaw_config::schema::GoogleSttConfig,
    ) -> Result<Self> {
        let api_key = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .context("Missing Google STT API key: set [transcription.google].api_key")?;

        Ok(Self {
            alias: alias.to_string(),
            api_key,
            endpoint: GOOGLE_STT_ENDPOINT.into(),
            language_code: config.language_code.clone(),
            request_timeout_secs: None,
        })
    }

    /// Build from a typed `[providers.transcription.google.<alias>]` entry.
    #[cfg(test)]
    pub fn from_typed_config(
        alias: &str,
        cfg: &zeroclaw_config::schema::GoogleTranscriptionProviderConfig,
    ) -> Result<Self> {
        let api_key = cfg
            .base
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "Missing API key for [providers.transcription.google.{alias}]"
                ))
            })?;
        Ok(Self {
            alias: alias.to_string(),
            api_key,
            endpoint: GOOGLE_STT_ENDPOINT.into(),
            language_code: cfg
                .base
                .language
                .clone()
                .filter(|language| !language.trim().is_empty())
                .unwrap_or_else(|| "en-US".to_string()),
            request_timeout_secs: None,
        })
    }

    fn sensitive_api_key_header(&self) -> Result<HeaderValue> {
        let mut value = HeaderValue::from_str(&self.api_key).map_err(|_| {
            anyhow::Error::msg("Google STT API key contains invalid header characters")
        })?;
        value.set_sensitive(true);
        Ok(value)
    }

    fn build_request(&self, request_body: &serde_json::Value) -> Result<reqwest::RequestBuilder> {
        let request = zeroclaw_config::schema::build_runtime_proxy_client("transcription.google")
            .post(&self.endpoint)
            .header(GOOGLE_API_KEY_HEADER, self.sensitive_api_key_header()?)
            .json(request_body);
        Ok(apply_transcription_timeout(
            request,
            &self.request_timeout_secs,
        ))
    }
}

#[async_trait]
impl AsrProvider for GoogleSttProvider {
    fn name(&self) -> &str {
        "google"
    }

    fn supported_formats(&self) -> Vec<String> {
        // Google Cloud STT supports a subset of formats.
        vec!["flac", "wav", "ogg", "opus", "mp3", "webm"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    async fn transcribe(&self, audio_data: &[u8], file_name: &str) -> Result<String> {
        let (normalized_name, _) = validate_audio(audio_data, file_name)?;

        let encoding = match normalized_name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("flac") => "FLAC",
            Some("wav") => "LINEAR16",
            Some("ogg" | "opus") => "OGG_OPUS",
            Some("mp3") => "MP3",
            Some("webm") => "WEBM_OPUS",
            Some(ext) => {
                return Err(TranscriptionError::permanent(format!(
                    "Google STT does not support '.{ext}' input"
                ))
                .into());
            }
            None => {
                return Err(
                    TranscriptionError::permanent("Google STT requires a file extension").into(),
                );
            }
        };

        let audio_content =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, audio_data);

        let request_body = serde_json::json!({
            "config": {
                "encoding": encoding,
                "languageCode": &self.language_code,
                "enableAutomaticPunctuation": true,
            },
            "audio": {
                "content": audio_content,
            }
        });

        let resp = self
            .build_request(&request_body)?
            .send()
            .await
            .context("Failed to send transcription request to Google STT")?;

        let status = resp.status();
        if !status.is_success() {
            return Err(TranscriptionError::from_status(
                status,
                format!("Google STT API error ({})", error_body_detail(resp).await),
            )
            .into());
        }

        let body: serde_json::Value = resp
            .json()
            .await
            .context("Failed to parse Google STT response")?;

        let text = body["results"][0]["alternatives"][0]["transcript"]
            .as_str()
            .unwrap_or("")
            .to_string();

        Ok(text)
    }
}

// ── LocalWhisperProvider ────────────────────────────────────────

pub struct LocalWhisperProvider {
    family: &'static str,
    alias: String,
    url: String,
    bearer_token: Option<String>,
    /// Optional `model` selector sent as a multipart form field; `None` keeps
    /// the legacy wire shape for servers that choose their model at startup.
    model: Option<String>,
    max_audio_bytes: usize,
    timeout_secs: u64,
    request_timeout_disabled: bool,
}

impl LocalWhisperProvider {
    fn from_canonical(
        alias: &str,
        connection: &zeroclaw_config::provider_registry::LocalWhisperConnection,
        resolved: &ResolvedAsr<'_>,
    ) -> Result<Self> {
        let connection_timeout = connection
            .api
            .asr
            .as_ref()
            .and_then(|api| api.request_timeout_secs.as_ref());
        let (timeout_secs, request_timeout_disabled) = match resolved
            .request_timeout_secs
            .as_ref()
            .or(connection_timeout)
        {
            Some(Override::Set(value)) => (value.get(), false),
            Some(Override::Clear) => (1, true),
            None => (300, false),
        };
        let max_audio_bytes = connection
            .api
            .asr
            .as_ref()
            .and_then(|api| api.max_audio_bytes)
            .unwrap_or(MAX_AUDIO_BYTES);
        let bridge = zeroclaw_config::schema::LocalWhisperConfig {
            url: resolved
                .endpoint
                .clone()
                .or_else(|| connection.uri.clone())
                .unwrap_or_default(),
            model: resolved
                .selection
                .model
                .upstream_model()
                .map(ToOwned::to_owned),
            bearer_token: connection
                .auth
                .as_ref()
                .and_then(|auth| auth.api_key())
                .map(ToOwned::to_owned),
            max_audio_bytes,
            timeout_secs,
        };
        let mut provider = Self::from_config(alias, &bridge)?;
        provider.request_timeout_disabled = request_timeout_disabled;
        Ok(provider)
    }

    /// Build from config. Fails if `url` is empty, if `url` is not a valid
    /// HTTP/HTTPS URL (scheme must be `http` or `https`), if `max_audio_bytes`
    /// is zero, or if `timeout_secs` is zero.
    ///
    /// `bearer_token` is optional: absent, empty, or whitespace-only all mean
    /// "send no `Authorization` header", which is what a loopback whisper.cpp
    /// server expects.
    pub fn from_config(
        alias: &str,
        config: &zeroclaw_config::schema::LocalWhisperConfig,
    ) -> Result<Self> {
        Self::from_http_config("local_whisper", alias, config)
    }

    fn from_http_config(
        family: &'static str,
        alias: &str,
        config: &zeroclaw_config::schema::LocalWhisperConfig,
    ) -> Result<Self> {
        let url = config.url.trim().to_string();
        anyhow::ensure!(!url.is_empty(), "{family}: `url` must not be empty");
        let parsed = url
            .parse::<reqwest::Url>()
            .with_context(|| format!("{family}: invalid `url`"))?;
        anyhow::ensure!(
            matches!(parsed.scheme(), "http" | "https"),
            "{family}: `url` must use http or https scheme, got {:?}",
            parsed.scheme()
        );

        // `bearer_token` is OPTIONAL: the canonical local_whisper deployment is
        // `whisper.cpp`'s own server bound to loopback, which implements no
        // authentication at all — there is no token to supply. Requiring one
        // made the only self-hosted STT backend impossible to configure: the
        // field could be neither omitted nor left blank, and `from_config`
        // returning `Err` means `TranscriptionManager` logs
        // "local_whisper config invalid, provider skipped" and registers
        // nothing. The agent then runs with NO transcription while looking
        // healthy — no request is ever attempted, so there is no HTTP error to
        // notice.
        //
        // An empty or whitespace-only value is treated as absent rather than as
        // an error, so an unset key and a blank key behave the same way.
        // Remote deployments behind a reverse proxy that DOES check auth still
        // work by setting the value.
        let bearer_token = config
            .bearer_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);

        anyhow::ensure!(
            config.max_audio_bytes > 0,
            "{family}: `max_audio_bytes` must be greater than zero"
        );

        anyhow::ensure!(
            config.timeout_secs > 0,
            "{family}: `timeout_secs` must be greater than zero"
        );

        Ok(Self {
            family,
            alias: alias.to_string(),
            url,
            bearer_token,
            model: config
                .model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string),
            max_audio_bytes: config.max_audio_bytes,
            timeout_secs: config.timeout_secs,
            request_timeout_disabled: false,
        })
    }

    /// Build from a typed `[providers.transcription.local_whisper.<alias>]` entry.
    /// Delegates validation to `from_config` via a bridge — the typed config
    /// uses `uri` instead of `url` but is otherwise identical.
    #[cfg(test)]
    pub fn from_typed_config(
        alias: &str,
        cfg: &zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig,
    ) -> Result<Self> {
        Self::from_typed_http_config("local_whisper", alias, cfg)
    }

    #[cfg(test)]
    fn from_typed_http_config(
        family: &'static str,
        alias: &str,
        cfg: &zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig,
    ) -> Result<Self> {
        let bridge = zeroclaw_config::schema::LocalWhisperConfig {
            url: cfg.uri.clone(),
            bearer_token: cfg.bearer_token.clone(),
            model: cfg.model.clone(),
            max_audio_bytes: cfg.max_audio_bytes,
            timeout_secs: cfg.timeout_secs,
        };
        Self::from_http_config(family, alias, &bridge)
    }
}

#[async_trait]
impl AsrProvider for LocalWhisperProvider {
    fn name(&self) -> &str {
        self.family
    }

    async fn transcribe(&self, audio_data: &[u8], file_name: &str) -> Result<String> {
        if audio_data.len() > self.max_audio_bytes {
            return Err(TranscriptionError::permanent(format!(
                "Audio file too large ({} bytes, {} max {})",
                audio_data.len(),
                self.family,
                self.max_audio_bytes
            ))
            .into());
        }

        let (normalized_name, mime) = resolve_audio_format(file_name)?;

        let client = zeroclaw_config::schema::build_runtime_proxy_client(&format!(
            "transcription.{}",
            self.family
        ));

        // to_vec() clones the buffer for the multipart payload; peak memory per
        // call is ~2× max_audio_bytes. TODO: replace with streaming upload once
        // reqwest supports body streaming in multipart parts.
        let file_part = Part::bytes(audio_data.to_vec())
            .file_name(normalized_name)
            .mime_str(mime)?;

        let mut req = client.post(&self.url);
        // Only send `Authorization` when a token is configured. whisper.cpp's
        // server ignores unknown headers, but a proxy in front of it may reject
        // a malformed or unexpected credential outright.
        if let Some(token) = self.bearer_token.as_deref() {
            req = req.bearer_auth(token);
        }

        let mut form = Form::new().part("file", file_part);
        // Only send `model` when configured. `whisper.cpp`'s server selects
        // its model at startup and takes no selector field, so the legacy
        // wire shape omits it; strict OpenAI-compatible servers (e.g.
        // oMLX) reject uploads without it (`422 body -> model: Field
        // required`) and rarely host a model literally named "whisper", so
        // self-hosted deployments set it explicitly in
        // `[providers.transcription.local_whisper.<alias>]`.
        if let Some(model) = self.model.as_deref() {
            form = form.text("model", model.to_string());
        }

        let req = req.multipart(form);
        let req = if self.request_timeout_disabled {
            req
        } else {
            req.timeout(std::time::Duration::from_secs(self.timeout_secs))
        };
        let resp = req
            .send()
            .await
            .context("Failed to send audio to the configured transcription endpoint")?;

        parse_whisper_response(resp).await
    }
}

// ── Shared response parsing ─────────────────────────────────────

pub(crate) async fn parse_whisper_response(resp: reqwest::Response) -> Result<String> {
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(TranscriptionError::from_status(
            status,
            format!("Transcription API error ({}): {}", status, body.trim()),
        )
        .into());
    }

    crate::protocols::openai::audio::transcription_text(resp).await
}

fn asr_override<T: Clone>(value: &Option<Override<T>>) -> Option<T> {
    match value {
        Some(Override::Set(value)) => Some(value.clone()),
        Some(Override::Clear) | None => None,
    }
}

/// Construct one ASR adapter from an admitted canonical model. The
/// connection supplies transport/authentication and the resolver supplies
/// inherited model options; legacy provider maps are not consulted.
fn build_canonical_transcription_provider(
    model_ref: &str,
    resolved: &ResolvedAsr<'_>,
) -> Result<Box<dyn AsrProvider>> {
    let api_key = resolved.selection.connection.api_key();
    if matches!(resolved.selection.connection, ProviderConnection::OpenAi(_)) {
        anyhow::ensure!(
            api_key.is_some_and(|key| !key.trim().is_empty()),
            "Missing API key for native OpenAI ASR model"
        );
    }
    let model = resolved.selection.model.upstream_model();
    let language = asr_override(&resolved.options.language);

    match resolved.selection.connection {
        ProviderConnection::Groq(_) => {
            let config = AsrProviderConfig::from_resolved(resolved)?;
            GroqProvider::from_canonical_config(model_ref, &config)
                .map(|provider| Box::new(provider) as Box<dyn AsrProvider>)
        }
        ProviderConnection::OpenAi(_)
        | ProviderConnection::OpenAiCompatible(_)
        | ProviderConnection::Custom(_)
        | ProviderConnection::Vllm(_) => {
            let config = AsrProviderConfig::from_resolved(resolved)?;
            OpenAiWhisperProvider::from_canonical_config(model_ref, &config)
                .map(|provider| Box::new(provider) as Box<dyn AsrProvider>)
        }
        ProviderConnection::Deepgram(_) => DeepgramProvider::from_canonical(
            model_ref,
            api_key,
            resolved.endpoint.clone(),
            model,
            language,
            resolved.request_timeout_secs.clone(),
        )
        .map(|provider| Box::new(provider) as Box<dyn AsrProvider>),
        ProviderConnection::AssemblyAi(_) => AssemblyAiProvider::from_canonical(
            model_ref,
            api_key,
            resolved.endpoint.clone(),
            resolved.request_timeout_secs.clone(),
        )
        .map(|provider| Box::new(provider) as Box<dyn AsrProvider>),
        ProviderConnection::Google(_) => GoogleSttProvider::from_canonical(
            model_ref,
            api_key,
            resolved.endpoint.clone(),
            language,
            resolved.request_timeout_secs.clone(),
        )
        .map(|provider| Box::new(provider) as Box<dyn AsrProvider>),
        ProviderConnection::LocalWhisper(connection) => {
            LocalWhisperProvider::from_canonical(model_ref, connection, resolved)
                .map(|provider| Box::new(provider) as Box<dyn AsrProvider>)
        }
        other => Err(anyhow::Error::msg(format!(
            "canonical ASR model `{model_ref}` uses unsupported connection kind `{}`",
            other.kind()
        ))),
    }
}

// ── TranscriptionManager ────────────────────────────────────────

/// Manages multiple transcription / STT providers and routes transcription
/// requests. The manager is implicitly per-agent: the runtime-active
/// agent's `transcription_provider` reference is the resolved alias for
/// `transcribe()` calls. there is no global default-provider concept.
pub struct TranscriptionManager {
    transcription_providers: HashMap<String, Box<dyn AsrProvider>>,
    max_audio_bytes: Option<usize>,
    /// Resolved alias for the agent that owns this manager. Empty when
    /// the agent has no transcription preference (opt-out).
    agent_transcription_provider: String,
}

/// Canonical speech models are active by default. Migration marks a retained
/// legacy definition with `enabled = false` when its old workspace switch was
/// disabled, so dormant V4 inputs never silently turn on microphone input.
#[must_use]
pub fn is_enabled(config: &Config) -> bool {
    config.transcription.enabled
        || config.provider_registry().is_ok_and(|registry| {
            registry.models.values().any(|model| {
                matches!(
                    model,
                    ModelDefinition::Asr(model) if model.enabled != Some(false)
                )
            })
        })
}

impl TranscriptionManager {
    /// Empty manager for an unbound or disabled transcription consumer.
    pub fn empty() -> Self {
        Self {
            transcription_providers: HashMap::new(),
            max_audio_bytes: None,
            agent_transcription_provider: String::new(),
        }
    }

    pub fn from_config_for_agent(config: &Config, agent_alias: Option<&str>) -> Result<Self> {
        #[cfg(test)]
        let admitted_config;
        #[cfg(test)]
        let config = {
            admitted_config = zeroclaw_config::migration::admit_test_input(config);
            &admitted_config
        };
        let agent_transcription_provider = agent_alias
            .or_else(|| config.resolved_runtime_agent_alias())
            .and_then(|alias| config.agents.get(alias))
            .map(|a| a.transcription_provider.as_str().to_string())
            .unwrap_or_default();

        Self::from_config_with_provider(config, agent_transcription_provider)
    }

    /// Build from the canonical runtime config while binding an already
    /// resolved provider reference. Channel factories use this when routing
    /// has selected an owner separately from the runtime-default agent.
    pub fn from_config_with_provider(
        config: &Config,
        agent_transcription_provider: String,
    ) -> Result<Self> {
        #[cfg(test)]
        let admitted_config;
        #[cfg(test)]
        let config = {
            admitted_config = zeroclaw_config::migration::admit_test_input(config);
            &admitted_config
        };
        anyhow::ensure!(
            config.transcription.max_audio_bytes != Some(0),
            "transcription.max_audio_bytes must be greater than zero"
        );
        let binding = if agent_transcription_provider.is_empty() {
            String::new()
        } else {
            config
                .capability_model_ref(&agent_transcription_provider, Capability::Asr)?
                .to_string()
        };
        let mut manager = Self {
            transcription_providers: HashMap::new(),
            max_audio_bytes: config.transcription.max_audio_bytes,
            agent_transcription_provider: binding,
        };
        manager.register_canonical_providers(config)?;
        anyhow::ensure!(
            !config.transcription.enabled || !manager.transcription_providers.is_empty(),
            "Transcription enabled but no ASR model is available"
        );
        Ok(manager)
    }

    fn register_canonical_providers(&mut self, config: &Config) -> Result<()> {
        let registry = config.provider_registry().map_err(|error| {
            anyhow::Error::msg(format!("invalid canonical provider registry: {error}"))
        })?;
        for (model_ref, model) in &registry.models {
            if !matches!(
                model,
                ModelDefinition::Asr(model) if model.enabled != Some(false)
            ) {
                continue;
            }
            match registry
                .resolve_asr(model_ref)
                .map_err(|error| anyhow::Error::msg(error.to_string()))
                .and_then(|resolved| {
                    build_canonical_transcription_provider(model_ref.as_str(), &resolved)
                }) {
                Ok(provider) => {
                    self.transcription_providers
                        .entry(model_ref.to_string())
                        .or_insert(provider);
                }
                Err(error) if model_ref.as_str() == self.agent_transcription_provider => {
                    return Err(error);
                }
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "error": error.to_string(),
                                "model_ref": model_ref.as_str(),
                            })),
                        "canonical ASR model skipped (config error)"
                    );
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_typed_providers(mut self, typed: &TranscriptionProviders) -> Self {
        let mut config = Config::default();
        config.transcription.enabled = true;
        config.providers.transcription = typed.clone();
        let config = zeroclaw_config::migration::admit_test_input(&config);
        // This test builder exercises registration, including diagnostics for
        // invalid entries. The production constructor separately rejects an
        // enabled manager with no usable model.
        self.register_canonical_providers(&config).unwrap();
        self
    }

    /// Set the resolved agent `transcription_provider` alias. Called by
    /// orchestrators that bind this manager to a specific agent at startup.
    /// Subsequent `transcribe` calls dispatch to this alias.
    #[must_use]
    pub fn with_agent_transcription_provider(mut self, alias: impl Into<String>) -> Self {
        self.agent_transcription_provider = alias.into();
        self
    }

    /// Transcribe audio using the runtime-active agent's resolved
    /// `transcription_provider`. Fails loud when the agent has no
    /// transcription_provider configured — there is no global default.
    pub async fn transcribe(&self, audio_data: &[u8], file_name: &str) -> Result<String> {
        let provider_alias = self.agent_transcription_provider.as_str();
        if provider_alias.is_empty() {
            bail!(
                "Agent has no transcription_provider configured. Set \
                 `agent.<alias>.transcription_provider = \"<model-key>\"` \
                 referencing a configured transcription provider."
            );
        }
        self.transcribe_with_provider(audio_data, file_name, provider_alias)
            .await
    }

    /// Transcribe audio using a specific named transcription_provider.
    pub async fn transcribe_with_provider(
        &self,
        audio_data: &[u8],
        file_name: &str,
        transcription_provider: &str,
    ) -> Result<String> {
        let p = self.transcription_providers.get(transcription_provider).ok_or_else(|| {
            let available: Vec<&str> = self.transcription_providers.keys().map(|k| k.as_str()).collect();
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "transcription_provider": transcription_provider,
                        "available": available,
                    })),
                "transcription: provider not configured"
            );
            anyhow::Error::msg(format!(
                "Transcription transcription_provider '{transcription_provider}' not configured. Available: {available:?}"
            ))
        })?;

        self.enforce_global_audio_limit(audio_data)?;

        use ::zeroclaw_log::Instrument;
        let span = ::zeroclaw_log::attribution_span!(p.as_ref());
        p.transcribe(audio_data, file_name).instrument(span).await
    }

    fn enforce_global_audio_limit(&self, audio_data: &[u8]) -> Result<()> {
        if let Some(max_audio_bytes) = self.max_audio_bytes
            && audio_data.len() > max_audio_bytes
        {
            return Err(TranscriptionError::permanent(format!(
                "Audio file too large ({} bytes, global max {})",
                audio_data.len(),
                max_audio_bytes
            ))
            .into());
        }
        Ok(())
    }

    /// The provider `transcribe` will dispatch to, or empty when unbound.
    /// Exposed so channel construction and diagnostics can inspect the
    /// admitted binding without issuing a network call.
    pub fn bound_provider(&self) -> &str {
        &self.agent_transcription_provider
    }

    /// List registered transcription_provider names.
    pub fn available_providers(&self) -> Vec<&str> {
        self.transcription_providers
            .keys()
            .map(|k| k.as_str())
            .collect()
    }
}

/// Bind the provider a manager should dispatch to.
///
/// `agent_provider` is the owning agent's `transcription_provider` as the
/// orchestrator resolved it — never a channel alias. The rules, in order:
///
/// 1. An explicit preference that names a registered provider wins as-is.
/// 2. No preference and exactly one registered model: bind it. A lone
///    provider is unambiguous, and the alternative is a hard failure for every
///    single-provider deployment.
/// 3. Otherwise leave the choice unbound: with several providers a silent
///    pick would route audio to an arbitrary vendor, and `transcribe` fails
///    loud instead.
fn bind_provider(manager: TranscriptionManager, agent_provider: &str) -> TranscriptionManager {
    let registered: Vec<String> = manager
        .available_providers()
        .into_iter()
        .map(str::to_string)
        .collect();
    if !agent_provider.is_empty() {
        return manager.with_agent_transcription_provider(agent_provider);
    }
    match registered.as_slice() {
        [only] => manager.with_agent_transcription_provider(only.clone()),
        _ => manager,
    }
}

/// The one way a channel builds its transcription manager from live config.
///
/// Registers ASR models from the canonical registry and binds the exact
/// model reference per `bind_provider`. Config normalizes historical input
/// before construction, so all models are visible and
/// reloadable provider policy is never copied into a channel handle.
///
/// # Errors
///
/// Returns the manager constructor's error: transcription is enabled but no
/// provider registered, or an invalid audio bound.
pub fn build_transcription_manager(
    config: &Config,
    agent_provider: &str,
) -> Result<TranscriptionManager> {
    let manager =
        TranscriptionManager::from_config_with_provider(config, agent_provider.to_string())?;
    let binding = manager.agent_transcription_provider.clone();
    Ok(bind_provider(manager, &binding))
}

impl ::zeroclaw_api::attribution::Attributable for GroqProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Transcription(
                ::zeroclaw_api::attribution::TranscriptionProviderKind::Groq,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

impl ::zeroclaw_api::attribution::Attributable for OpenAiWhisperProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Transcription(
                ::zeroclaw_api::attribution::TranscriptionProviderKind::OpenAi,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

impl ::zeroclaw_api::attribution::Attributable for DeepgramProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Transcription(
                ::zeroclaw_api::attribution::TranscriptionProviderKind::Deepgram,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

impl ::zeroclaw_api::attribution::Attributable for AssemblyAiProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Transcription(
                ::zeroclaw_api::attribution::TranscriptionProviderKind::AssemblyAi,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

impl ::zeroclaw_api::attribution::Attributable for GoogleSttProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Transcription(
                ::zeroclaw_api::attribution::TranscriptionProviderKind::Google,
            ),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

impl ::zeroclaw_api::attribution::Attributable for LocalWhisperProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Transcription(if self.family == "custom" {
                ::zeroclaw_api::attribution::TranscriptionProviderKind::Custom
            } else {
                ::zeroclaw_api::attribution::TranscriptionProviderKind::Whisper
            }),
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct StaticTranscriptionProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AsrProvider for StaticTranscriptionProvider {
        fn name(&self) -> &str {
            "static"
        }

        async fn transcribe(&self, _audio_data: &[u8], _file_name: &str) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("under cap".to_string())
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for StaticTranscriptionProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Transcription(
                    ::zeroclaw_api::attribution::TranscriptionProviderKind::Groq,
                ),
            )
        }

        fn alias(&self) -> &str {
            "static"
        }
    }

    fn manager_with_static_provider(
        max_audio_bytes: Option<usize>,
    ) -> (TranscriptionManager, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut transcription_providers: HashMap<String, Box<dyn AsrProvider>> = HashMap::new();
        transcription_providers.insert(
            "static".to_string(),
            Box::new(StaticTranscriptionProvider {
                calls: Arc::clone(&calls),
            }),
        );
        (
            TranscriptionManager {
                transcription_providers,
                max_audio_bytes,
                agent_transcription_provider: String::new(),
            },
            calls,
        )
    }

    // Tests for the deleted `transcribe_audio` free function were removed
    // alongside the function. Equivalent coverage lives on
    // `TranscriptionManager` (`manager_creation_with_default_config`,
    // `manager_registers_groq_with_key`, `manager_rejects_unconfigured_provider`).

    #[test]
    fn mime_for_audio_maps_accepted_formats() {
        let cases = [
            ("flac", "audio/flac"),
            ("mp3", "audio/mpeg"),
            ("mpeg", "audio/mpeg"),
            ("mpga", "audio/mpeg"),
            ("mp4", "audio/mp4"),
            ("m4a", "audio/mp4"),
            ("ogg", "audio/ogg"),
            ("oga", "audio/ogg"),
            ("opus", "audio/opus"),
            ("wav", "audio/wav"),
            ("webm", "audio/webm"),
        ];
        for (ext, expected) in cases {
            assert_eq!(
                mime_for_audio(ext),
                Some(expected),
                "failed for extension: {ext}"
            );
        }
    }

    #[test]
    fn mime_for_audio_case_insensitive() {
        assert_eq!(mime_for_audio("OGG"), Some("audio/ogg"));
        assert_eq!(mime_for_audio("MP3"), Some("audio/mpeg"));
        assert_eq!(mime_for_audio("Opus"), Some("audio/opus"));
    }

    #[test]
    fn mime_for_audio_rejects_unknown() {
        assert_eq!(mime_for_audio("txt"), None);
        assert_eq!(mime_for_audio("pdf"), None);
        assert_eq!(mime_for_audio("aac"), None);
        assert_eq!(mime_for_audio(""), None);
    }

    #[test]
    fn extension_for_audio_mime_maps_accepted_mimes() {
        assert_eq!(extension_for_audio_mime("audio/flac"), Some("flac"));
        assert_eq!(extension_for_audio_mime("audio/mpeg"), Some("mp3"));
        assert_eq!(extension_for_audio_mime("audio/mp3"), Some("mp3"));
        assert_eq!(extension_for_audio_mime("audio/mp4"), Some("m4a"));
        assert_eq!(extension_for_audio_mime("audio/x-m4a"), Some("m4a"));
        assert_eq!(extension_for_audio_mime("audio/ogg"), Some("ogg"));
        assert_eq!(extension_for_audio_mime("audio/opus"), Some("opus"));
        assert_eq!(extension_for_audio_mime("audio/wav"), Some("wav"));
        assert_eq!(extension_for_audio_mime("audio/webm"), Some("webm"));
    }

    #[test]
    fn extension_for_audio_mime_strips_codec_params() {
        assert_eq!(
            extension_for_audio_mime("audio/ogg; codecs=opus"),
            Some("ogg")
        );
        assert_eq!(
            extension_for_audio_mime(" audio/wav ; rate=16000"),
            Some("wav")
        );
    }

    #[test]
    fn extension_for_audio_mime_rejects_unknown() {
        assert_eq!(extension_for_audio_mime("audio/aac"), None);
        assert_eq!(extension_for_audio_mime("image/png"), None);
        assert_eq!(extension_for_audio_mime(""), None);
    }

    #[test]
    fn extension_for_audio_mime_output_is_always_accepted() {
        for mime in [
            "audio/flac",
            "audio/mpeg",
            "audio/mp3",
            "audio/mp4",
            "audio/x-m4a",
            "audio/ogg",
            "audio/opus",
            "audio/wav",
            "audio/webm",
        ] {
            let ext = extension_for_audio_mime(mime).unwrap();
            assert!(
                mime_for_audio(ext).is_some(),
                "{mime} maps to {ext}, which mime_for_audio rejects"
            );
        }
    }

    #[test]
    fn normalize_audio_filename_rewrites_oga() {
        assert_eq!(normalize_audio_filename("voice.oga"), "voice.ogg");
        assert_eq!(normalize_audio_filename("file.OGA"), "file.ogg");
    }

    #[test]
    fn normalize_audio_filename_preserves_accepted() {
        assert_eq!(normalize_audio_filename("voice.ogg"), "voice.ogg");
        assert_eq!(normalize_audio_filename("track.mp3"), "track.mp3");
        assert_eq!(normalize_audio_filename("clip.opus"), "clip.opus");
    }

    #[test]
    fn normalize_audio_filename_no_extension() {
        assert_eq!(normalize_audio_filename("voice"), "voice");
    }

    #[test]
    fn rejects_unsupported_audio_format() {
        // Without the legacy `transcribe_audio` free function, exercise the
        // format-rejection path directly via `validate_audio`.
        let data = vec![0u8; 100];
        let err = validate_audio(&data, "recording.aac").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Unsupported audio format"),
            "expected unsupported-format error, got: {msg}"
        );
        assert!(
            msg.contains(".aac"),
            "error should mention the rejected extension, got: {msg}"
        );
    }

    // ── TranscriptionManager tests ──────────────────────────────

    #[test]
    fn manager_creation_with_default_config() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("GROQ_API_KEY") };

        let config = TranscriptionConfig::default();
        let manager = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .unwrap();
        // the manager's agent_transcription_provider starts empty
        // until an orchestrator wires it via `with_agent_transcription_provider`.
        // No global default-provider concept.
        assert!(manager.agent_transcription_provider.is_empty());
        // Groq won't be registered without a key.
        assert!(manager.transcription_providers.is_empty());
    }

    #[test]
    fn manager_registers_groq_with_key() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("GROQ_API_KEY") };

        let config = TranscriptionConfig {
            api_key: Some("test-groq-key".to_string()),
            enabled: true,
            ..TranscriptionConfig::default()
        };

        let manager = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .unwrap();
        assert!(manager.transcription_providers.contains_key("asr.groq"));
        assert_eq!(manager.transcription_providers["asr.groq"].name(), "groq");
    }

    #[test]
    fn manager_registers_multiple_providers() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("GROQ_API_KEY") };

        let config = TranscriptionConfig {
            api_key: Some("test-groq-key".to_string()),
            enabled: true,
            openai: Some(zeroclaw_config::schema::OpenAiSttConfig {
                api_key: Some("test-openai-key".to_string()),
                model: "whisper-1".to_string(),
            }),
            deepgram: Some(zeroclaw_config::schema::DeepgramSttConfig {
                api_key: Some("test-deepgram-key".to_string()),
                model: "nova-2".to_string(),
            }),
            ..TranscriptionConfig::default()
        };

        let manager = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .unwrap();
        assert!(manager.transcription_providers.contains_key("asr.groq"));
        assert!(manager.transcription_providers.contains_key("asr.openai"));
        assert!(manager.transcription_providers.contains_key("asr.deepgram"));
        assert_eq!(manager.available_providers().len(), 3);
    }

    #[tokio::test]
    async fn config_environment_bridge_requires_existing_openai_section() {
        const CHILD_ENV: &str = "ZEROCLAW_TEST_OPENAI_STT_BRIDGE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let mut config = Config {
                transcription: toml::from_str("enabled = true\n[openai]\n")
                    .expect("deserialize configured OpenAI section with its serde model default"),
                ..Config::default()
            };
            assert_eq!(
                config
                    .transcription
                    .openai
                    .as_ref()
                    .map(|openai| openai.model.as_str()),
                Some("whisper-1"),
                "the existing table uses the configured serde default",
            );
            let applied = zeroclaw_config::env_overrides::apply_env_overrides(&mut config)
                .expect("the supported env bridge applies");
            config.env_overridden_paths = applied.paths;
            config.pre_override_snapshots = applied.snapshots;

            assert_eq!(
                config
                    .provider_registry()
                    .unwrap()
                    .resolve_asr(&"asr.openai".into())
                    .unwrap()
                    .selection
                    .connection
                    .api_key(),
                Some("transcription-manager-fixture"),
            );
            let manager = TranscriptionManager::from_config_for_agent(&config, None)
                .expect("manager builds from the bridged config");
            assert!(
                manager.transcription_providers.contains_key("asr.openai"),
                "the typed config credential must reach legacy provider registration",
            );

            let mut absent = Config::default();
            absent.transcription.enabled = true;
            absent.transcription.api_key = Some("existing-groq-config-key".to_string());
            let applied = zeroclaw_config::env_overrides::apply_env_overrides(&mut absent)
                .expect("an unrelated ambient OpenAI key does not fail config loading");
            assert!(absent.transcription.openai.is_none());
            assert!(
                !applied.paths.contains("transcription.openai.api_key"),
                "native aliases do not synthesize an OpenAI provider section",
            );
            let manager = TranscriptionManager::from_config_for_agent(&absent, None)
                .expect("manager builds without an OpenAI section");
            assert!(manager.transcription_providers.contains_key("asr.groq"));
            assert!(
                !manager.transcription_providers.contains_key("asr.openai"),
                "ambient OpenAI keys must not opt an install into the provider",
            );
            return;
        }

        let output = std::process::Command::new(
            std::env::current_exe().expect("test executable path"),
        )
        .arg("--exact")
        .arg("transcription::tests::config_environment_bridge_requires_existing_openai_section")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .env("TRANSCRIPTION_API_KEY", "  transcription-manager-fixture  ")
        .env("OPENAI_API_KEY", "lower-precedence-fixture")
        .env_remove("ZEROCLAW_transcription__openai__api_key")
        .output()
        .expect("run isolated child test");
        assert!(
            output.status.success(),
            "isolated manager bridge test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[tokio::test]
    async fn manager_rejects_unconfigured_provider() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("GROQ_API_KEY") };

        let config = TranscriptionConfig {
            api_key: Some("test-groq-key".to_string()),
            ..TranscriptionConfig::default()
        };

        let manager = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .unwrap();
        let err = manager
            .transcribe_with_provider(&[0u8; 100], "test.ogg", "nonexistent")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not configured"),
            "expected not-configured error, got: {err}"
        );
    }

    #[test]
    fn manager_agent_transcription_provider_via_setter() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("GROQ_API_KEY") };

        let config = TranscriptionConfig {
            openai: Some(zeroclaw_config::schema::OpenAiSttConfig {
                api_key: Some("test-openai-key".to_string()),
                model: "whisper-1".to_string(),
            }),
            ..TranscriptionConfig::default()
        };

        let manager = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .unwrap()
        .with_agent_transcription_provider("asr.openai");
        assert_eq!(manager.agent_transcription_provider, "asr.openai");
    }

    #[test]
    fn manager_from_config_for_agent_registers_dotted_provider_refs() {
        let mut config = zeroclaw_config::schema::Config {
            transcription: TranscriptionConfig {
                enabled: true,
                ..TranscriptionConfig::default()
            },
            ..zeroclaw_config::schema::Config::default()
        };
        config.providers.transcription.groq.insert(
            "default".to_string(),
            zeroclaw_config::schema::GroqTranscriptionProviderConfig {
                base: zeroclaw_config::schema::TranscriptionProviderConfig {
                    api_key: Some("test-groq-key".to_string()),
                    ..zeroclaw_config::schema::TranscriptionProviderConfig::default()
                },
                ..zeroclaw_config::schema::GroqTranscriptionProviderConfig::default()
            },
        );
        config.agents.insert(
            "default".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                transcription_provider: "groq.default".into(),
                ..zeroclaw_config::schema::AliasedAgentConfig::default()
            },
        );

        let manager = TranscriptionManager::from_config_for_agent(&config, None).unwrap();

        assert_eq!(manager.agent_transcription_provider, "groq.default");
        assert!(manager.available_providers().contains(&"groq.default"));
    }

    #[test]
    fn typed_registration_logs_all_family_errors_across_entry_points() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let mut typed = TranscriptionProviders::default();
        typed.groq.insert(
            "invalid".to_string(),
            zeroclaw_config::schema::GroqTranscriptionProviderConfig::default(),
        );
        typed.openai.insert(
            "invalid".to_string(),
            zeroclaw_config::schema::OpenAiTranscriptionProviderConfig::default(),
        );
        typed.deepgram.insert(
            "invalid".to_string(),
            zeroclaw_config::schema::DeepgramTranscriptionProviderConfig::default(),
        );
        typed.assemblyai.insert(
            "invalid".to_string(),
            zeroclaw_config::schema::AssemblyAiTranscriptionProviderConfig::default(),
        );
        typed.google.insert(
            "invalid".to_string(),
            zeroclaw_config::schema::GoogleTranscriptionProviderConfig::default(),
        );
        typed.local_whisper.insert(
            "invalid".to_string(),
            zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig::default(),
        );

        let assert_events = |entry_point: &str, events: Vec<serde_json::Value>| {
            let expected = [
                ("groq.invalid", "Missing API key"),
                ("openai.invalid", "Missing API key"),
                ("deepgram.invalid", "Missing API key"),
                ("assemblyai.invalid", "Missing API key"),
                ("google.invalid", "Missing API key"),
                (
                    "local_whisper.invalid",
                    "local_whisper: `url` must not be empty",
                ),
            ];

            for (provider, error_fragment) in expected {
                let event = events
                    .iter()
                    .find(|value| value["attributes"]["model_ref"] == provider)
                    .unwrap_or_else(|| {
                        panic!("{entry_point} should log a warning for {provider}: {events:?}")
                    });
                assert_eq!(
                    event["message"], "canonical ASR model skipped (config error)",
                    "provider: {provider}"
                );
                assert!(
                    event["attributes"].get("provider").is_none(),
                    "{entry_point} must not emit provider attribution as a call-site attribute: {event}"
                );
                assert!(
                    event["attributes"]["error"]
                        .as_str()
                        .is_some_and(|error| error.contains(error_fragment)),
                    "{entry_point} should include the remediation error for {provider}: {event}"
                );
            }
        };

        let mut config = zeroclaw_config::schema::Config::default();
        config.transcription.enabled = true;
        config.providers.transcription = typed.clone();
        assert!(TranscriptionManager::from_config_for_agent(&config, None).is_err());
        assert_events(
            "config manager",
            std::iter::from_fn(|| rx.try_recv().ok()).collect(),
        );

        let _manager = TranscriptionManager::empty().with_typed_providers(&typed);
        assert_events(
            "builder",
            std::iter::from_fn(|| rx.try_recv().ok()).collect(),
        );
    }

    #[tokio::test]
    async fn typed_registration_defaults_and_language_hints() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let base = zeroclaw_config::schema::TranscriptionProviderConfig {
            api_key: Some("test-key".to_string()),
            language: Some("it".to_string()),
            ..zeroclaw_config::schema::TranscriptionProviderConfig::default()
        };

        let groq = GroqProvider::from_typed_config(
            "default",
            &zeroclaw_config::schema::GroqTranscriptionProviderConfig {
                base: base.clone(),
                model: Some("   ".to_string()),
            },
        )
        .unwrap();
        assert_eq!(groq.client.model, "whisper-large-v3-turbo");

        let openai = OpenAiWhisperProvider::from_typed_config(
            "default",
            &zeroclaw_config::schema::OpenAiTranscriptionProviderConfig {
                base: base.clone(),
                model: Some(String::new()),
            },
        )
        .unwrap();
        assert_eq!(openai.client.model, "whisper-1");
        assert_eq!(openai.client.language.as_deref(), Some("it"));

        let mut deepgram = DeepgramProvider::from_typed_config(
            "default",
            &zeroclaw_config::schema::DeepgramTranscriptionProviderConfig {
                base: base.clone(),
                model: Some("\t".to_string()),
            },
        )
        .unwrap();
        assert_eq!(deepgram.model, "nova-2");
        assert_eq!(deepgram.language_query(), ("language", "it"));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "ciao",
                "results": {"channels": [{"alternatives": [{"transcript": "ciao"}]}]}
            })))
            .mount(&server)
            .await;
        let mut openai = openai;
        openai.client.endpoint = format!("{}/openai", server.uri());
        deepgram.api_url = format!("{}/deepgram", server.uri());
        openai.transcribe(b"audio", "voice.wav").await.unwrap();
        deepgram.transcribe(b"audio", "voice.wav").await.unwrap();
        deepgram.language = None;
        deepgram.transcribe(b"audio", "voice.wav").await.unwrap();
        assert_eq!(deepgram.language_query(), ("detect_language", "true"));

        let requests = server.received_requests().await.unwrap();
        let multipart = String::from_utf8_lossy(&requests[0].body);
        assert!(multipart.contains("name=\"language\""));
        assert!(multipart.contains("\r\n\r\nit\r\n"));
        assert!(
            requests[1]
                .url
                .query_pairs()
                .any(|(key, value)| key == "language" && value == "it")
        );
        assert!(
            requests[2]
                .url
                .query_pairs()
                .any(|(key, value)| key == "detect_language" && value == "true")
        );

        let google = GoogleSttProvider::from_typed_config(
            "default",
            &zeroclaw_config::schema::GoogleTranscriptionProviderConfig {
                base: zeroclaw_config::schema::TranscriptionProviderConfig {
                    language: Some("  ".to_string()),
                    ..base
                },
            },
        )
        .unwrap();
        assert_eq!(google.language_code, "en-US");
    }

    #[tokio::test]
    async fn whisper_providers_send_initial_prompt_as_prompt_field() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "ok"
            })))
            .mount(&server)
            .await;

        let base = |prompt: &str| zeroclaw_config::schema::TranscriptionProviderConfig {
            api_key: Some("test-key".to_string()),
            initial_prompt: Some(prompt.to_string()),
            ..zeroclaw_config::schema::TranscriptionProviderConfig::default()
        };

        let mut legacy_groq = GroqProvider::from_config(
            "groq",
            &TranscriptionConfig {
                api_key: Some("test-key".to_string()),
                initial_prompt: Some("ZeroClaw".to_string()),
                ..TranscriptionConfig::default()
            },
        )
        .unwrap();
        let mut typed_groq = GroqProvider::from_typed_config(
            "default",
            &zeroclaw_config::schema::GroqTranscriptionProviderConfig {
                base: base("  Kubernetes  "),
                model: None,
            },
        )
        .unwrap();
        let mut typed_openai = OpenAiWhisperProvider::from_typed_config(
            "default",
            &zeroclaw_config::schema::OpenAiTranscriptionProviderConfig {
                base: base("PostgreSQL"),
                model: None,
            },
        )
        .unwrap();
        let mut blank_openai = OpenAiWhisperProvider::from_typed_config(
            "default",
            &zeroclaw_config::schema::OpenAiTranscriptionProviderConfig {
                base: base(" \t "),
                model: None,
            },
        )
        .unwrap();

        for provider in [&mut legacy_groq, &mut typed_groq] {
            provider.client.endpoint = format!("{}/groq", server.uri());
            provider.transcribe(b"audio", "voice.wav").await.unwrap();
        }
        for provider in [&mut typed_openai, &mut blank_openai] {
            provider.client.endpoint = format!("{}/openai", server.uri());
            provider.transcribe(b"audio", "voice.wav").await.unwrap();
        }

        let requests = server.received_requests().await.unwrap();
        let bodies: Vec<_> = requests
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        for (body, expected) in bodies.iter().zip(["ZeroClaw", "Kubernetes", "PostgreSQL"]) {
            assert!(body.contains("name=\"prompt\""), "missing prompt: {body}");
            assert!(
                body.contains(&format!("\r\n\r\n{expected}\r\n")),
                "prompt should be {expected:?}: {body}"
            );
        }
        assert!(
            !bodies[3].contains("name=\"prompt\""),
            "a blank initial_prompt must not be sent: {}",
            bodies[3]
        );
    }

    #[test]
    fn google_stt_request_uses_sensitive_header_without_url_credential() {
        let provider = GoogleSttProvider {
            alias: "default".to_string(),
            api_key: "api-key-123".to_string(),
            endpoint: GOOGLE_STT_ENDPOINT.to_string(),
            language_code: "en-US".to_string(),
            request_timeout_secs: None,
        };
        let body = serde_json::json!({
            "config": { "languageCode": "en-US" },
            "audio": { "content": "dGVzdA==" },
        });

        let request = provider.build_request(&body).unwrap().build().unwrap();

        assert_eq!(request.url().as_str(), GOOGLE_STT_ENDPOINT);
        assert!(!request.url().as_str().contains("api-key-123"));
        assert!(!request.url().query_pairs().any(|(name, _)| name == "key"));

        let header = request
            .headers()
            .get(GOOGLE_API_KEY_HEADER)
            .expect("Google API key header");
        assert_eq!(header.to_str().unwrap(), "api-key-123");
        assert!(header.is_sensitive());

        let payload = request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .expect("JSON request body should be buffered");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(payload).unwrap(),
            body
        );
    }

    #[test]
    fn google_stt_request_rejects_malformed_header_without_echoing_key() {
        let api_key = "api-key-123\r\nleaked";
        let provider = GoogleSttProvider {
            alias: "default".to_string(),
            api_key: api_key.to_string(),
            endpoint: GOOGLE_STT_ENDPOINT.to_string(),
            language_code: "en-US".to_string(),
            request_timeout_secs: None,
        };

        let err = match provider.build_request(&serde_json::json!({})) {
            Ok(_) => panic!("malformed Google STT API key should be rejected"),
            Err(err) => err,
        };
        assert_eq!(
            err.to_string(),
            "Google STT API key contains invalid header characters"
        );
        assert!(!err.to_string().contains(api_key));
    }

    #[test]
    fn manager_rejects_zero_global_max_audio_bytes() {
        let config = TranscriptionConfig {
            max_audio_bytes: Some(0),
            ..TranscriptionConfig::default()
        };

        let err = match TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        ) {
            Ok(_) => panic!("expected zero max_audio_bytes to fail manager construction"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("transcription.max_audio_bytes must be greater than zero"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn manager_global_max_audio_bytes_rejects_over_limit_before_provider_dispatch() {
        let (manager, calls) = manager_with_static_provider(Some(3));
        let err = manager
            .transcribe_with_provider(&[0u8; 4], "voice.ogg", "static")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Audio file too large"),
            "got: {err}"
        );
        assert!(err.to_string().contains("global max 3"), "got: {err}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn manager_global_max_audio_bytes_allows_exact_limit() {
        let (manager, calls) = manager_with_static_provider(Some(4));
        let result = manager
            .transcribe_with_provider(&[0u8; 4], "voice.ogg", "static")
            .await
            .unwrap();
        assert_eq!(result, "under cap");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn manager_transcribe_enforces_global_max_audio_bytes() {
        let (manager, calls) = manager_with_static_provider(Some(2));
        let manager = manager.with_agent_transcription_provider("static");
        let err = manager
            .transcribe(&[0u8; 3], "voice.ogg")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Audio file too large"),
            "got: {err}"
        );
        assert!(err.to_string().contains("global max 2"), "got: {err}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn validate_audio_rejects_oversized() {
        let big = vec![0u8; MAX_AUDIO_BYTES + 1];
        let err = validate_audio(&big, "test.ogg").unwrap_err();
        assert!(err.to_string().contains("too large"));
    }

    #[test]
    fn validate_audio_rejects_unsupported_format() {
        let data = vec![0u8; 100];
        let err = validate_audio(&data, "test.aac").unwrap_err();
        assert!(err.to_string().contains("Unsupported audio format"));
    }

    #[test]
    fn validate_audio_accepts_supported_format() {
        let data = vec![0u8; 100];
        let (name, mime) = validate_audio(&data, "test.ogg").unwrap();
        assert_eq!(name, "test.ogg");
        assert_eq!(mime, "audio/ogg");
    }

    #[test]
    fn validate_audio_normalizes_oga() {
        let data = vec![0u8; 100];
        let (name, mime) = validate_audio(&data, "voice.oga").unwrap();
        assert_eq!(name, "voice.ogg");
        assert_eq!(mime, "audio/ogg");
    }

    #[test]
    fn backward_compat_config_defaults_unchanged() {
        let config = TranscriptionConfig::default();
        assert!(!config.enabled);
        assert!(config.api_key.is_none());
        assert!(config.api_url.contains("groq.com"));
        assert_eq!(config.model, "whisper-large-v3-turbo");
        // TranscriptionConfig has no global default-provider field;
        // per-agent `transcription_provider` is the only selector.
        assert!(config.openai.is_none());
        assert!(config.deepgram.is_none());
        assert!(config.assemblyai.is_none());
        assert!(config.google.is_none());
        assert!(config.local_whisper.is_none());
        assert!(!config.transcribe_non_ptt_audio);
    }

    // ── LocalWhisperProvider tests (TDD — added below as red/green cycles) ──

    fn local_whisper_config(url: &str) -> zeroclaw_config::schema::LocalWhisperConfig {
        zeroclaw_config::schema::LocalWhisperConfig {
            model: None,
            url: url.to_string(),
            bearer_token: Some("test-token".to_string()),
            max_audio_bytes: 10 * 1024 * 1024,
            timeout_secs: 30,
        }
    }

    #[test]
    fn local_whisper_rejects_empty_url() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.url = String::new();
        let err = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("`url` must not be empty"),
            "got: {err}"
        );
    }

    #[test]
    fn local_whisper_rejects_invalid_url() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.url = "not-a-url".to_string();
        let err = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .err()
            .unwrap();
        assert!(err.to_string().contains("invalid `url`"), "got: {err}");
    }

    #[test]
    fn local_whisper_rejects_non_http_url() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.url = "ftp://10.10.0.1:8001/v1/transcribe".to_string();
        let err = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .err()
            .unwrap();
        assert!(err.to_string().contains("http or https"), "got: {err}");
    }

    // These two cases previously asserted that a missing or empty
    // `bearer_token` was a hard error. That contract made the primary
    // local_whisper deployment — whisper.cpp's own loopback server, which has
    // no authentication — impossible to configure: the field could be neither
    // omitted nor left blank. The tests are inverted rather than deleted so the
    // reversal of intent stays visible in history.
    #[test]
    fn local_whisper_accepts_empty_bearer_token_as_absent() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.bearer_token = Some(String::new());
        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .expect("empty bearer_token must be accepted as 'no auth'");
        assert!(
            provider.bearer_token.is_none(),
            "empty token must normalize to None, not Some(\"\")"
        );
    }

    #[test]
    fn local_whisper_accepts_whitespace_bearer_token_as_absent() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.bearer_token = Some("   ".to_string());
        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .expect("whitespace-only bearer_token must be accepted as 'no auth'");
        assert!(
            provider.bearer_token.is_none(),
            "whitespace-only token must normalize to None"
        );
    }

    #[test]
    fn local_whisper_accepts_missing_bearer_token() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.bearer_token = None;
        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .expect("absent bearer_token must be accepted — whisper.cpp needs no auth");
        assert!(provider.bearer_token.is_none());
    }

    #[test]
    fn local_whisper_preserves_configured_bearer_token() {
        // The inverse must still hold: a real token is kept verbatim, so
        // deployments behind an authenticating proxy are unaffected.
        let cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();
        assert_eq!(provider.bearer_token.as_deref(), Some("test-token"));
    }

    #[test]
    fn local_whisper_rejects_zero_max_audio_bytes() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.max_audio_bytes = 0;
        let err = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("`max_audio_bytes` must be greater than zero"),
            "got: {err}"
        );
    }

    #[test]
    fn local_whisper_rejects_zero_timeout() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.timeout_secs = 0;
        let err = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("`timeout_secs` must be greater than zero"),
            "got: {err}"
        );
    }

    // ── LocalWhisper `Default` must use the serde-default values, not
    //    the Rust `usize`/`u64` zeros. `#[serde(default = "...")]` only
    //    fires for deserialization; without a manual `Default` impl that
    //    delegates to the helpers, `Config::init_defaults` materializes
    //    `Some(LocalWhisperConfig { max_audio_bytes: 0, timeout_secs: 0,
    //    .. })`, the parent `[transcription]` block is poisoned at load,
    //    and `transcription.enabled` silently flips to `false`
    //    regardless of operator intent.

    #[test]
    fn local_whisper_default_uses_serde_defaults_not_rust_zero() {
        let cfg = zeroclaw_config::schema::LocalWhisperConfig::default();
        assert_eq!(
            cfg.max_audio_bytes,
            25 * 1024 * 1024,
            "Rust default must reuse the serde-default value (25 MB); got {}",
            cfg.max_audio_bytes
        );
        assert_eq!(
            cfg.timeout_secs, 300,
            "Rust default must reuse the serde-default value (300 s); got {}",
            cfg.timeout_secs
        );
        assert_eq!(
            cfg.bearer_token, None,
            "bearer_token stays None by default (unauthenticated local endpoint)"
        );
        assert!(
            cfg.url.is_empty(),
            "url stays empty (no working endpoint at config-init time)"
        );
    }

    #[test]
    fn local_whisper_provider_accepts_config_init_default_after_url_and_token_filled() {
        // Mirrors the post-init state from a `zeroclaw config init
        // transcription.local_whisper` followed by the operator setting
        // `url` and `bearer_token`: the scaffolded `max_audio_bytes` /
        // `timeout_secs` defaults must already be valid, so from_config
        // succeeds without manual adjustment.
        let cfg = zeroclaw_config::schema::LocalWhisperConfig {
            url: "http://127.0.0.1:9999/v1/transcribe".to_string(),
            bearer_token: Some("test-token".to_string()),
            ..zeroclaw_config::schema::LocalWhisperConfig::default()
        };

        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .expect("config-init default must be loadable once url + bearer_token are set");
        assert_eq!(provider.max_audio_bytes, 25 * 1024 * 1024);
        assert_eq!(provider.timeout_secs, 300);
    }

    #[test]
    fn typed_local_whisper_default_uses_serde_defaults_not_rust_zero() {
        // Same shape contract as `local_whisper_default_uses_serde_defaults_not_rust_zero`,
        // applied to the typed provider surface
        // (`[providers.transcription.local_whisper.<alias>]`). The
        // `Configurable` macro emits `<T as Default>::default()` for newly
        // scaffolded `create_map_key(...)` entries, so a regression to
        // `#[derive(Default)]` here would let `max_audio_bytes = 0` /
        // `timeout_secs = 0` leak through into a typed map entry the same
        // way it did through the legacy `Default::default()` path.
        let cfg = zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig::default();
        assert_eq!(
            cfg.max_audio_bytes,
            25 * 1024 * 1024,
            "typed provider default must reuse the serde-default value (25 MB); got {}",
            cfg.max_audio_bytes
        );
        assert_eq!(
            cfg.timeout_secs, 300,
            "typed provider default must reuse the serde-default value (300 s); got {}",
            cfg.timeout_secs
        );
        assert!(
            cfg.uri.is_empty(),
            "uri stays empty (no working endpoint at config-init time)"
        );
        assert_eq!(
            cfg.bearer_token, None,
            "bearer_token stays None by default (unauthenticated local endpoint)"
        );
        assert_eq!(
            cfg.language, None,
            "language stays None (operator opts in per-deployment)"
        );
    }

    #[test]
    fn typed_local_whisper_provider_accepts_default_after_uri_and_token_filled() {
        // A freshly scaffolded `[providers.transcription.local_whisper.<alias>]`
        // map entry — what the `Configurable` macro writes when `create_map_key`
        // opens a new alias — must already pass `LocalWhisperProvider::from_typed_config`
        // once the operator fills `uri` and `bearer_token`. A regression to
        // `Default::default()` would produce `max_audio_bytes = 0` and
        // `timeout_secs = 0`; the typed-config bridge forwards those zeros
        // into `LocalWhisperProvider::from_config`, which rejects them at
        // load, and the alias landed in `dropped_config: providers.transcription.local_whisper`.
        let cfg = zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig {
            uri: "http://127.0.0.1:9999/v1/transcribe".to_string(),
            bearer_token: Some("test-token".to_string()),
            ..zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig::default()
        };

        let provider = LocalWhisperProvider::from_typed_config("local_whisper", &cfg).expect(
            "typed provider config-init default must be loadable once uri + bearer_token are set",
        );
        assert_eq!(provider.max_audio_bytes, 25 * 1024 * 1024);
        assert_eq!(provider.timeout_secs, 300);
        assert_eq!(provider.url, "http://127.0.0.1:9999/v1/transcribe");
        assert_eq!(provider.bearer_token.as_deref(), Some("test-token"));
    }

    /// Wire-contract regression for `[providers.transcription.local_whisper.<alias>]`:
    /// when `model` is configured it MUST appear as a multipart form field.
    /// Strict OpenAI-compatible local servers (e.g. oMLX hosting
    /// `Qwen3-ASR-1.7B-6bit`) reject uploads that omit it with
    /// `422 body -> model: Field required`, and the failure previously fell
    /// through as silent no-transcription (raw voice notes landing as
    /// documents with no operator-visible error).
    #[tokio::test]
    async fn local_whisper_sends_configured_model_on_the_wire() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "hello from qwen asr"
            })))
            .mount(&server)
            .await;

        let provider = LocalWhisperProvider::from_typed_config(
            "local_whisper",
            &zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig {
                uri: format!("{}/v1/audio/transcriptions", server.uri()),
                bearer_token: None,
                model: Some("Qwen3-ASR-1.7B-6bit".to_string()),
                ..zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig::default()
            },
        )
        .expect("typed local_whisper config with model must load");

        let text = provider
            .transcribe(b"fake-ogg-bytes", "voice.ogg")
            .await
            .expect("transcription request must succeed");
        assert_eq!(text, "hello from qwen asr");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let multipart = String::from_utf8_lossy(&requests[0].body);
        assert!(
            multipart.contains("name=\"model\""),
            "multipart body must carry a model field;\ngot:\n{multipart}"
        );
        assert!(
            multipart.contains("\r\n\r\nQwen3-ASR-1.7B-6bit\r\n"),
            "model field value must be the configured model id;\ngot:\n{multipart}"
        );
    }

    /// The flip side of the wire contract: when `model` is unset the field
    /// MUST NOT be sent — `whisper.cpp`'s own server takes no model
    /// selector, and the legacy wire shape is a compatibility contract
    /// existing self-hosted deployments rely on.
    #[tokio::test]
    async fn local_whisper_omits_model_when_unset() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "legacy ok"
            })))
            .mount(&server)
            .await;

        let provider = LocalWhisperProvider::from_typed_config(
            "local_whisper",
            &zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig {
                uri: format!("{}/v1/transcribe", server.uri()),
                bearer_token: None,
                ..zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig::default()
            },
        )
        .expect("default local_whisper config must load");

        let text = provider
            .transcribe(b"fake-ogg-bytes", "voice.ogg")
            .await
            .expect("legacy wire shape must still succeed");
        assert_eq!(text, "legacy ok");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let multipart = String::from_utf8_lossy(&requests[0].body);
        assert!(
            !multipart.contains("name=\"model\""),
            "unset model must not appear on the wire;\ngot:\n{multipart}"
        );
    }

    /// `model` normalization mirrors `bearer_token`: a blank value means "not
    /// configured" rather than a literal empty selector, so clearing the key in
    /// TOML cannot produce a `model=""` field that a strict server rejects.
    #[test]
    fn local_whisper_treats_blank_model_as_unset() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.model = Some("   ".to_string());
        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .expect("blank model must be accepted as 'not configured'");
        assert!(
            provider.model.is_none(),
            "whitespace-only model must normalize to None"
        );
    }

    /// Surrounding whitespace is trimmed rather than forwarded verbatim — a
    /// padded `model = " Qwen3-ASR-1.7B-6bit "` in TOML must reach the wire (and
    /// the server's model registry lookup) unpadded.
    #[test]
    fn local_whisper_trims_configured_model() {
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.model = Some("  Qwen3-ASR-1.7B-6bit  ".to_string());
        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg)
            .expect("padded model must load");
        assert_eq!(provider.model.as_deref(), Some("Qwen3-ASR-1.7B-6bit"));
    }

    /// Operator-path regression for the surface operators actually write:
    /// `model` in a `[providers.transcription.local_whisper.<alias>]` block
    /// must survive TOML deserialization and reach the wire. Without the
    /// struct field, serde drops the unknown key silently — config load
    /// succeeds, and the omission only shows up as a 422 from a strict
    /// OpenAI-compatible server at request time.
    #[tokio::test]
    async fn typed_local_whisper_model_survives_toml_and_reaches_the_wire() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "toml model ok"
            })))
            .mount(&server)
            .await;

        let cfg: zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig =
            toml::from_str(&format!(
                "uri = \"{}/v1/audio/transcriptions\"\nmodel = \"Qwen3-ASR-1.7B-6bit\"\n",
                server.uri()
            ))
            .expect("typed local_whisper TOML carrying `model` must deserialize");
        assert_eq!(
            cfg.model.as_deref(),
            Some("Qwen3-ASR-1.7B-6bit"),
            "`model` must not be dropped as an unknown key"
        );

        let provider = LocalWhisperProvider::from_typed_config("local_whisper", &cfg)
            .expect("TOML-configured typed provider must load");
        let text = provider
            .transcribe(b"fake-ogg-bytes", "voice.ogg")
            .await
            .expect("transcription request must succeed");
        assert_eq!(text, "toml model ok");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let multipart = String::from_utf8_lossy(&requests[0].body);
        assert!(
            multipart.contains("\r\n\r\nQwen3-ASR-1.7B-6bit\r\n"),
            "TOML-configured model must reach the multipart body;\ngot:\n{multipart}"
        );
    }

    /// Child-struct serde round-trip: TOML serialize + deserialize on a
    /// `LocalWhisperConfig` whose numeric fields were populated via
    /// `..LocalWhisperConfig::default()`. This pins the contract that
    /// `Default` reuses the same serde-default helpers the deserializer
    /// does — the round-tripped values match the originals, no zero-
    /// value leakage.
    #[test]
    fn local_whisper_serde_round_trip() {
        let scaffolded = zeroclaw_config::schema::LocalWhisperConfig {
            url: "http://127.0.0.1:9999/v1/transcribe".to_string(),
            bearer_token: Some("test-token".to_string()),
            ..zeroclaw_config::schema::LocalWhisperConfig::default()
        };

        let toml_str =
            toml::to_string(&scaffolded).expect("LocalWhisperConfig must serialize to TOML");
        assert!(
            toml_str.contains("max_audio_bytes = 26214400"),
            "config init TOML must contain max_audio_bytes = 26214400;\ngot:\n{toml_str}"
        );
        assert!(
            toml_str.contains("timeout_secs = 300"),
            "config init TOML must contain timeout_secs = 300;\ngot:\n{toml_str}"
        );

        let reloaded: zeroclaw_config::schema::LocalWhisperConfig =
            toml::from_str(&toml_str).expect("round-tripped TOML must deserialize");
        assert_eq!(reloaded.max_audio_bytes, 25 * 1024 * 1024);
        assert_eq!(reloaded.timeout_secs, 300);
        assert_eq!(reloaded.url, "http://127.0.0.1:9999/v1/transcribe");
        assert_eq!(reloaded.bearer_token.as_deref(), Some("test-token"));

        let provider = LocalWhisperProvider::from_config("local_whisper", &reloaded)
            .expect("round-tripped config-init default must be loadable");
        assert_eq!(provider.max_audio_bytes, 25 * 1024 * 1024);
        assert_eq!(provider.timeout_secs, 300);
    }

    /// Production-boundary regression: the scaffolded `[transcription]`
    /// section must survive the same write→load cycle the daemon performs,
    /// without the resilient loader dropping it (`dropped_config:
    /// transcription`).
    ///
    /// The test walks the production paths end to end, in the same order
    /// the CLI and daemon hit them:
    ///
    /// 1. **Pre-existing config.toml** — `Config::load_or_init` has
    ///    already created `config.toml` before any `zeroclaw config`
    ///    subcommand runs, so every `save_dirty()` below takes the
    ///    incremental existing-document path (`apply_dirty_path`), never
    ///    the full-save fallback for a missing file.
    /// 2. **Scaffold + persist** — `Config::init_defaults(Some(
    ///    "transcription.local_whisper"))` is the exact call the
    ///    `zeroclaw config init <section>` handler makes
    ///    (`ConfigCommands::Init` in `src/main.rs`), persisted through
    ///    the same `mark_dirty`/`save_dirty` path the handler uses.
    /// 3. **Operator edits** — `set_prop_persistent` is the exact call
    ///    the `zeroclaw config set <path> <value>` handler makes
    ///    (`ConfigCommands::Set`): it sets the field and marks that path
    ///    dirty, so `transcription.enabled` is persisted as its own dirty
    ///    path rather than riding along on a full save.
    /// 4. **Resilient load** — `migration::migrate_to_current_salvaged`
    ///    is the exact call `Config::load_or_init` makes when the daemon
    ///    boots; its returned `dropped` list is the source of the
    ///    `dropped_config: <path>` WARN events (migration.rs), so
    ///    asserting the list does not contain `transcription` asserts
    ///    the absence of that named log event at its source.
    #[tokio::test]
    async fn local_whisper_config_init_preserves_provider_entry() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let config_path = tmp.path().join("config.toml");
        let mut config = Config {
            config_path: config_path.clone(),
            providers: toml::from_str(
                r#"
[connections."asr.local"]
kind = "local_whisper"
uri = "http://127.0.0.1:9999/v1/transcribe"
auth = { mode = "api_key", api_key = "test-token" }
[models."asr.local"]
capability = "asr"
provider = "asr.local"
model = "whisper"
[connections."asr.local".api.asr]
request_timeout_secs = 300
max_audio_bytes = 26214400
"#,
            )
            .expect("canonical local whisper fixture parses"),
            ..Config::default()
        };
        config.transcription.enabled = true;
        config.save().await.expect("canonical config must persist");

        let contents =
            std::fs::read_to_string(&config_path).expect("persisted config.toml must be readable");
        let salvage = zeroclaw_config::migration::migrate_to_current_salvaged(&contents);
        assert!(
            !salvage
                .dropped
                .iter()
                .any(|path| path.starts_with("providers.connections")),
            "resilient load must not drop the canonical provider entry, dropped: {:?}",
            salvage.dropped
        );
        assert!(salvage.dropped_security.is_empty());

        let loaded = salvage.config;
        assert!(loaded.transcription.enabled);
        let registry = loaded.provider_registry().expect("canonical registry");
        let resolved = registry
            .resolve_asr(&"asr.local".into())
            .expect("local whisper model must resolve");
        assert_eq!(
            resolved.selection.connection.uri(),
            Some("http://127.0.0.1:9999/v1/transcribe")
        );
        let manager = TranscriptionManager::from_config_for_agent(&loaded, None)
            .expect("resilient-loaded local whisper config must be loadable");
        assert!(manager.available_providers().contains(&"asr.local"));
    }

    #[test]
    fn local_whisper_registered_when_config_present() {
        let config = TranscriptionConfig {
            local_whisper: Some(local_whisper_config("http://127.0.0.1:9999/v1/transcribe")),
            enabled: true,
            ..TranscriptionConfig::default()
        };

        let manager = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .unwrap();
        assert!(
            manager.available_providers().contains(&"asr.local_whisper"),
            "expected local_whisper in {:?}",
            manager.available_providers()
        );
    }

    #[test]
    fn local_whisper_misconfigured_section_fails_manager_construction() {
        // A misconfigured local_whisper section logs a warning and skips
        // registration. When transcription is enabled and no other provider
        // section is set, the safety net in TranscriptionManager surfaces
        // the error rather than returning a useless empty manager.
        //
        // The trigger is an INVALID URL SCHEME. This test previously used an
        // empty `bearer_token`, which is no longer a misconfiguration: a
        // loopback whisper.cpp server has no auth, so a blank token is the
        // normal case. Re-anchored on a defect that is still genuinely a
        // defect, so the safety-net invariant keeps being tested instead of
        // being deleted along with the obsolete trigger.
        let mut bad_cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        bad_cfg.url = "ftp://127.0.0.1:9999/v1/transcribe".to_string();
        let config = TranscriptionConfig {
            local_whisper: Some(bad_cfg),
            enabled: true,
            ..TranscriptionConfig::default()
        };

        let err = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .err()
        .unwrap();
        assert!(
            err.to_string().contains("no ASR model is available"),
            "expected no available ASR model from manager safety net, got: {err}"
        );
    }

    #[test]
    fn local_whisper_registers_with_blank_bearer_token() {
        // The regression this PR exists to prevent: a blank token must produce
        // a WORKING provider, not a skipped one. Before the fix this config
        // logged "local_whisper config invalid, provider skipped" and left the
        // agent with no STT at all while looking healthy.
        let mut cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        cfg.bearer_token = Some(String::new());
        let config = TranscriptionConfig {
            local_whisper: Some(cfg),
            enabled: true,
            ..TranscriptionConfig::default()
        };

        let manager = TranscriptionManager::from_config_for_agent(
            &Config::from_transcription_input(&config),
            None,
        )
        .expect("blank bearer_token must not prevent provider registration");
        assert!(
            manager.available_providers().contains(&"asr.local_whisper"),
            "expected local_whisper registered with a blank token, got {:?}",
            manager.available_providers()
        );
    }

    #[test]
    fn validate_audio_still_enforces_25mb_cap() {
        // Regression: extracting resolve_audio_format() must not weaken validate_audio().
        let at_limit = vec![0u8; MAX_AUDIO_BYTES];
        assert!(validate_audio(&at_limit, "test.ogg").is_ok());
        let over_limit = vec![0u8; MAX_AUDIO_BYTES + 1];
        let err = validate_audio(&over_limit, "test.ogg").unwrap_err();
        assert!(err.to_string().contains("too large"));
    }

    #[tokio::test]
    async fn local_whisper_rejects_oversized_audio() {
        let cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        let transcription_provider =
            LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();
        let big = vec![0u8; cfg.max_audio_bytes + 1];
        let err = transcription_provider
            .transcribe(&big, "voice.ogg")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("too large"), "got: {err}");
    }

    #[tokio::test]
    async fn local_whisper_rejects_unsupported_format() {
        let cfg = local_whisper_config("http://127.0.0.1:9999/v1/transcribe");
        let transcription_provider =
            LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();
        let data = vec![0u8; 100];
        let err = transcription_provider
            .transcribe(&data, "voice.aiff")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Unsupported audio format"),
            "got: {err}"
        );
    }

    // ── LocalWhisperProvider HTTP mock tests ────────────────────

    #[tokio::test]
    async fn local_whisper_omits_auth_header_when_no_token() {
        // The wire-level half of the fix. `from_config` accepting `None` is not
        // enough: what matters is that no `Authorization` header reaches the
        // server. This mock only matches requests WITHOUT that header, so if
        // the header is ever sent again the request goes unmatched and the call
        // fails — catching a regression the unit test alone cannot see.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/inference"))
            .and(|req: &wiremock::Request| !req.headers.contains_key("authorization"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "sin auth"})),
            )
            .mount(&server)
            .await;

        let mut cfg = local_whisper_config(&format!("{}/inference", server.uri()));
        cfg.bearer_token = None;
        let provider = LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();

        let result = provider
            .transcribe(b"fake-audio", "voice.ogg")
            .await
            .expect("request without Authorization must succeed against an unauthenticated server");
        assert_eq!(result, "sin auth");
    }

    #[tokio::test]
    async fn local_whisper_returns_text_from_response() {
        use wiremock::matchers::{header_exists, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/transcribe"))
            .and(header_exists("authorization"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "hello world"})),
            )
            .mount(&server)
            .await;

        let cfg = local_whisper_config(&format!("{}/v1/transcribe", server.uri()));
        let transcription_provider =
            LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();

        let result = transcription_provider
            .transcribe(b"fake-audio", "voice.ogg")
            .await
            .unwrap();
        assert_eq!(result, "hello world");
    }

    #[tokio::test]
    async fn local_whisper_sends_bearer_auth_header() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/transcribe"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "auth ok"})),
            )
            .mount(&server)
            .await;

        let cfg = local_whisper_config(&format!("{}/v1/transcribe", server.uri()));
        let transcription_provider =
            LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();

        let result = transcription_provider
            .transcribe(b"fake-audio", "voice.ogg")
            .await
            .unwrap();
        assert_eq!(result, "auth ok");
    }

    #[tokio::test]
    async fn local_whisper_propagates_http_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/transcribe"))
            .respond_with(
                ResponseTemplate::new(503).set_body_json(
                    serde_json::json!({"error": {"message": "service unavailable"}}),
                ),
            )
            .mount(&server)
            .await;

        let cfg = local_whisper_config(&format!("{}/v1/transcribe", server.uri()));
        let transcription_provider =
            LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();

        let err = transcription_provider
            .transcribe(b"fake-audio", "voice.ogg")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("503") || err.to_string().contains("service unavailable"),
            "expected HTTP error, got: {err}"
        );
    }

    #[tokio::test]
    async fn local_whisper_propagates_non_json_http_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/transcribe"))
            .respond_with(
                ResponseTemplate::new(502)
                    .set_body_string("Bad Gateway")
                    .insert_header("content-type", "text/plain"),
            )
            .mount(&server)
            .await;

        let cfg = local_whisper_config(&format!("{}/v1/transcribe", server.uri()));
        let transcription_provider =
            LocalWhisperProvider::from_config("local_whisper", &cfg).unwrap();

        let err = transcription_provider
            .transcribe(b"fake-audio", "voice.ogg")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("502"), "got: {err}");
        assert!(
            err.to_string().contains("Bad Gateway"),
            "expected plain-text body in error, got: {err}"
        );
    }

    #[tokio::test]
    async fn with_typed_providers_registers_dotted_alias_keys() {
        use zeroclaw_config::providers::TranscriptionProviders;
        use zeroclaw_config::schema::{
            GroqTranscriptionProviderConfig, TranscriptionProviderConfig,
        };

        let mut typed = TranscriptionProviders::default();
        typed.groq.insert(
            "default".to_string(),
            GroqTranscriptionProviderConfig {
                base: TranscriptionProviderConfig {
                    api_key: Some("gsk_test_key".to_string()),
                    language: None,
                    initial_prompt: None,
                },
                model: Some("whisper-large-v3-turbo".to_string()),
            },
        );

        // new() would fail (transcription.enabled=false, no api_key) — build
        // an empty manager shell directly, then apply typed providers.
        let manager = TranscriptionManager {
            transcription_providers: std::collections::HashMap::new(),
            max_audio_bytes: None,
            agent_transcription_provider: String::new(),
        }
        .with_typed_providers(&typed);

        // The typed groq.default must be reachable under the dotted key.
        assert!(
            manager.transcription_providers.contains_key("groq.default"),
            "typed provider must be registered under 'groq.default'"
        );

        // Binding the dotted alias and calling transcribe must reach the
        // provider (not fail with "no transcription_provider configured").
        let manager = manager.with_agent_transcription_provider("groq.default");
        let result = manager.transcribe(b"", "voice.wav").await;
        let err = result.unwrap_err().to_string();
        assert!(
            !err.contains("no transcription_provider configured"),
            "dotted alias must resolve; got: {err}"
        );
    }
}

#[cfg(test)]
mod channel_builder_tests {
    use super::*;

    fn channel_config() -> Config {
        serde_json::from_value(serde_json::json!({
            "providers": {
                "connections": {"audio": {"kind": "custom", "uri": "http://127.0.0.1:8000/v1"}},
                "models": {"asr.main": {"capability": "asr", "provider": "audio", "model": "whisper"}}
            }
        })).unwrap()
    }

    #[tokio::test]
    async fn canonical_local_whisper_preserves_optional_model_on_the_wire() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for model in [None, Some("Qwen3-ASR-1.7B-6bit")] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"text": "transcript"})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let config = Config {
                providers: serde_json::from_value(serde_json::json!({
                    "connections": {"whisper.local": {"kind": "local_whisper", "uri": server.uri()}},
                    "models": {"asr.local": {"capability": "asr", "provider": "whisper.local", "model": model}}
                }))
                .unwrap(),
                ..Config::default()
            };
            let manager = build_transcription_manager(&config, "asr.local").unwrap();
            assert_eq!(
                manager
                    .transcribe(b"audio bytes", "voice.ogg")
                    .await
                    .unwrap(),
                "transcript"
            );
            let requests = server.received_requests().await.unwrap();
            let multipart = String::from_utf8_lossy(&requests[0].body);
            assert_eq!(multipart.contains("name=\"model\""), model.is_some());
            if let Some(model) = model {
                assert!(multipart.contains(&format!("\r\n\r\n{model}\r\n")));
            }
        }
    }

    #[tokio::test]
    async fn canonical_channel_asr_uses_exact_model_reference_and_connection() {
        use wiremock::matchers::{body_string_contains, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer asr-test-key"))
            .and(body_string_contains("whisper-upstream"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "canonical transcript"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let config = Config {
            providers: serde_json::from_value(serde_json::json!({
                "connections": {"gateway.prod": {"kind": "custom", "uri": format!("{}/v1", server.uri()),
                    "auth": {"mode": "api_key", "api_key": "asr-test-key"}}},
                "models": {"asr.voice.us": {"capability": "asr", "provider": "gateway.prod", "model": "whisper-upstream"}},
            })).unwrap(),
            ..Config::default()
        };
        assert!(
            !config.transcription.enabled,
            "canonical ASR must not depend on legacy enablement"
        );
        let manager = build_transcription_manager(&config, "asr.voice.us").unwrap();
        assert_eq!(manager.agent_transcription_provider, "asr.voice.us");
        assert_eq!(
            manager
                .transcribe(b"audio bytes", "voice.wav")
                .await
                .unwrap(),
            "canonical transcript"
        );
        let auto_bound = build_transcription_manager(&config, "").unwrap();
        assert_eq!(auto_bound.agent_transcription_provider, "asr.voice.us");
    }

    #[test]
    fn an_explicit_registered_model_wins() {
        let manager = build_transcription_manager(&channel_config(), "asr.main").unwrap();
        assert_eq!(manager.agent_transcription_provider, "asr.main");
    }

    #[test]
    fn an_unregistered_preference_fails_at_construction() {
        let error = match build_transcription_manager(&channel_config(), "asr.missing") {
            Ok(_) => panic!("missing ASR model must be rejected"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("asr.missing"));
    }

    #[test]
    fn no_preference_binds_the_sole_model_and_leaves_several_unbound() {
        let sole = build_transcription_manager(&channel_config(), "").unwrap();
        assert_eq!(sole.agent_transcription_provider, "asr.main");
        let mut two = channel_config();
        two.providers.models.insert_canonical_model("asr.other".into(), serde_json::from_value(
            serde_json::json!({"capability": "asr", "provider": "audio", "model": "whisper-other"})
        ).unwrap());
        let manager = build_transcription_manager(&two, "").unwrap();
        assert_eq!(manager.available_providers().len(), 2);
        assert!(manager.agent_transcription_provider.is_empty());
    }

    #[test]
    fn an_enabled_manager_without_models_propagates_its_failure() {
        let mut config = Config::default();
        let disabled = build_transcription_manager(&config, "").unwrap();
        assert!(disabled.available_providers().is_empty());
        config.transcription.enabled = true;
        assert!(build_transcription_manager(&config, "").is_err());
    }

    // ── Failure classification ────────────────────────────────────

    #[test]
    fn http_status_classification_is_terminal_only_for_payload_specific_rejections() {
        for code in [413_u16, 415] {
            assert_eq!(
                classify_transcription_http_status(reqwest::StatusCode::from_u16(code).unwrap()),
                TranscriptionFailure::Permanent,
                "{code} rejects this payload no matter how often it is resent"
            );
        }
        // Everything else stays retryable: credential (401/403), rate-limit
        // (408/409/425/429), ambiguous 4xx, and every 5xx can resolve once
        // the deployment or the service recovers. A blanket 4xx rule would
        // discard those messages permanently - the distinction this
        // classification exists to keep.
        for code in [
            400_u16, 401, 403, 404, 408, 409, 422, 425, 429, 451, 500, 502, 503,
        ] {
            assert_eq!(
                classify_transcription_http_status(reqwest::StatusCode::from_u16(code).unwrap()),
                TranscriptionFailure::Transient,
                "{code} can resolve without changing the payload"
            );
        }
    }

    #[test]
    fn failure_kind_defaults_to_transient_without_classified_error_in_chain() {
        let plain = anyhow::Error::msg("Failed to send transcription request to Groq");
        assert_eq!(failure_kind(&plain), TranscriptionFailure::Transient);
        let wrapped = anyhow::Error::msg("outer context").context("inner");
        assert_eq!(failure_kind(&wrapped), TranscriptionFailure::Transient);
    }

    #[test]
    fn failure_kind_recovers_classification_through_context_layers() {
        let classified: anyhow::Error =
            TranscriptionError::permanent("Audio file too large (10 bytes, max 5)").into();
        let wrapped = classified.context("transcribe failed");
        assert_eq!(failure_kind(&wrapped), TranscriptionFailure::Permanent);
    }

    #[test]
    fn local_validation_rejections_are_classified_permanent() {
        let big = vec![0u8; MAX_AUDIO_BYTES + 1];
        let too_large = validate_audio(&big, "test.ogg").unwrap_err();
        assert_eq!(
            failure_kind(&too_large),
            TranscriptionFailure::Permanent,
            "the same bytes fail the byte cap deterministically"
        );
        let unsupported = validate_audio(&[0u8; 100], "test.aac").unwrap_err();
        assert_eq!(
            failure_kind(&unsupported),
            TranscriptionFailure::Permanent,
            "the same filename fails the format check deterministically"
        );
        // Error text must stay operator-readable through the typed wrapper.
        assert!(too_large.to_string().contains("too large"));
        assert!(unsupported.to_string().contains("Unsupported audio format"));
    }

    #[tokio::test]
    async fn whisper_style_http_errors_carry_the_classification() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(413).set_body_string("audio duration exceeds limit"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("internal"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
            .mount(&server)
            .await;

        let config = TranscriptionConfig {
            api_key: Some("test-groq-key".to_string()),
            api_url: server.uri(),
            ..TranscriptionConfig::default()
        };
        let provider = GroqProvider::from_config("groq", &config).unwrap();

        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(failure_kind(&err), TranscriptionFailure::Permanent);
        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(failure_kind(&err), TranscriptionFailure::Transient);
        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(failure_kind(&err), TranscriptionFailure::Transient);
    }

    #[tokio::test]
    async fn deepgram_non_json_413_is_classified_permanent() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // A proxy/CDN in front of Deepgram answers 413 with an HTML page.
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(413)
                    .set_body_string("<html>413 Request Entity Too Large</html>"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // A native Deepgram JSON error body keeps the vendor message readable.
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(413)
                    .set_body_json(serde_json::json!({"err_msg": "payload too large"})),
            )
            .mount(&server)
            .await;

        let provider = DeepgramProvider {
            alias: "deepgram".to_string(),
            api_url: server.uri(),
            api_key: "test-key".to_string(),
            model: "nova-2".to_string(),
            language: None,
            request_timeout_secs: None,
        };

        // Non-JSON 413: must NOT fall into the JSON-parse failure path (that
        // untyped error would classify as Transient and retry the same bytes).
        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(failure_kind(&err), TranscriptionFailure::Permanent);
        assert!(err.to_string().contains("413"));

        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(failure_kind(&err), TranscriptionFailure::Permanent);
        assert!(err.to_string().contains("payload too large"));
    }

    #[tokio::test]
    async fn assemblyai_upload_413_is_permanent_but_metadata_413_stays_transient() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // Case 1: the upload step carries raw audio bytes - a 413 there IS a
        // payload rejection and must classify permanent.
        Mock::given(method("POST"))
            .and(path("/v2/upload"))
            .respond_with(
                ResponseTemplate::new(413).set_body_string("nginx: 413 Request Entity Too Large"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // Case 2: upload succeeds, then the JSON metadata request is answered
        // with a non-JSON 413 - no audio bytes are involved, so this stays
        // retryable instead of acknowledging and dropping the audio.
        Mock::given(method("POST"))
            .and(path("/v2/upload"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"upload_url": "https://cdn.example/voice.ogg"}),
                ),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/transcript"))
            .respond_with(ResponseTemplate::new(413).set_body_string("<html>413</html>"))
            .mount(&server)
            .await;

        let provider = AssemblyAiProvider {
            alias: "assemblyai".to_string(),
            api_key: "test-key".to_string(),
            base_url: format!("{}/v2", server.uri()),
            transcript_url: format!("{}/v2/transcript", server.uri()),
            request_timeout_secs: None,
        };

        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(
            failure_kind(&err),
            TranscriptionFailure::Permanent,
            "upload-step 413 rejects the payload itself"
        );

        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(
            failure_kind(&err),
            TranscriptionFailure::Transient,
            "metadata-step 413 carries no audio and must stay retryable"
        );
    }

    #[tokio::test]
    async fn google_stt_non_json_413_is_classified_permanent() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(413).set_body_string("request too large"))
            .mount(&server)
            .await;

        let provider = GoogleSttProvider {
            alias: "google".to_string(),
            api_key: "test-key".to_string(),
            language_code: "en-US".to_string(),
            endpoint: server.uri(),
            request_timeout_secs: None,
        };

        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(failure_kind(&err), TranscriptionFailure::Permanent);
        assert!(err.to_string().contains("413"));
    }

    #[tokio::test]
    async fn google_stt_nested_error_message_stays_readable() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // The Google-style envelope nests the vendor message one level deep;
        // the detail extractor must pull it out instead of dumping the raw
        // JSON body into the error.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_json(
                serde_json::json!({"error": {"message": "upstream model unavailable"}}),
            ))
            .mount(&server)
            .await;

        let provider = GoogleSttProvider {
            alias: "google".to_string(),
            api_key: "test-key".to_string(),
            language_code: "en-US".to_string(),
            endpoint: server.uri(),
            request_timeout_secs: None,
        };

        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("500 Internal Server Error: upstream model unavailable"),
            "nested vendor message must be extracted, got: {err}"
        );
        assert!(
            !err.to_string().contains("\"error\""),
            "raw JSON envelope must not leak into the error, got: {err}"
        );
    }

    #[tokio::test]
    async fn deepgram_error_detail_is_capped_for_large_error_pages() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // A proxy/CDN error page can be arbitrarily large; the operator
        // detail must stay bounded instead of carrying the whole page.
        let page = format!("<html>{}</html>", "x".repeat(5_000));
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(413).set_body_string(page))
            .mount(&server)
            .await;

        let provider = DeepgramProvider {
            alias: "deepgram".to_string(),
            api_url: server.uri(),
            api_key: "test-key".to_string(),
            model: "nova-2".to_string(),
            language: None,
            request_timeout_secs: None,
        };

        let err = provider
            .transcribe(&[0u8; 16], "voice.ogg")
            .await
            .unwrap_err();
        assert_eq!(failure_kind(&err), TranscriptionFailure::Permanent);
        assert!(
            err.to_string().len() < 600,
            "error detail must be capped, got {} chars: {err}",
            err.to_string().len()
        );
    }
}

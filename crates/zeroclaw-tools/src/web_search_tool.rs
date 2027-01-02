mod aimlapi;
mod autom;
mod contextdev;
mod duckduckgo_lite;
mod exa;
mod parallel;
mod perplexity;
mod searchapi;
mod sofya;
mod specstream;
mod tinyfish;

use super::web_search_provider_routing::{
    SearchStatus, WebSearchProviderRoute, resolve_web_search_provider,
};
use crate::config_file;
use crate::helpers::response_body;
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use crate::util_helpers::truncate_with_ellipsis;
use async_trait::async_trait;
use regex::Regex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use zeroclaw_api::tool::{Tool, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::Config;
use zeroclaw_config::secrets::SecretStore;

// AnySearch skill protocol identifier. Keep this synchronized with the
// upstream anysearch-ai/anysearch-skill CLIENT_HEADER value.
const ANYSEARCH_CLIENT_HEADER: &str = "skill/3.1.1";
const ANYSEARCH_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
const ANYSEARCH_CONFIG_PARSE_ERROR: &str = "anysearch_config_parse_failed";
const DEEPSEEK_SEARCH_ORIGIN: &str = "https://api.deepseek.com";
const DEEPSEEK_QUERY_LIMIT: usize = 128;
const DEEPSEEK_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;

#[derive(serde::Deserialize)]
struct DeepSeekSearchResponse {
    results: Vec<DeepSeekSearchResult>,
}

#[derive(serde::Deserialize)]
struct DeepSeekSearchResult {
    title: String,
    url: String,
    snippet: String,
}

fn read_deepseek_api_key(
    config_path: &Path,
    secrets_encrypt: bool,
) -> anyhow::Result<Option<String>> {
    let contents = std::fs::read_to_string(config_path).map_err(|_| {
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-deepseek-config-read",
        ))
    })?;
    // The parser can quote credential values. Report the failure without its source chain.
    let parse_error = |_| {
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-deepseek-config-parse",
        ))
    };
    let config = config_file::parse_for_section(&contents, "web_search").map_err(parse_error)?;
    let Some(key) = config.web_search.deepseek_api_key else {
        return Ok(None);
    };
    if !SecretStore::is_encrypted(&key) {
        return Ok(Some(key));
    }

    let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    SecretStore::new(config_dir, secrets_encrypt)
        .decrypt(&key)
        .map(Some)
        .map_err(|_| {
            anyhow::Error::msg(get_required_tool_string(
                "tool-web-search-tool-error-deepseek-key-resolve",
            ))
        })
}

fn anysearch_config_parse_line(contents: &str, error: &toml::de::Error) -> Option<usize> {
    // The span is a byte offset from the parser; counting newline bytes needs
    // no char boundary.
    let offset = error.span()?.start.min(contents.len());
    Some(
        contents
            .bytes()
            .take(offset)
            .filter(|byte| *byte == b'\n')
            .count()
            + 1,
    )
}

fn anysearch_config_parse_attrs(path: &Path, line: Option<usize>) -> serde_json::Value {
    let mut attrs = serde_json::json!({
        "path": path.display().to_string(),
        "search_provider": "anysearch",
        "error_code": ANYSEARCH_CONFIG_PARSE_ERROR,
    });
    if let Some(line) = line {
        attrs["line"] = line.into();
    }
    attrs
}

fn anysearch_config_parse_error(path: &Path, line: Option<usize>) -> anyhow::Error {
    let path = path.display().to_string();
    let location = line.map_or_else(String::new, |line| {
        let line = line.to_string();
        get_required_tool_string_with_args(
            "tool-web-search-tool-error-anysearch-config-parse-line",
            &[("line", &line)],
        )
    });
    anyhow::Error::msg(get_required_tool_string_with_args(
        "tool-web-search-tool-error-anysearch-config-parse",
        &[
            ("path", &path),
            ("error_code", ANYSEARCH_CONFIG_PARSE_ERROR),
            ("location", &location),
        ],
    ))
}

fn anysearch_optional_string<'a>(
    result: &'a serde_json::Value,
    field: &str,
) -> anyhow::Result<Option<&'a str>> {
    match result.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(anysearch_invalid_response_error),
    }
}

fn anysearch_result_url(result: &serde_json::Value) -> anyhow::Result<String> {
    let Some(url) = anysearch_optional_string(result, "url")? else {
        return Err(anysearch_invalid_response_error());
    };
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_control) {
        return Err(anysearch_invalid_response_error());
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| anysearch_invalid_response_error())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(anysearch_invalid_response_error());
    }
    Ok(url.to_owned())
}

fn validate_anysearch_result(result: &serde_json::Value) -> anyhow::Result<()> {
    if !result.is_object() {
        return Err(anysearch_invalid_response_error());
    }
    anysearch_result_url(result)?;
    anysearch_optional_string(result, "title")?;
    anysearch_optional_string(result, "content")?;
    anysearch_optional_string(result, "snippet")?;
    Ok(())
}

fn anysearch_invalid_response_error() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"search_provider": "anysearch"})),
        "web_search: invalid AnySearch response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-anysearch-invalid-response",
    ))
}

/// User-Agent sent on Serply requests. Serply is fronted by Cloudflare, which
/// rejects requests that carry no User-Agent at all.
const SERPLY_USER_AGENT: &str = "ZeroClaw/1.0 (https://zeroclaw.ai)";

/// Hard cap on the bytes buffered from a Serply success response.
///
/// `max_results`, `cap_result_content`, and the render caps bound only the
/// parsed projection of the body, not how much the HTTP client buffers in
/// order to build the JSON value, so the success body is streamed through the
/// shared bounded reader up to this limit before decoding. A well-formed SERP
/// payload is a few tens of KiB; 1 MiB leaves generous headroom while keeping
/// a misbehaving or compromised upstream from forcing an arbitrarily large
/// allocation in a long-lived runtime.
const SERPLY_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;

/// Non-disclosing description of a `config.toml` parse failure.
///
/// `toml::de::Error` renders an annotated snippet through `Display`, and that
/// snippet quotes the offending source line verbatim; `Debug` and `message()`
/// can carry fragments of it too. None of the three is used as the disclosure
/// boundary here, because the offending line is very often the credential line
/// itself: an operator who writes an unquoted key while rotating it would
/// otherwise put the whole `serply_api_key = ...` line into the model-visible
/// tool error and into the persisted log attributes, neither of which the
/// runtime scrubs on that path. Only a stable code and a line number derived
/// from the error span leave this type.
struct SerplyConfigParseFailure {
    code: &'static str,
    line: Option<usize>,
}

impl SerplyConfigParseFailure {
    /// Stable identifier for this failure, safe to log and to show.
    const CODE: &'static str = "config_toml_parse_failed";

    fn new(contents: &str, error: &toml::de::Error) -> Self {
        // `span()` is a byte range into `contents`. Counting the newlines
        // before it yields a 1-based line number and nothing else: no source
        // text crosses this boundary.
        let line = error.span().and_then(|span| {
            contents
                .get(..span.start)
                .map(|before| before.matches('\n').count() + 1)
        });
        Self {
            code: Self::CODE,
            line,
        }
    }

    /// Attributes recorded to the log. Constants and numbers only.
    fn log_attrs(&self, path: &Path) -> ::serde_json::Value {
        ::serde_json::json!({
            "path": path.display().to_string(),
            "search_provider": "serply",
            "error_code": self.code,
            "error_line": self.line,
        })
    }

    /// Message handed back to the caller, and through it to the model.
    fn message(&self, path: &Path) -> String {
        let location = match self.line {
            Some(line) => format!(" at line {line}"),
            None => String::new(),
        };
        format!(
            "Failed to parse config file {} for Serply API key: invalid TOML{}. \
             Fix the syntax there and retry. The parser's own message is withheld \
             because it quotes the offending line, which may be the credential.",
            path.display(),
            location,
        )
    }
}

/// Web search tool for searching the internet.
/// Supports multiple model_providers: DuckDuckGo HTML and Lite (free), Brave (requires API key),
/// Tavily (requires API key), SearXNG (self-hosted, requires instance URL),
/// Jina AI (requires API key), Bocha AI (requires API key, Chinese-friendly),
/// AnySearch (optional API key; anonymous access has a lower quota),
/// Serply (Google web results, requires API key), Parallel (keyless), Context.dev (keyless), Keenable
/// (keyless public endpoint; an optional API key lifts rate limits), Firecrawl
/// (requires API key), SpecStream (requires API key), Autom (Google, Google News, Bing, Brave, DuckDuckGo
/// or Yahoo results, requires API key), Sofya (requires API key), SearchApi
/// (Google web results, requires API key), TinyFish (requires API key), Perplexity,
/// DeepSeek (requires API key), Exa (requires API key), and the AI/ML API
/// Toolbox (requires API key).
///
/// API keys are resolved lazily at execution time: if the boot-time key
/// is missing or still encrypted, the tool re-reads `config.toml`, decrypts the
/// corresponding `[web_search]` field, and uses the result. This ensures that
/// keys set or rotated after boot, and encrypted keys, are correctly picked up.
/// The Bocha, AnySearch, Serply, Keenable, Firecrawl, SpecStream, Autom, Sofya, SearchApi, TinyFish, Perplexity, DeepSeek, Exa and AI/ML API keys have no boot-time snapshot at all: they
/// are always resolved from `config.toml` at use time, so their canonical
/// `[web_search]` fields stay the single source of truth and rotation/removal
/// takes effect without a restart. The exception is a schema-mirror env
/// override (`ZEROCLAW_web_search__anysearch_api_key`,
/// `ZEROCLAW_web_search__serply_api_key`, `ZEROCLAW_web_search__keenable_api_key`,
/// `ZEROCLAW_web_search__firecrawl_api_key`,
/// `ZEROCLAW_web_search__specstream_api_key`,
/// `ZEROCLAW_web_search__autom_api_key`, `ZEROCLAW_web_search__sofya_api_key`,
/// `ZEROCLAW_web_search__searchapi_api_key`,
/// `ZEROCLAW_web_search__tinyfish_api_key`,
/// `ZEROCLAW_web_search__perplexity_api_key`, `ZEROCLAW_web_search__deepseek_api_key`,
/// `ZEROCLAW_web_search__exa_api_key`, `ZEROCLAW_web_search__aimlapi_api_key`):
/// the loader applies it to the
/// in-memory `Config` only, so the tool uses the effective override instead of
/// the on-disk field for the lifetime of the process.
pub struct WebSearchTool {
    /// ModelProvider selector as configured by user. Routed via model_provider aliases at runtime.
    model_provider: String,
    #[cfg(test)]
    duckduckgo_test_origin: Option<String>,
    codex_budget: Option<Arc<SecurityPolicy>>,
    codex_config: Option<CodexConfig>,
    /// Boot-time key snapshot (may be `None` if not yet configured at startup).
    boot_brave_api_key: Option<String>,
    /// Boot-time Tavily key snapshot.
    boot_tavily_api_key: Option<String>,
    /// Boot-time Jina AI key snapshot.
    boot_jina_api_key: Option<String>,
    /// Canonical AnySearch value when supplied by a runtime environment
    /// override. The outer `Option` records that an override was applied; an
    /// inner `None` explicitly selects anonymous mode.
    anysearch_api_key_override: Option<Option<String>>,
    /// Effective Serply credential when `ZEROCLAW_web_search__serply_api_key`
    /// was applied by the config loader. The outer `Option` records that an
    /// override is active; an inner `None` (blank override) means "not
    /// configured" and must not fall back to the on-disk key.
    serply_api_key_override: Option<Option<String>>,
    /// SearXNG instance base URL (e.g. `"https://searx.example.com"`).
    searxng_instance_url: Option<String>,
    /// `[web_search] searxng_tls_ca_cert_path`: extra PEM CA roots for the SearXNG instance.
    searxng_tls_ca_cert_path: Option<String>,
    max_results: usize,
    timeout_secs: u64,
    /// Path to `config.toml` for lazy re-read of keys at execution time.
    config_path: PathBuf,
    /// Whether secret encryption is enabled (needed to create a `SecretStore`).
    secrets_encrypt: bool,
    /// Effective `[web_search] keenable_api_key` while the schema-mirror env
    /// override is active. `None` means no override: the key is re-read from
    /// `config.toml` on every call so rotation and removal on disk take
    /// effect. `Some("")` is a deliberate blank override that forces keyless
    /// search and never falls back to a key stored on disk. Env vars do not
    /// change for the life of the process, so this is not a snapshot of
    /// live policy; the disk field stays the source of truth otherwise.
    keenable_api_key_override: Option<String>,
    /// Where `[web_search] keenable_objective` is read from.
    keenable_objective: KeenableObjective,
    /// Effective Firecrawl credential when `ZEROCLAW_web_search__firecrawl_api_key`
    /// is applied by the config loader: `Some(Some(key))` for a value,
    /// `Some(None)` for a blank override, `None` when no override is active
    /// and the key is resolved from `config.toml` at use time.
    firecrawl_api_key_override: Option<Option<String>>,
    /// An explicit blank override suppresses the on-disk value.
    deepseek_api_key_override: Option<String>,
    /// Effective SpecStream credential when
    /// `ZEROCLAW_web_search__specstream_api_key` is applied by the config
    /// loader, with the same shape as `firecrawl_api_key_override`.
    specstream_api_key_override: Option<Option<String>>,
    /// Effective Autom credential when `ZEROCLAW_web_search__autom_api_key`
    /// is applied by the config loader, with the same states as
    /// `firecrawl_api_key_override`.
    autom_api_key_override: Option<Option<String>>,
    /// Effective Autom engine when `ZEROCLAW_web_search__autom_engine` is
    /// applied by the config loader (`Some(None)` for a blank override, which
    /// selects Google), `None` when no override is active and
    /// `[web_search] autom_engine` is resolved from `config.toml` at use time.
    autom_engine_override: Option<Option<String>>,
    /// Effective Sofya credential when `ZEROCLAW_web_search__sofya_api_key`
    /// is applied by the config loader, with the same three states as
    /// `firecrawl_api_key_override`.
    sofya_api_key_override: Option<Option<String>>,
    /// Effective SearchApi credential when `ZEROCLAW_web_search__searchapi_api_key`
    /// is applied by the config loader, with the same states as
    /// `firecrawl_api_key_override`.
    searchapi_api_key_override: Option<Option<String>>,
    /// Effective TinyFish credential when `ZEROCLAW_web_search__tinyfish_api_key`
    /// is applied by the config loader, with the same states as
    /// `firecrawl_api_key_override`.
    tinyfish_api_key_override: Option<Option<String>>,
    /// Effective Perplexity credential when
    /// `ZEROCLAW_web_search__perplexity_api_key` is applied by the config
    /// loader, with the same states as `firecrawl_api_key_override`.
    perplexity_api_key_override: Option<Option<String>>,
    /// Effective Exa credential when `ZEROCLAW_web_search__exa_api_key` is
    /// applied by the config loader, with the same three states as
    /// `firecrawl_api_key_override`.
    exa_api_key_override: Option<Option<String>>,
    /// Effective Exa search type when `ZEROCLAW_web_search__exa_search_type`
    /// is applied by the config loader (`Some(None)` for a blank override,
    /// which selects the default `"auto"`, as a blank Autom engine selects
    /// Google), `None` when no override is active and
    /// `[web_search] exa_search_type` is resolved from `config.toml` at use
    /// time.
    exa_search_type_override: Option<Option<String>>,
    /// Effective AI/ML API credential when `ZEROCLAW_web_search__aimlapi_api_key`
    /// is applied by the config loader. Same shape and contract as
    /// `firecrawl_api_key_override`.
    aimlapi_api_key_override: Option<Option<String>>,
}

/// Source of `[web_search] keenable_objective`. A tool built without either
/// never offers or sends an objective.
enum KeenableObjective {
    Fixed(bool),
    Live(zeroclaw_config::live::LiveConfigHandle),
}

impl KeenableObjective {
    fn enabled(&self) -> bool {
        match self {
            Self::Fixed(enabled) => *enabled,
            // Tool schemas can be built while the caller holds a config read.
            Self::Live(live) => live.read_recursive().web_search.keenable_objective,
        }
    }
}

enum CodexConfig {
    Live {
        handle: zeroclaw_config::live::LiveConfigHandle,
        // Registration grants this particular tool permission to bill only this profile.
        // The live config can revoke that permission; it cannot extend it to a new account.
        registered_profile: Option<String>,
    },
    Fixed(CodexSearchSettings),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexSearchSettings {
    model: Option<String>,
    profile: Option<String>,
    max_results: usize,
    timeout: Duration,
}

impl From<&zeroclaw_config::schema::WebSearchConfig> for CodexSearchSettings {
    fn from(config: &zeroclaw_config::schema::WebSearchConfig) -> Self {
        Self {
            model: config.codex_model.clone(),
            profile: config.codex_auth_profile.clone(),
            max_results: config.max_results.clamp(1, 10),
            timeout: Duration::from_secs(config.timeout_secs.max(1)),
        }
    }
}

impl WebSearchTool {
    /// Build the web search tool from loaded config and its applied overrides.
    pub fn from_config(config: &Config) -> Self {
        let search = &config.web_search;
        let mut tool = Self::new_with_config_and_anysearch_override(
            search.search_provider.clone(),
            search.brave_api_key.clone(),
            search.tavily_api_key.clone(),
            search.jina_api_key.clone(),
            config
                .pre_override_snapshots
                .contains_key("web_search.anysearch_api_key")
                .then(|| search.anysearch_api_key.clone()),
            search.searxng_instance_url.clone(),
            search.max_results,
            search.timeout_secs,
            config.config_path.clone(),
            config.secrets.encrypt,
        )
        .with_serply_api_key_override(
            config
                .prop_is_env_overridden("web_search.serply_api_key")
                .then(|| search.serply_api_key.clone()),
        )
        .with_keenable_api_key_override(Self::keenable_api_key_override(config))
        .with_firecrawl_api_key_override(Self::firecrawl_api_key_override(config))
        .with_searxng_tls_ca_cert_path(search.searxng_tls_ca_cert_path.clone())
        .with_specstream_api_key_override(Self::specstream_api_key_override(config))
        .with_autom_api_key_override(Self::autom_api_key_override(config))
        .with_autom_engine_override(Self::autom_engine_override(config))
        .with_sofya_api_key_override(Self::sofya_api_key_override(config))
        .with_searchapi_api_key_override(Self::searchapi_api_key_override(config))
        .with_tinyfish_api_key_override(Self::tinyfish_api_key_override(config))
        .with_perplexity_api_key_override(Self::perplexity_api_key_override(config))
        .with_exa_api_key_override(Self::exa_api_key_override(config))
        .with_exa_search_type_override(Self::exa_search_type_override(config))
        .with_aimlapi_api_key_override(Self::aimlapi_api_key_override(config));

        tool.deepseek_api_key_override = config
            .prop_is_env_overridden("web_search.deepseek_api_key")
            .then(|| search.deepseek_api_key.clone().unwrap_or_default());
        tool
    }

    pub fn new(
        model_provider: String,
        brave_api_key: Option<String>,
        jina_api_key: Option<String>,
        max_results: usize,
        timeout_secs: u64,
    ) -> Self {
        Self {
            model_provider: model_provider.trim().to_lowercase(),
            #[cfg(test)]
            duckduckgo_test_origin: None,
            codex_budget: None,
            codex_config: None,
            boot_brave_api_key: brave_api_key,
            boot_tavily_api_key: None,
            boot_jina_api_key: jina_api_key,
            anysearch_api_key_override: None,
            serply_api_key_override: None,
            searxng_instance_url: None,
            searxng_tls_ca_cert_path: None,
            max_results: max_results.clamp(1, 10),
            timeout_secs: timeout_secs.max(1),
            config_path: PathBuf::new(),
            secrets_encrypt: false,
            keenable_api_key_override: None,
            keenable_objective: KeenableObjective::Fixed(false),
            firecrawl_api_key_override: None,
            specstream_api_key_override: None,
            autom_api_key_override: None,
            autom_engine_override: None,
            sofya_api_key_override: None,
            searchapi_api_key_override: None,
            tinyfish_api_key_override: None,
            perplexity_api_key_override: None,
            exa_api_key_override: None,
            exa_search_type_override: None,
            deepseek_api_key_override: None,
            aimlapi_api_key_override: None,
        }
    }

    /// Read the effective schema-mirror env override for the Keenable key out
    /// of a loaded `Config`. The loader has already applied
    /// `ZEROCLAW_web_search__keenable_api_key` to the in-memory field and
    /// recorded the path in `env_overridden_paths`; this returns that value,
    /// blank included, only while the override is active, and `None` when the
    /// on-disk field is the source of truth.
    pub fn keenable_api_key_override(config: &zeroclaw_config::schema::Config) -> Option<String> {
        config
            .prop_is_env_overridden(KEENABLE_API_KEY_PROP_PATH)
            .then(|| {
                config
                    .web_search
                    .keenable_api_key
                    .clone()
                    .unwrap_or_default()
            })
    }

    /// Read the Firecrawl credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__firecrawl_api_key` to the in-memory `Config` (the
    /// inner value is the effective credential, `None` for a blank override
    /// that clears it), and `None` when no override is active, in which case
    /// the tool keeps resolving `[web_search] firecrawl_api_key` from
    /// `config.toml` at use time.
    pub fn firecrawl_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(FIRECRAWL_API_KEY_PROP_PATH)
            .then(|| config.web_search.firecrawl_api_key.clone())
    }

    /// Read the Perplexity credential override state out of a loaded `Config`,
    /// with the same contract as [`Self::firecrawl_api_key_override`] for
    /// `ZEROCLAW_web_search__perplexity_api_key`.
    pub fn perplexity_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(perplexity::API_KEY_PROP_PATH)
            .then(|| config.web_search.perplexity_api_key.clone())
    }

    /// Trust an extra PEM CA bundle for the SearXNG instance (`[web_search]
    /// searxng_tls_ca_cert_path`). `None` keeps the built-in roots only.
    pub fn with_searxng_tls_ca_cert_path(mut self, path: Option<String>) -> Self {
        self.searxng_tls_ca_cert_path = path.filter(|p| !p.trim().is_empty());
        self
    }

    /// Carry the Keenable env override into the tool. The runtime factory
    /// passes `Self::keenable_api_key_override(config)`; without this call
    /// the tool resolves the key from `config.toml` on every request.
    pub fn with_keenable_api_key_override(mut self, override_value: Option<String>) -> Self {
        self.keenable_api_key_override = override_value;
        self
    }

    /// Read `[web_search] keenable_objective` from the published config, so
    /// turning it off applies to the next request without a restart. Without
    /// a live handle the loaded value holds.
    #[must_use]
    pub fn with_keenable_objective_config(
        mut self,
        config: &zeroclaw_config::schema::WebSearchConfig,
        live: Option<zeroclaw_config::live::LiveConfigHandle>,
    ) -> Self {
        self.keenable_objective = match live {
            Some(handle) => KeenableObjective::Live(handle),
            None => KeenableObjective::Fixed(config.keenable_objective),
        };
        self
    }

    pub fn new_with_config(
        model_provider: String,
        brave_api_key: Option<String>,
        tavily_api_key: Option<String>,
        jina_api_key: Option<String>,
        searxng_instance_url: Option<String>,
        max_results: usize,
        timeout_secs: u64,
        config_path: PathBuf,
        secrets_encrypt: bool,
    ) -> Self {
        Self {
            model_provider: model_provider.trim().to_lowercase(),
            #[cfg(test)]
            duckduckgo_test_origin: None,
            codex_budget: None,
            codex_config: None,
            boot_brave_api_key: brave_api_key,
            boot_tavily_api_key: tavily_api_key,
            boot_jina_api_key: jina_api_key,
            anysearch_api_key_override: None,
            serply_api_key_override: None,
            searxng_instance_url,
            searxng_tls_ca_cert_path: None,
            max_results: max_results.clamp(1, 10),
            timeout_secs: timeout_secs.max(1),
            config_path,
            secrets_encrypt,
            keenable_api_key_override: None,
            keenable_objective: KeenableObjective::Fixed(false),
            firecrawl_api_key_override: None,
            specstream_api_key_override: None,
            autom_api_key_override: None,
            autom_engine_override: None,
            sofya_api_key_override: None,
            searchapi_api_key_override: None,
            tinyfish_api_key_override: None,
            perplexity_api_key_override: None,
            exa_api_key_override: None,
            exa_search_type_override: None,
            deepseek_api_key_override: None,
            aimlapi_api_key_override: None,
        }
    }

    pub fn new_with_config_and_anysearch_override(
        model_provider: String,
        brave_api_key: Option<String>,
        tavily_api_key: Option<String>,
        jina_api_key: Option<String>,
        anysearch_api_key_override: Option<Option<String>>,
        searxng_instance_url: Option<String>,
        max_results: usize,
        timeout_secs: u64,
        config_path: PathBuf,
        secrets_encrypt: bool,
    ) -> Self {
        let mut tool = Self::new_with_config(
            model_provider,
            brave_api_key,
            tavily_api_key,
            jina_api_key,
            searxng_instance_url,
            max_results,
            timeout_secs,
            config_path,
            secrets_encrypt,
        );
        tool.anysearch_api_key_override =
            anysearch_api_key_override.map(|key| key.filter(|value| !value.is_empty()));
        tool
    }

    /// Record the schema-mirror env override state for the Serply key.
    ///
    /// Pass `Some(value)` when the config loader applied
    /// `ZEROCLAW_web_search__serply_api_key` (`value` is the in-memory
    /// credential, `None` for a blank override) and `None` when no override is
    /// active, in which case the key keeps being resolved from `config.toml`
    /// at use time.
    pub fn with_serply_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.serply_api_key_override =
            override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    /// Record the schema-mirror env override state for the Firecrawl key.
    ///
    /// Pass `Some(value)` when the config loader applied
    /// `ZEROCLAW_web_search__firecrawl_api_key` (`value` is the in-memory
    /// credential, `None` for a blank override) and `None` when no override is
    /// active, in which case the key keeps being resolved from `config.toml`
    /// at use time.
    pub fn with_firecrawl_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.firecrawl_api_key_override =
            override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    /// Carry the Perplexity env override into the tool, with the same
    /// contract as [`Self::with_firecrawl_api_key_override`]. A blank value
    /// stays an active override that means "not configured".
    pub fn with_perplexity_api_key_override(
        mut self,
        override_key: Option<Option<String>>,
    ) -> Self {
        self.perplexity_api_key_override =
            override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    pub fn with_codex_config(
        mut self,
        config: &zeroclaw_config::schema::WebSearchConfig,
        live: Option<zeroclaw_config::live::LiveConfigHandle>,
    ) -> Self {
        if resolve_web_search_provider(&self.model_provider).route == WebSearchProviderRoute::Codex
        {
            // Resolve relative config paths just once at registration, like loading the config.
            // An absent path or unavailable cwd must never fall back to the default store.
            if !self.config_path.as_os_str().is_empty() {
                self.config_path = std::path::absolute(&self.config_path).unwrap_or_default();
            }
            self.codex_config = Some(match live {
                Some(handle) => CodexConfig::Live {
                    handle,
                    registered_profile: config.codex_auth_profile.clone(),
                },
                None => CodexConfig::Fixed(config.into()),
            });
        }
        self
    }

    // Run synchronous admission under the publication guard, never across network I/O.
    fn with_codex_settings<T>(
        &self,
        apply: impl FnOnce(&CodexSearchSettings) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        match &self.codex_config {
            Some(CodexConfig::Live {
                handle,
                registered_profile,
            }) => {
                let current = handle.read();
                let config = &current.web_search;
                anyhow::ensure!(
                    config.enabled
                        && resolve_web_search_provider(&config.search_provider).route
                            == WebSearchProviderRoute::Codex,
                    "{}",
                    get_required_tool_string("tool-web-search-tool-error-codex-revoked")
                );
                anyhow::ensure!(
                    &config.codex_auth_profile == registered_profile,
                    "{}",
                    get_required_tool_string("tool-web-search-tool-error-codex-reload")
                );
                apply(&config.into())
            }
            Some(CodexConfig::Fixed(settings)) => apply(settings),
            None => Err(anyhow::Error::msg(get_required_tool_string(
                "tool-web-search-tool-error-codex-model",
            ))),
        }
    }

    fn admit_codex_dispatch(
        &self,
        prepared: &CodexSearchSettings,
        reservation: zeroclaw_config::policy::ActionReservation,
    ) -> anyhow::Result<()> {
        self.with_codex_settings(|current| {
            anyhow::ensure!(
                current == prepared,
                "{}",
                get_required_tool_string("tool-web-search-tool-error-codex-changed")
            );
            reservation.commit();
            Ok(())
        })
    }

    /// All backends use the caller's action budget. Only subscription search commits
    /// at dispatch rather than on a successful result; don't wrap that route twice.
    pub fn rate_limited(mut self, security: Arc<SecurityPolicy>) -> Arc<dyn Tool> {
        if resolve_web_search_provider(&self.model_provider).route == WebSearchProviderRoute::Codex
        {
            self.codex_budget = Some(security);
            Arc::new(self)
        } else {
            Arc::new(crate::wrappers::RateLimitedTool::new(self, security))
        }
    }

    async fn search_codex(&self, query: &str) -> anyhow::Result<ToolResult> {
        use zeroclaw_providers::{
            ModelProviderRuntimeOptions, openai_codex::OpenAiCodexModelProvider,
        };
        let selection = self.with_codex_settings(|settings| Ok(settings.clone()))?;
        let model = selection
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .ok_or_else(|| {
                anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-codex-model",
                ))
            })?;
        let profile = selection
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-codex-profile",
                ))
            })?;
        let dir = self.config_path.parent().ok_or_else(|| {
            anyhow::Error::msg(get_required_tool_string(
                "tool-web-search-tool-error-codex-store",
            ))
        })?;
        let options = ModelProviderRuntimeOptions {
            auth_profile_override: Some(profile.to_owned()),
            zeroclaw_dir: Some(dir.to_owned()),
            secrets_encrypt: self.secrets_encrypt,
            ..Default::default()
        };
        let provider = OpenAiCodexModelProvider::new("web_search", &options, None)
            .map_err(codex_search_failure)?;
        let budget = self.codex_budget.as_ref().ok_or_else(|| {
            anyhow::Error::msg(get_required_tool_string(
                "tool-web-search-tool-error-codex-budget",
            ))
        })?;
        let Some(reservation) = budget.reserve_action() else {
            return Ok(ToolResult::err(get_required_tool_string(
                "tool-web-search-tool-error-codex-rate-limited",
            )));
        };
        let result = provider
            .search_web(
                model,
                query,
                selection.max_results,
                selection.timeout,
                || self.admit_codex_dispatch(&selection, reservation),
            )
            .await
            .map_err(codex_search_failure)?;
        let output = serde_json::to_string(&result)?;
        record_codex_sources(query, result.source_urls());
        Ok(ToolResult::ok(output))
    }

    /// Resolve the Brave API key, preferring the boot-time value but falling
    /// back to a fresh config read + decryption when the boot-time value is
    /// absent.
    fn resolve_brave_api_key(&self) -> anyhow::Result<String> {
        // Fast path: boot-time key is present and usable (not an encrypted blob).
        if let Some(ref key) = self.boot_brave_api_key
            && !key.is_empty()
            && !zeroclaw_config::secrets::SecretStore::is_encrypted(key)
        {
            return Ok(key.clone());
        }

        // Slow path: re-read config.toml to pick up keys set/rotated after boot.
        self.reload_brave_api_key()
    }

    /// Re-read `config.toml` and decrypt `[web_search] brave_api_key`.
    fn reload_brave_api_key(&self) -> anyhow::Result<String> {
        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "brave",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Brave API key"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {} for Brave API key: {e}",
                self.config_path.display()
            ))
        })?;

        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "brave",
                        "error": format!("{e:#}"),
                    })),
                "web_search: failed to parse config for Brave API key"
            );
            anyhow::Error::msg(format!(
                "Failed to parse config file {} for Brave API key: {e:#}",
                self.config_path.display()
            ))
        })?;

        let raw_key = config
            .web_search
            .brave_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "brave"})),
                    "web_search: Brave API key not configured"
                );
                anyhow::Error::msg("Brave API key not configured")
            })?;

        // Decrypt if necessary.
        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                anyhow::bail!("Brave API key not configured (decrypted value is empty)");
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    async fn search_duckduckgo(
        &self,
        route: WebSearchProviderRoute,
        query: &str,
    ) -> anyhow::Result<String> {
        // Throttling lives here rather than in `search_duckduckgo_at` so the
        // wiremock-backed request tests that target the inner method do not
        // each pay — and serialize on — a multi-second scrape gap.
        DUCKDUCKGO_THROTTLE
            .acquire(duckduckgo_gap(scrape_entropy()))
            .await;
        let endpoint = duckduckgo_endpoint(route);
        #[cfg(test)]
        if let Some(origin) = &self.duckduckgo_test_origin {
            let page = reqwest::Url::parse(endpoint)?;
            let local = format!("{origin}{}", page.path());
            return self.search_duckduckgo_at(route, &local, query).await;
        }
        self.search_duckduckgo_at(route, endpoint, query).await
    }

    /// Inner DuckDuckGo request implementation, parameterized on the endpoint URL
    /// so request-flow tests can target a local mock server. Production calls
    /// always go through [`Self::search_duckduckgo`].
    async fn search_duckduckgo_at(
        &self,
        route: WebSearchProviderRoute,
        endpoint_url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let provider = route.canonical_name();
        let lite = route == WebSearchProviderRoute::DuckDuckGoLite;
        let encoded_query = urlencoding::encode(query);
        let search_url = format!("{}?q={}", endpoint_url, encoded_query);

        let headers = duckduckgo_request_headers(scrape_entropy());

        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .user_agent(headers.user_agent);
        let builder = if lite {
            // Do not forward a query to a redirect target or bypass a bad proxy.
            zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(
                builder.redirect(reqwest::redirect::Policy::none()),
                "tool.web_search",
            )
            .map_err(|error| anyhow::Error::msg(format!("{provider}: {error}")))?
        } else {
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search")
        };
        let client = builder
            .build()
            .map_err(|error| transport_search_failure(provider, "request", &error))?;

        let response = client
            .get(&search_url)
            .header("Accept", DUCKDUCKGO_ACCEPT)
            .header("Accept-Language", headers.accept_language)
            .header("DNT", "1")
            .send()
            .await
            .map_err(|error| transport_search_failure(provider, "request", &error))?;
        let status = response.status();
        let final_url_is_block =
            contains_ascii_case_insensitive(response.url().as_str(), "/wr.do?");

        if lite && duckduckgo_lite::is_challenge(&response) {
            anyhow::bail!(DUCKDUCKGO_BLOCK_MESSAGE.as_str());
        }
        if !status.is_success() {
            if let Some(message) = duckduckgo_block_message(status, final_url_is_block, false) {
                anyhow::bail!(message);
            }
            return Err(http_search_failure(provider, status));
        }

        let body = read_success_body(provider, response).await?;
        let html = String::from_utf8_lossy(&body);
        if lite {
            return duckduckgo_lite::parse(&html, query, self.max_results);
        }
        let html_contains_block = contains_ascii_case_insensitive(&html, "/wr.do?")
            || contains_ascii_case_insensitive(&html, "anomaly-modal");
        if let Some(message) =
            duckduckgo_block_message(status, final_url_is_block, html_contains_block)
        {
            anyhow::bail!(message);
        }
        self.parse_duckduckgo_results(&html, query)
    }

    fn parse_duckduckgo_results(&self, html: &str, query: &str) -> anyhow::Result<String> {
        // Extract result links: <a class="result__a" href="...">Title</a>
        let link_regex = Regex::new(
            r#"<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>"#,
        )?;

        // Extract snippets: <a class="result__snippet">...</a>
        let snippet_regex = Regex::new(r#"<a class="result__snippet[^"]*"[^>]*>([\s\S]*?)</a>"#)?;

        let link_matches: Vec<_> = link_regex
            .captures_iter(html)
            .take(self.max_results + 2)
            .collect();

        let snippet_matches: Vec<_> = snippet_regex
            .captures_iter(html)
            .take(self.max_results + 2)
            .collect();

        if link_matches.is_empty() {
            return Ok(no_results_message(query));
        }

        let count = link_matches.len().min(self.max_results);
        let mut blocks: Vec<Vec<String>> = Vec::with_capacity(count);

        for i in 0..count {
            let caps = &link_matches[i];
            let url_str = decode_ddg_redirect_url(&caps[1]);
            let title = html_fragment_text(&caps[2]);

            let mut block = vec![
                format!("{}. {}", i + 1, title.trim()),
                format!("   {}", url_str.trim()),
            ];

            // Add snippet if available
            if i < snippet_matches.len() {
                let snippet = html_fragment_text(&snippet_matches[i][1]);
                let snippet = snippet.trim();
                if !snippet.is_empty() {
                    block.push(format!("   {}", cap_result_content(snippet)));
                }
            }

            blocks.push(block);
        }

        Ok(render_results(results_header(query, "DuckDuckGo"), blocks))
    }

    async fn search_brave(&self, query: &str) -> anyhow::Result<String> {
        let api_key = self.resolve_brave_api_key()?;

        let encoded_query = urlencoding::encode(query);
        let search_url = format!(
            "https://api.search.brave.com/res/v1/web/search?q={}&count={}",
            encoded_query, self.max_results
        );

        let builder = reqwest::Client::builder().timeout(Duration::from_secs(self.timeout_secs));
        let builder =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search");
        let client = builder.build()?;

        let response = client
            .get(&search_url)
            .header("Accept", "application/json")
            .header("X-Subscription-Token", &api_key)
            .send()
            .await
            .map_err(|error| transport_search_failure("brave", "request", &error))?;

        if !response.status().is_success() {
            return Err(http_search_failure("brave", response.status()));
        }

        let json = decode_success_json("brave", &read_success_body("brave", response).await?)?;
        self.parse_brave_results(&json, query)
    }

    /// Resolve the Tavily API key from the boot-time snapshot, falling back
    /// to a fresh config read + decryption when the boot-time value is absent.
    fn resolve_tavily_api_key(&self) -> anyhow::Result<String> {
        if let Some(ref key) = self.boot_tavily_api_key
            && !key.is_empty()
            && !zeroclaw_config::secrets::SecretStore::is_encrypted(key)
        {
            return Ok(key.clone());
        }
        self.reload_tavily_api_key()
    }

    /// Re-read `config.toml` and decrypt `[web_search] tavily_api_key`.
    fn reload_tavily_api_key(&self) -> anyhow::Result<String> {
        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "tavily",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Tavily API key"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {} for Tavily API key: {e}",
                self.config_path.display()
            ))
        })?;

        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "tavily",
                        "error": format!("{e:#}"),
                    })),
                "web_search: failed to parse config for Tavily API key"
            );
            anyhow::Error::msg(format!(
                "Failed to parse config file {} for Tavily API key: {e:#}",
                self.config_path.display()
            ))
        })?;

        let raw_key = config
            .web_search
            .tavily_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "tavily"})),
                    "web_search: Tavily API key not configured"
                );
                anyhow::Error::msg("Tavily API key not configured")
            })?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                anyhow::bail!("Tavily API key not configured (decrypted value is empty)");
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    async fn search_tavily(&self, query: &str) -> anyhow::Result<String> {
        let client = self.build_tavily_client()?;
        self.search_tavily_with_client(&client, "https://api.tavily.com/search", query)
            .await
    }

    fn build_tavily_client(&self) -> anyhow::Result<reqwest::Client> {
        let builder = reqwest::Client::builder().timeout(Duration::from_secs(self.timeout_secs));
        let builder =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search");
        Ok(builder.build()?)
    }

    /// Inner Tavily request implementation, parameterized on the HTTP
    /// client and endpoint URL so request-shape tests can target a local
    /// mock server with a client that doesn't read process-global proxy
    /// state. Production calls always go through [`Self::search_tavily`].
    async fn search_tavily_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_tavily_api_key()?;

        // Tavily authenticates via `Authorization: Bearer <key>` per
        // https://docs.tavily.com/documentation/api-reference/endpoint/search
        // (the API also tolerates `api_key` in the body for legacy clients,
        // but bearer-header is the documented contract).
        let body = serde_json::json!({
            "query": query,
            "max_results": self.max_results,
            "search_depth": "basic",
            "include_answer": false,
            "include_raw_content": false,
        });

        let response = client
            .post(url)
            .bearer_auth(&api_key)
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("tavily", "request", &err))?;

        if !response.status().is_success() {
            return Err(http_search_failure("tavily", response.status()));
        }

        let json = decode_success_json("tavily", &read_success_body("tavily", response).await?)?;
        self.parse_tavily_results(&json, query)
    }

    fn parse_tavily_results(
        &self,
        json: &serde_json::Value,
        query: &str,
    ) -> anyhow::Result<String> {
        let results = json
            .get("results")
            .and_then(|r| r.as_array())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "tavily"})),
                    "web_search: invalid Tavily response"
                );
                anyhow::Error::msg("Invalid Tavily API response")
            })?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        for (i, result) in results.iter().take(self.max_results).enumerate() {
            let title = result
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("No title");
            let url = result.get("url").and_then(|u| u.as_str()).unwrap_or("");
            // Tavily returns a pre-cleaned `content` field (not just a snippet),
            // so it doubles as the description for the LLM caller.
            let content = result.get("content").and_then(|c| c.as_str()).unwrap_or("");

            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !content.is_empty() {
                block.push(format!("   {}", cap_result_content(content)));
            }
            blocks.push(block);
        }

        Ok(render_results(results_header(query, "Tavily"), blocks))
    }

    /// Resolve the Jina AI API key from the boot-time snapshot, falling back
    /// to a fresh config read + decryption when the boot-time value is absent.
    fn resolve_jina_api_key(&self) -> anyhow::Result<String> {
        if let Some(ref key) = self.boot_jina_api_key
            && !key.is_empty()
            && !zeroclaw_config::secrets::SecretStore::is_encrypted(key)
        {
            return Ok(key.clone());
        }
        self.reload_jina_api_key()
    }

    /// Re-read `config.toml` and decrypt `[web_search] jina_api_key`.
    fn reload_jina_api_key(&self) -> anyhow::Result<String> {
        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "jina",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Jina AI API key"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {} for Jina AI API key: {e}",
                self.config_path.display()
            ))
        })?;

        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "jina",
                        "error": format!("{e:#}"),
                    })),
                "web_search: failed to parse config for Jina AI API key"
            );
            anyhow::Error::msg(format!(
                "Failed to parse config file {} for Jina AI API key: {e:#}",
                self.config_path.display()
            ))
        })?;

        let raw_key = config
            .web_search
            .jina_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "jina"})),
                    "web_search: Jina AI API key not configured"
                );
                anyhow::Error::msg("Jina AI API key not configured")
            })?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                anyhow::bail!("Jina AI API key not configured (decrypted value is empty)");
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    async fn search_jina(&self, query: &str) -> anyhow::Result<String> {
        let api_key = self.resolve_jina_api_key()?;

        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .user_agent("ZeroClaw/1.0 (https://zeroclaw.ai)");
        let builder =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search");
        let client = builder.build()?;

        // Jina Search API requires POST with JSON body
        let body = serde_json::json!({"q": query});

        let response = client
            .post("https://s.jina.ai/")
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("jina", "request", &err))?;

        if !response.status().is_success() {
            return Err(http_search_failure("jina", response.status()));
        }

        let json = decode_success_json("jina", &read_success_body("jina", response).await?)?;
        self.parse_jina_results(&json, query)
    }

    fn parse_jina_results(&self, json: &serde_json::Value, query: &str) -> anyhow::Result<String> {
        // Jina API returns {"code": 200, "status": 20000, "data": [...]}
        let results = json.get("data").and_then(|r| r.as_array()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"search_provider": "jina"})),
                "web_search: invalid Jina AI response"
            );
            anyhow::Error::msg("Invalid Jina AI API response")
        })?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        for (i, result) in results.iter().take(self.max_results).enumerate() {
            let title = result
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("No title");
            let url = result.get("url").and_then(|u| u.as_str()).unwrap_or("");
            // Jina's content field contains richer markdown-formatted page content;
            // fall back to description if content is absent
            let snippet = result
                .get("content")
                .and_then(|c| c.as_str())
                .or_else(|| result.get("description").and_then(|d| d.as_str()))
                .unwrap_or("");

            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !snippet.is_empty() {
                block.push(format!("   {}", cap_result_content(snippet)));
            }
            blocks.push(block);
        }

        Ok(render_results(results_header(query, "Jina AI"), blocks))
    }

    fn resolve_bocha_api_key(&self) -> anyhow::Result<String> {
        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "bocha",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Bocha AI API key"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {} for Bocha AI API key: {e}",
                self.config_path.display()
            ))
        })?;

        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "bocha",
                        "error": format!("{e:#}"),
                    })),
                "web_search: failed to parse config for Bocha AI API key"
            );
            anyhow::Error::msg(format!(
                "Failed to parse config file {} for Bocha AI API key: {e:#}",
                self.config_path.display()
            ))
        })?;

        let raw_key = config
            .web_search
            .bocha_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "bocha"})),
                    "web_search: Bocha AI API key not configured"
                );
                anyhow::Error::msg(
                    "Bocha AI API key not configured. Set [web_search] bocha_api_key in \
                     config.toml. Obtain one at https://open.bochaai.com",
                )
            })?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                anyhow::bail!("Bocha AI API key not configured (decrypted value is empty)");
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    async fn search_bocha(&self, query: &str) -> anyhow::Result<String> {
        let builder = reqwest::Client::builder().timeout(Duration::from_secs(self.timeout_secs));
        let builder =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search");
        let client = builder.build()?;
        self.search_bocha_with_client(&client, "https://api.bochaai.com/v1/web-search", query)
            .await
    }

    async fn search_bocha_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_bocha_api_key()?;

        let body = serde_json::json!({
            "query": query,
            "count": self.max_results,
            "summary": true,
            "freshness": "noLimit",
        });

        let response = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .bearer_auth(&api_key)
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("bocha", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("bocha", status));
        }

        let json = decode_success_json("bocha", &read_success_body("bocha", response).await?)?;
        self.parse_bocha_results(&json, query)
    }

    fn parse_bocha_results(&self, json: &serde_json::Value, query: &str) -> anyhow::Result<String> {
        if let Some(code) = json.get("code").and_then(|c| c.as_i64())
            && code != 200
        {
            let msg = json
                .get("msg")
                .and_then(|m| m.as_str())
                .unwrap_or("(no message)");
            // This returns before the capped success path, so `msg` is the one
            // piece of provider-controlled text that would otherwise reach the
            // model unbounded.
            anyhow::bail!(
                "Bocha AI search returned error (code {code}): {}",
                cap_provider_error(msg)
            );
        }

        let results = json
            .get("data")
            .and_then(|d| d.get("webPages"))
            .and_then(|w| w.get("value"))
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "bocha"})),
                    "web_search: invalid Bocha AI response"
                );
                anyhow::Error::msg("Invalid Bocha AI API response")
            })?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        for (i, result) in results.iter().take(self.max_results).enumerate() {
            let title = result
                .get("name")
                .and_then(|t| t.as_str())
                .unwrap_or("No title");
            let url = result.get("url").and_then(|u| u.as_str()).unwrap_or("");
            // Prefer Bocha's AI summary; fall back to the raw snippet.
            let body = result
                .get("summary")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| result.get("snippet").and_then(|s| s.as_str()))
                .unwrap_or("");
            let site = result
                .get("siteName")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let date = result
                .get("datePublished")
                .and_then(|d| d.as_str())
                .or_else(|| result.get("dateLastCrawled").and_then(|d| d.as_str()))
                .unwrap_or("");

            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];

            // Compact attribution line: "siteName · date" when either is present.
            let attribution = match (site.is_empty(), date.is_empty()) {
                (false, false) => format!("   {site} · {date}"),
                (false, true) => format!("   {site}"),
                (true, false) => format!("   {date}"),
                (true, true) => String::new(),
            };
            if !attribution.is_empty() {
                block.push(attribution);
            }

            if !body.is_empty() {
                block.push(format!("   {}", cap_result_content(body)));
            }

            blocks.push(block);
        }

        Ok(render_results(results_header(query, "Bocha"), blocks))
    }

    fn resolve_anysearch_api_key(&self) -> anyhow::Result<Option<String>> {
        if let Some(key) = &self.anysearch_api_key_override {
            return Ok(key.clone());
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "anysearch",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for AnySearch API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-anysearch-config-read",
                &[("path", &path), ("error", &error)],
            ))
        })?;

        let config = config_file::parse_for_section(&contents, "web_search").map_err(|error| {
            let line = config_file::toml_error(&error)
                .and_then(|parse_error| anysearch_config_parse_line(&contents, parse_error));
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(anysearch_config_parse_attrs(&self.config_path, line)),
                "web_search: failed to parse config for AnySearch API key"
            );
            anysearch_config_parse_error(&self.config_path, line)
        })?;

        let Some(raw_key) = config
            .web_search
            .anysearch_api_key
            .filter(|key| !key.is_empty())
        else {
            return Ok(None);
        };

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            Ok((!plaintext.is_empty()).then_some(plaintext))
        } else {
            Ok(Some(raw_key))
        }
    }

    async fn search_anysearch(&self, query: &str) -> anyhow::Result<String> {
        let builder = reqwest::Client::builder().timeout(Duration::from_secs(self.timeout_secs));
        let builder =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search");
        let client = builder.build()?;
        self.search_anysearch_with_client(&client, "https://api.anysearch.com/v1/search", query)
            .await
    }

    async fn search_anysearch_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_anysearch_api_key()?;
        let body = serde_json::json!({
            "query": query,
            "max_results": self.max_results,
        });

        let request = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("X-Anysearch-Client", ANYSEARCH_CLIENT_HEADER);
        let request = match api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        };
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("anysearch", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("anysearch", status));
        }

        let response_body =
            response_body::read_bounded(response, Some(ANYSEARCH_RESPONSE_LIMIT_BYTES))
                .await
                .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                    Some(err) => transport_search_failure("anysearch", "response", err),
                    None => bounded_body_search_failure("anysearch", "body"),
                })?;
        if response_body.overflowed {
            let limit = ANYSEARCH_RESPONSE_LIMIT_BYTES.to_string();
            return Err(anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-anysearch-response-too-large",
                &[("limit", &limit)],
            )));
        }
        let json: serde_json::Value = serde_json::from_slice(&response_body.bytes)
            .map_err(|_| anysearch_invalid_response_error())?;
        self.parse_anysearch_results(&json, query)
    }

    fn parse_anysearch_results(
        &self,
        json: &serde_json::Value,
        query: &str,
    ) -> anyhow::Result<String> {
        let Some(code) = json.get("code").and_then(serde_json::Value::as_i64) else {
            return Err(anysearch_invalid_response_error());
        };
        if code != 0 {
            let message = json
                .get("message")
                .and_then(|message| message.as_str())
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .map_or_else(
                    || get_required_tool_string("tool-web-search-tool-anysearch-no-error-details"),
                    ToOwned::to_owned,
                );
            let code = code.to_string();
            let message = cap_provider_error(&message);
            return Err(anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-anysearch-api",
                &[("code", &code), ("message", &message)],
            )));
        }

        let results = json
            .get("data")
            .and_then(|data| data.get("results"))
            .and_then(|results| results.as_array())
            .ok_or_else(anysearch_invalid_response_error)?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        for result in results {
            validate_anysearch_result(result)?;
        }

        let mut blocks = Vec::new();
        for (index, result) in results.iter().take(self.max_results).enumerate() {
            let title = anysearch_optional_string(result, "title")?
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map_or_else(
                    || get_required_tool_string("tool-web-search-tool-anysearch-no-title"),
                    ToOwned::to_owned,
                );
            let url = anysearch_result_url(result)?;
            let content = anysearch_optional_string(result, "content")?;
            let snippet = anysearch_optional_string(result, "snippet")?;
            let body = content
                .filter(|content| !content.trim().is_empty())
                .or_else(|| snippet.filter(|snippet| !snippet.trim().is_empty()))
                .unwrap_or("");

            let mut block = vec![format!("{}. {}", index + 1, title), format!("   {url}")];
            if !body.is_empty() {
                block.push(format!("   {}", cap_result_content(body)));
            }
            blocks.push(block);
        }

        Ok(render_results(results_header(query, "AnySearch"), blocks))
    }

    /// Build the "not configured" error for the Serply key, logging which
    /// lookup produced it (`env_override` or `config`).
    fn serply_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"search_provider": "serply", "source": source})),
            "web_search: Serply API key not configured"
        );
        anyhow::Error::msg(
            "Serply API key not configured. Set [web_search] serply_api_key in \
             config.toml (or ZEROCLAW_web_search__serply_api_key). Obtain one at \
             https://serply.io",
        )
    }

    fn resolve_serply_api_key(&self) -> anyhow::Result<String> {
        // A schema-mirror env override is the effective credential for this
        // process: it wins over any stored key, and a blank override means
        // "not configured" rather than silently sending the on-disk value.
        if let Some(override_key) = &self.serply_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::serply_api_key_not_configured("env_override"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "serply",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Serply API key"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {} for Serply API key: {e}",
                self.config_path.display()
            ))
        })?;

        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            let failure = match config_file::toml_error(&e) {
                Some(parse_error) => SerplyConfigParseFailure::new(&contents, parse_error),
                None => SerplyConfigParseFailure {
                    code: SerplyConfigParseFailure::CODE,
                    line: None,
                },
            };
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(failure.log_attrs(&self.config_path)),
                "web_search: failed to parse config for Serply API key"
            );
            anyhow::Error::msg(failure.message(&self.config_path))
        })?;

        let raw_key = config
            .web_search
            .serply_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::serply_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                anyhow::bail!("Serply API key not configured (decrypted value is empty)");
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    async fn search_serply(&self, query: &str) -> anyhow::Result<String> {
        let builder = reqwest::Client::builder().timeout(Duration::from_secs(self.timeout_secs));
        let builder =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search");
        let client = builder.build()?;
        self.search_serply_with_client(&client, "https://api.serply.io/v1/search/", query)
            .await
    }

    async fn search_serply_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_serply_api_key()?;

        // Serply is a GET API: the query and result count travel as query-string
        // parameters and the key only as the `X-Api-Key` header. The API sits
        // behind Cloudflare, which rejects requests without a User-Agent, so one
        // is always sent (reqwest sends none by default).
        let num = self.max_results.to_string();
        let response = client
            .get(url)
            .query(&[("q", query), ("num", num.as_str())])
            .header("X-Api-Key", &api_key)
            .header("User-Agent", SERPLY_USER_AGENT)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|err| transport_search_failure("serply", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("serply", status));
        }

        // The success body is streamed through the shared bounded reader
        // before JSON decoding: the parse/render caps bound only the parsed
        // projection, so decoding straight off the response would let the
        // upstream dictate how much this long-lived process buffers. The
        // query-bearing URL also rides along on read and decode failures, so
        // the response path is normalized the same way as the request path.
        let body = response_body::read_bounded(response, Some(SERPLY_RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("serply", "response", err),
                None => bounded_body_search_failure("serply", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("serply", "oversized"));
        }
        let json: serde_json::Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("serply", "decode"))?;
        self.parse_serply_results(&json, query)
    }

    fn parse_serply_results(
        &self,
        json: &serde_json::Value,
        query: &str,
    ) -> anyhow::Result<String> {
        let results = json
            .get("results")
            .and_then(|r| r.as_array())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "serply"})),
                    "web_search: invalid Serply response"
                );
                anyhow::Error::msg("Invalid Serply API response")
            })?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        for (i, result) in results.iter().take(self.max_results).enumerate() {
            let title = result
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("No title");
            let url = result.get("link").and_then(|u| u.as_str()).unwrap_or("");
            let description = result
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");

            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !description.is_empty() {
                block.push(format!("   {}", cap_result_content(description)));
            }
            blocks.push(block);
        }

        Ok(render_results(results_header(query, "Serply"), blocks))
    }

    /// Resolve the optional Keenable API key from `[web_search] keenable_api_key`.
    ///
    /// Like Bocha, there is no boot-time snapshot: the config field is the
    /// single source of truth and is re-read (and decrypted) on every call, so
    /// adding, rotating, or removing the key takes effect without a restart.
    /// Unlike every other keyed provider the key is optional: `Ok(None)`
    /// means "use the public endpoint", not a configuration error.
    ///
    /// An active env override wins outright. The config loader has already
    /// applied it to the in-memory `Config`, and the disk file does not carry
    /// it (`save()` masks env-injected values back out), so rereading
    /// `config.toml` here would lose an env-only key and would resurrect a
    /// stored key that a blank override was set to suppress.
    fn resolve_keenable_api_key(&self) -> anyhow::Result<Option<String>> {
        if let Some(value) = &self.keenable_api_key_override {
            return Ok(Some(value.clone()).filter(|k| !k.is_empty()));
        }

        // `WebSearchTool::new` leaves the config path empty: there is nothing
        // to read, so the tool is keyless by construction.
        if self.config_path.as_os_str().is_empty() {
            return Ok(None);
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "keenable",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Keenable API key"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {} for Keenable API key: {e}",
                self.config_path.display()
            ))
        })?;

        // Deliberately not `format!("{e}")`: the parser's message quotes the
        // offending source line, and a malformed `keenable_api_key` line is
        // the credential itself. Only the stable code and a line number
        // derived from the error span leave this function. A broken config
        // is an error, not a fall-through to keyless search.
        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            let line = config_file::toml_error(&e)
                .and_then(|parse_error| toml_error_line(&contents, parse_error));
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(keenable_config_parse_attrs(&self.config_path, line)),
                "web_search: failed to parse config for Keenable API key"
            );
            let location = line.map(|n| format!(", line={n}")).unwrap_or_default();
            anyhow::Error::msg(format!(
                "Failed to parse config file {} for Keenable API key \
                 (error_code={KEENABLE_CONFIG_PARSE_ERROR_CODE}{location}). \
                 Fix the TOML syntax; the parser message is withheld because \
                 it can quote the offending line.",
                self.config_path.display()
            ))
        })?;

        let Some(raw_key) = config.web_search.keenable_api_key.filter(|k| !k.is_empty()) else {
            return Ok(None);
        };

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            // An encrypted-but-empty value is "no key", not a broken key.
            Ok(Some(plaintext).filter(|k| !k.is_empty()))
        } else {
            Ok(Some(raw_key))
        }
    }

    /// Build the Keenable HTTP client. Redirects are disabled: reqwest drops
    /// `Authorization` and cookies when a redirect leaves the origin but keeps
    /// custom headers, so following a 3xx would replay the POST, `X-API-Key`
    /// included, to whatever origin the response named. A redirect therefore
    /// surfaces as its own status and is classified like any other non-2xx
    /// answer. `search_keenable` and the redirect regression both build their
    /// client here so the policy under test is the policy that ships.
    fn keenable_client(&self) -> reqwest::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search").build()
    }

    async fn search_keenable(
        &self,
        query: &str,
        objective: Option<&str>,
    ) -> anyhow::Result<String> {
        let client = self.keenable_client()?;
        self.search_keenable_with_client(&client, KEENABLE_API_BASE_URL, query, objective)
            .await
    }

    async fn resolve_deepseek_api_key(&self) -> anyhow::Result<String> {
        let key = if let Some(key) = &self.deepseek_api_key_override {
            Some(key.clone())
        } else if self.config_path.as_os_str().is_empty() {
            None
        } else {
            let config_path = self.config_path.clone();
            let secrets_encrypt = self.secrets_encrypt;
            // SecretStore may resolve an external secret via the 1Password CLI.
            tokio::task::spawn_blocking(move || {
                read_deepseek_api_key(&config_path, secrets_encrypt)
            })
            .await
            .map_err(|_| {
                anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-deepseek-key-resolve",
                ))
            })??
        };
        key.as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-deepseek-key-missing",
                ))
            })
    }

    async fn search_deepseek(&self, query: &str, origin: &str) -> anyhow::Result<String> {
        let query = query.trim();
        if query.chars().nth(DEEPSEEK_QUERY_LIMIT).is_some() {
            anyhow::bail!(get_required_tool_string_with_args(
                "tool-web-search-tool-error-deepseek-query-length",
                &[("limit", &DEEPSEEK_QUERY_LIMIT.to_string())],
            ));
        }

        let api_key = self.resolve_deepseek_api_key().await?;
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        let client =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search")
                .build()
                .map_err(|err| transport_search_failure("deepseek", "client", &err))?;
        let response = client
            .post(format!("{origin}/v1/tools/search"))
            .bearer_auth(api_key)
            .json(&json!({"query": query, "count": self.max_results}))
            .send()
            .await
            .map_err(|err| transport_search_failure("deepseek", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("deepseek", status));
        }

        let body = response_body::read_bounded(response, Some(DEEPSEEK_RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("deepseek", "response", err),
                None => bounded_body_search_failure("deepseek", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("deepseek", "oversized"));
        }
        let response: DeepSeekSearchResponse = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("deepseek", "decode"))?;
        if response.results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks = Vec::new();
        for (i, result) in response
            .results
            .into_iter()
            .take(self.max_results)
            .enumerate()
        {
            let mut block = vec![
                format!("{}. {}", i + 1, result.title),
                format!("   {}", result.url),
            ];
            if !result.snippet.is_empty() {
                block.push(format!("   {}", cap_result_content(&result.snippet)));
            }
            blocks.push(block);
        }
        Ok(render_results(results_header(query, "DeepSeek"), blocks))
    }

    /// Inner Keenable request, parameterized on the HTTP client and API base
    /// URL so request-shape tests can target a local mock server. The endpoint
    /// path is chosen here, not by the caller: a configured key selects
    /// `/v1/search` with an `X-API-Key` header, no key selects the public
    /// `/v1/search/public`. Both carry `X-Keenable-Title`, which the public
    /// endpoint requires (it answers 400 without it). Production calls always
    /// go through [`Self::search_keenable`].
    async fn search_keenable_with_client(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        query: &str,
        objective: Option<&str>,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_keenable_api_key()?;
        let path = if api_key.is_some() {
            KEENABLE_SEARCH_PATH
        } else {
            KEENABLE_PUBLIC_SEARCH_PATH
        };
        let url = format!("{}{path}", base_url.trim_end_matches('/'));

        // A model can pass an argument its schema does not offer, so the
        // setting is applied here as well.
        let objective = objective
            .map(str::trim)
            .filter(|value| !value.is_empty() && self.keenable_objective.enabled());
        // `snippet_max_length` is a hint (the API rounds up to a word
        // boundary). Sizing it to the per-result cap keeps the provider from
        // shipping text that `cap_result_content` would drop anyway.
        let mut body = serde_json::json!({
            "query": query,
            "max_results": self.max_results,
            "snippet_max_length": MAX_RESULT_CONTENT_CHARS,
        });
        if let Some(objective) = objective {
            body["objective"] = serde_json::Value::String(objective.to_string());
        }

        let mut request = client
            .post(&url)
            .header(KEENABLE_TITLE_HEADER, KEENABLE_APP_TITLE)
            .json(&body);
        if let Some(key) = api_key.as_deref() {
            request = request.header("X-API-Key", key);
        }

        let response = request
            .send()
            .await
            .map_err(|err| transport_search_failure("keenable", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("keenable", status));
        }

        // The body is provider-controlled and arrives before any of the
        // output caps apply, so it is read through the shared bounded reader,
        // which stops pulling from the socket one byte past the limit. An
        // oversized body is rejected whole: nothing is decoded and nothing
        // of it is echoed.
        let body = crate::helpers::response_body::read_bounded(
            response,
            Some(KEENABLE_MAX_RESPONSE_BYTES),
        )
        .await
        .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
            Some(err) => transport_search_failure("keenable", "response", err),
            None => bounded_body_search_failure("keenable", "body"),
        })?;
        if body.overflowed {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "search_provider": "keenable",
                        "limit_bytes": KEENABLE_MAX_RESPONSE_BYTES,
                    })),
                "web_search: Keenable response exceeded the size limit"
            );
            anyhow::bail!(
                "keenable search failed: response body exceeded {KEENABLE_MAX_RESPONSE_BYTES} \
                 bytes and was not decoded"
            );
        }

        let json: serde_json::Value = serde_json::from_slice(&body.bytes).map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"search_provider": "keenable"})),
                "web_search: Keenable response is not JSON"
            );
            anyhow::Error::msg("Invalid Keenable API response: body is not JSON")
        })?;
        self.parse_keenable_results(&json, query)
    }

    fn parse_keenable_results(
        &self,
        json: &serde_json::Value,
        query: &str,
    ) -> anyhow::Result<String> {
        let results = json
            .get("results")
            .and_then(|r| r.as_array())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "keenable"})),
                    "web_search: invalid Keenable response"
                );
                anyhow::Error::msg("Invalid Keenable API response")
            })?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        for (i, result) in results.iter().take(self.max_results).enumerate() {
            let title = result
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("No title");
            let url = result.get("url").and_then(|u| u.as_str()).unwrap_or("");
            // `snippet` carries the page text; `description` is a legacy field
            // that is normally empty, so it is only a fallback.
            let content = result
                .get("snippet")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| result.get("description").and_then(|d| d.as_str()))
                .unwrap_or("");

            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !content.is_empty() {
                block.push(format!("   {}", cap_result_content(content)));
            }
            blocks.push(block);
        }

        Ok(render_results(results_header(query, "Keenable"), blocks))
    }

    /// Build the "not configured" error for the Firecrawl key, logging which
    /// lookup produced it (`env_override` or `config`).
    fn firecrawl_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(
                    ::serde_json::json!({"search_provider": "firecrawl", "source": source})
                ),
            "web_search: Firecrawl API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-firecrawl-api-key-not-configured",
        ))
    }

    /// Resolve the Firecrawl API key from `[web_search] firecrawl_api_key`.
    ///
    /// Like Serply, there is no boot-time snapshot: the config field is the
    /// single source of truth and is re-read (and decrypted) on every call, so
    /// adding, rotating, or removing the key takes effect without a restart.
    /// An active env override wins outright; a blank override means "not
    /// configured" rather than silently sending the on-disk value.
    fn resolve_firecrawl_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.firecrawl_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::firecrawl_api_key_not_configured("env_override"));
        }

        // `WebSearchTool::new` leaves the config path empty: there is nothing
        // to read, so no key can be configured.
        if self.config_path.as_os_str().is_empty() {
            return Err(Self::firecrawl_api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "firecrawl",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Firecrawl API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-firecrawl-config-read",
                &[("path", &path), ("error", &error)],
            ))
        })?;

        // Deliberately not `format!("{e}")`: the parser's message quotes the
        // offending source line, and a malformed `firecrawl_api_key` line is
        // the credential itself. Only the stable code and a line number
        // derived from the error span leave this function.
        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            let line = config_file::toml_error(&e)
                .and_then(|parse_error| toml_error_line(&contents, parse_error));
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(firecrawl_config_parse_attrs(&self.config_path, line)),
                "web_search: failed to parse config for Firecrawl API key"
            );
            let path = self.config_path.display().to_string();
            let location = line.map_or_else(String::new, |line| {
                let line = line.to_string();
                get_required_tool_string_with_args(
                    "tool-web-search-tool-error-firecrawl-config-parse-line",
                    &[("line", &line)],
                )
            });
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-firecrawl-config-parse",
                &[
                    ("path", &path),
                    ("error_code", FIRECRAWL_CONFIG_PARSE_ERROR_CODE),
                    ("location", &location),
                ],
            ))
        })?;

        let raw_key = config
            .web_search
            .firecrawl_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::firecrawl_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-firecrawl-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Build the Firecrawl HTTP client. Redirects are disabled: reqwest drops
    /// `Authorization` when a redirect leaves the origin, but replaying the
    /// POST (query included) to whatever origin a response named is still
    /// unwanted, so a redirect surfaces as its own status and is classified
    /// like any other non-2xx answer.
    fn firecrawl_client(&self) -> reqwest::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search").build()
    }

    async fn search_firecrawl(&self, query: &str) -> anyhow::Result<String> {
        let client = self.firecrawl_client()?;
        self.search_firecrawl_with_client(&client, FIRECRAWL_SEARCH_URL, query)
            .await
    }

    /// Inner Firecrawl request, parameterized on the HTTP client and endpoint
    /// URL so request-shape tests can target a local mock server. Production
    /// calls always go through [`Self::search_firecrawl`].
    ///
    /// Only the search itself is requested (no `scrapeOptions`): results stay
    /// snippet-sized like every other provider, and `web_fetch` is the tool
    /// that reads full pages.
    async fn search_firecrawl_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_firecrawl_api_key()?;

        // An over-long agent query would be rejected outright, so it is cut to
        // the documented maximum instead.
        let body = serde_json::json!({
            "query": query.chars().take(FIRECRAWL_MAX_QUERY_CHARS).collect::<String>(),
            "limit": self.max_results,
            "sources": ["web"],
            "origin": FIRECRAWL_ORIGIN,
        });

        let response = client
            .post(url)
            .bearer_auth(&api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("firecrawl", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("firecrawl", status));
        }

        // The body is provider-controlled and arrives before any of the output
        // caps apply, so it is read through the shared bounded reader, which
        // stops pulling from the socket one byte past the limit. An oversized
        // body is rejected whole: nothing is decoded and nothing is echoed.
        let body = response_body::read_bounded(response, Some(FIRECRAWL_RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("firecrawl", "response", err),
                None => bounded_body_search_failure("firecrawl", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("firecrawl", "oversized"));
        }
        let json: serde_json::Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("firecrawl", "decode"))?;
        self.parse_firecrawl_results(&json, query)
    }

    fn parse_firecrawl_results(
        &self,
        json: &serde_json::Value,
        query: &str,
    ) -> anyhow::Result<String> {
        // A 2xx can still carry `success: false` with an `error` message. It is
        // provider-controlled text that returns before the capped success path,
        // so it is bounded before it reaches the model.
        if json.get("success").and_then(|s| s.as_bool()) == Some(false) {
            let message = json.get("error").and_then(|m| m.as_str()).map_or_else(
                || get_required_tool_string("tool-web-search-tool-firecrawl-no-error-details"),
                ToOwned::to_owned,
            );
            let message = cap_provider_error(&message);
            return Err(anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-firecrawl-api",
                &[("message", &message)],
            )));
        }

        let data = json.get("data").ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"search_provider": "firecrawl"})),
                "web_search: invalid Firecrawl response"
            );
            anyhow::Error::msg(get_required_tool_string(
                "tool-web-search-tool-error-firecrawl-invalid-response",
            ))
        })?;

        // Firecrawl omits `data.web` when the query matched no web results.
        let results = match data.get("web") {
            None | Some(serde_json::Value::Null) => return Ok(no_results_message(query)),
            Some(web) => web.as_array().ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "firecrawl"})),
                    "web_search: invalid Firecrawl response"
                );
                anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-firecrawl-invalid-response",
                ))
            })?,
        };

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        // Titles, URLs and descriptions are provider-controlled and can carry
        // line breaks, which would split a result block or fake a numbered
        // line. Collapse the whitespace first; a result without a URL is of no
        // use to the agent, so it is skipped.
        let results_with_url = results.iter().filter_map(|result| {
            let field = |name: &str| {
                result
                    .get(name)
                    .and_then(|v| v.as_str())
                    .map(collapse_whitespace)
                    .unwrap_or_default()
            };
            let url = field("url");
            (!url.is_empty()).then(|| (field("title"), url, field("description")))
        });

        for (i, (title, url, description)) in results_with_url.take(self.max_results).enumerate() {
            let title = if title.is_empty() {
                get_required_tool_string("tool-web-search-tool-firecrawl-no-title")
            } else {
                cap_result_content(&title)
            };
            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !description.is_empty() {
                block.push(format!("   {}", cap_result_content(&description)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }

        Ok(render_results(results_header(query, "Firecrawl"), blocks))
    }

    fn parse_brave_results(&self, json: &serde_json::Value, query: &str) -> anyhow::Result<String> {
        let results = json
            .get("web")
            .and_then(|w| w.get("results"))
            .and_then(|r| r.as_array())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "brave"})),
                    "web_search: invalid Brave response"
                );
                anyhow::Error::msg("Invalid Brave API response")
            })?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        for (i, result) in results.iter().take(self.max_results).enumerate() {
            let title = result
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("No title");
            let url = result.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let description = result
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");

            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !description.is_empty() {
                block.push(format!("   {}", cap_result_content(description)));
            }
            blocks.push(block);
        }

        Ok(render_results(results_header(query, "Brave"), blocks))
    }

    /// Resolve the SearXNG instance URL from the boot-time config or by
    /// re-reading `config.toml` at runtime.
    fn resolve_searxng_instance_url(&self) -> anyhow::Result<String> {
        if let Some(ref url) = self.searxng_instance_url
            && !url.is_empty()
        {
            return Ok(url.clone());
        }

        // Slow path: re-read config.toml to pick up values set after boot.
        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "searxng",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for SearXNG URL"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {} for SearXNG instance URL: {e}",
                self.config_path.display()
            ))
        })?;

        let config = config_file::parse_for_section(&contents, "web_search").map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "searxng",
                        "error": format!("{e:#}"),
                    })),
                "web_search: failed to parse config for SearXNG URL"
            );
            anyhow::Error::msg(format!(
                "Failed to parse config file {} for SearXNG instance URL: {e:#}",
                self.config_path.display()
            ))
        })?;

        config
            .web_search
            .searxng_instance_url
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "searxng"})),
                    "web_search: SearXNG instance URL not configured"
                );
                anyhow::Error::msg(SEARXNG_NOT_CONFIGURED_MESSAGE.as_str())
            })
    }

    async fn search_searxng(&self, query: &str) -> anyhow::Result<String> {
        let instance_url = self.resolve_searxng_instance_url()?;
        let base_url = instance_url.trim_end_matches('/');

        let encoded_query = urlencoding::encode(query);
        let search_url = format!(
            "{}/search?q={}&format=json&pageno=1",
            base_url, encoded_query
        );

        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .user_agent("ZeroClaw/1.0");
        let builder =
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search");
        let builder = match self.searxng_tls_ca_cert_path.as_deref() {
            Some(ca_path) => searxng_builder_with_ca(builder, base_url, ca_path)?,
            None => builder,
        };
        let client = builder.build()?;

        let response = client
            .get(&search_url)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| transport_search_failure("searxng", "request", &error))?;

        if !response.status().is_success() {
            return Err(http_search_failure("searxng", response.status()));
        }

        let json = decode_success_json("searxng", &read_success_body("searxng", response).await?)?;
        self.parse_searxng_results(&json, query)
    }

    fn parse_searxng_results(
        &self,
        json: &serde_json::Value,
        query: &str,
    ) -> anyhow::Result<String> {
        let results = json
            .get("results")
            .and_then(|r| r.as_array())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"search_provider": "searxng"})),
                    "web_search: invalid SearXNG response"
                );
                anyhow::Error::msg("Invalid SearXNG API response")
            })?;

        if results.is_empty() {
            return Ok(no_results_message(query));
        }

        let mut blocks: Vec<Vec<String>> = Vec::new();

        for (i, result) in results.iter().take(self.max_results).enumerate() {
            let title = result
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("No title");
            let url = result.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let content = result.get("content").and_then(|c| c.as_str()).unwrap_or("");

            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !content.is_empty() {
                block.push(format!("   {}", cap_result_content(content)));
            }
            blocks.push(block);
        }

        Ok(render_results(results_header(query, "SearXNG"), blocks))
    }
}

// ── Keenable ─────────────────────────────────────────────────────────────────

/// Keenable API origin. The search path is chosen per request by
/// `search_keenable_with_client` depending on whether a key is configured.
const KEENABLE_API_BASE_URL: &str = "https://api.keenable.ai";
/// Keyed search endpoint (`X-API-Key` header).
const KEENABLE_SEARCH_PATH: &str = "/v1/search";
/// Keyless search endpoint, rate-limited per client IP.
const KEENABLE_PUBLIC_SEARCH_PATH: &str = "/v1/search/public";
/// Names the calling application to the API. Mandatory on the public
/// endpoint, harmless on the keyed one, so it is always sent.
const KEENABLE_TITLE_HEADER: &str = "X-Keenable-Title";
const KEENABLE_APP_TITLE: &str = "zeroclaw";
/// Dotted prop-path of the key field, in the form `Config::prop_is_env_overridden`
/// takes. Its env-var spelling is `ZEROCLAW_web_search__keenable_api_key`.
const KEENABLE_API_KEY_PROP_PATH: &str = "web_search.keenable_api_key";
const FIRECRAWL_API_KEY_PROP_PATH: &str = "web_search.firecrawl_api_key";
/// Stable code for a `config.toml` that fails to parse while the Keenable key
/// is being resolved. The parser's own message quotes the offending source
/// line, which for a broken `keenable_api_key = "..."` line is the credential,
/// so only this code and a derived line number reach logs and tool history.
const KEENABLE_CONFIG_PARSE_ERROR_CODE: &str = "web_search.keenable.config_parse_error";
/// Upper bound on a Keenable response body, enforced while the body streams
/// in and before any JSON decoding. A full page of results is tens of
/// kilobytes; anything past this is not a search response the tool would
/// render, so it is rejected instead of buffered.
const KEENABLE_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

// ── Firecrawl ────────────────────────────────────────────────────────────────

/// Firecrawl search endpoint (API v2).
const FIRECRAWL_SEARCH_URL: &str = "https://api.firecrawl.dev/v2/search";
/// Integration tag Firecrawl accepts in the request body to name the caller.
const FIRECRAWL_ORIGIN: &str = "zeroclaw";
/// Longest `query` the search endpoint accepts; a longer one is a 400.
const FIRECRAWL_MAX_QUERY_CHARS: usize = 500;
/// Upper bound on a Firecrawl response body, enforced while the body streams
/// in and before any JSON decoding. A snippet-sized result page is tens of
/// kilobytes; anything past this is rejected instead of buffered.
const FIRECRAWL_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
/// Stable code for a `config.toml` that fails to parse while the Firecrawl key
/// is being resolved. The parser's own message quotes the offending source
/// line, which for a broken `firecrawl_api_key = "..."` line is the
/// credential, so only this code and a derived line number reach logs and
/// tool history.
const FIRECRAWL_CONFIG_PARSE_ERROR_CODE: &str = "web_search.firecrawl.config_parse_error";

// ── Output caps ──────────────────────────────────────────────────────────────
//
// Every provider response is untrusted, unbounded text that lands straight in
// the model's context window. Jina and Bocha are the acute cases: both return
// long markdown / AI-generated summaries per hit, so a single search can crowd
// out a small model's entire context.
//
// Both limits are intentionally constants rather than config keys. There is no
// concrete operator use case for tuning them (per AGENTS.md: no config keys
// without one), and a key here would be one more surface to drift.

/// Maximum characters of provider-supplied body text — snippet, description,
/// content, or AI summary — kept per individual result.
const MAX_RESULT_CONTENT_CHARS: usize = 500;

/// Maximum characters of rendered search output, header line included. The
/// omission note below is appended on top of this budget so the signal that
/// trimming happened can never itself be trimmed away.
const MAX_TOTAL_OUTPUT_CHARS: usize = 16_000;

/// Maximum characters of the caller-supplied query echoed back into rendered
/// output or a "no results" reply. The query is model-controlled and
/// unbounded, so echoing it verbatim lets one oversized query consume — or on
/// the "no results" path, entirely escape — the total output budget.
const MAX_QUERY_ECHO_CHARS: usize = 200;

/// Maximum characters of a provider-supplied error message quoted back to the
/// model. Business-error text is as provider-controlled as result content, and
/// it returns before the rendering caps rather than through them.
const MAX_PROVIDER_ERROR_CHARS: usize = 500;

/// Fluent key for the note appended when [`MAX_TOTAL_OUTPUT_CHARS`] forced
/// results to be dropped or the output to be cut.
const TRUNCATED_RESULTS_NOTE_KEY: &str = "tool-web-search-tool-note-truncated-results";

/// Appended when [`MAX_TOTAL_OUTPUT_CHARS`] forced results to be dropped or
/// the output to be cut, so the model knows the list it sees is partial.
static TRUNCATED_RESULTS_NOTE: LazyLock<String> =
    LazyLock::new(|| crate::i18n::get_required_tool_string(TRUNCATED_RESULTS_NOTE_KEY));

/// Cap one provider-supplied body string, appending a visible `...` marker
/// when text was dropped.
///
/// Truncation is by Unicode character, never by byte, so multibyte text is
/// never split mid-codepoint.
fn cap_result_content(text: &str) -> String {
    truncate_with_ellipsis(text, MAX_RESULT_CONTENT_CHARS)
}

/// Cap the caller's query before it is echoed back to the model.
fn cap_query_echo(query: &str) -> String {
    truncate_with_ellipsis(query, MAX_QUERY_ECHO_CHARS)
}

/// Cap a provider-supplied error message before it is quoted back to the
/// model.
fn cap_provider_error(message: &str) -> String {
    truncate_with_ellipsis(message, MAX_PROVIDER_ERROR_CHARS)
}

/// Header line for a rendered result list. Shared so the echoed query is
/// bounded — and the wording stays identical — across providers.
fn results_header(query: &str, provider: &str) -> String {
    format!(
        "Search results for: {} (via {provider})",
        cap_query_echo(query)
    )
}

/// The reply every provider returns when a search matched nothing.
///
/// One shared function: this path returns before
/// [`render_results`], so it is the only place the echoed query is bounded at
/// all, and a per-provider copy would be a per-provider chance to forget.
fn no_results_message(query: &str) -> String {
    format!("No results found for: {}", cap_query_echo(query))
}

/// Render a header line plus one line-block per result, bounded by
/// [`MAX_TOTAL_OUTPUT_CHARS`].
///
/// Trimming happens at whole-result granularity so the model never receives a
/// result cut off mid-field. Shared by the provider parsers — the cap must
/// not depend on which provider answered.
///
/// Every block line is flattened with [`single_line`] here, for the same
/// reason: titles and snippets are provider-controlled, and a line break in
/// one would split a result block or fake a numbered result line.
fn render_results(header: String, blocks: Vec<Vec<String>>) -> String {
    let mut out = header;
    let mut used = out.chars().count();
    let mut trimmed = false;

    for (index, block) in blocks.into_iter().enumerate() {
        let rendered = block
            .iter()
            .map(String::as_str)
            .map(single_line)
            .collect::<Vec<_>>()
            .join("\n");
        let cost = rendered.chars().count() + 1; // + the joining newline
        // The first result is always emitted: a bare header is strictly less
        // useful than one oversized result, and the hard cap below still
        // bounds whatever that result contains.
        if index > 0 && used + cost > MAX_TOTAL_OUTPUT_CHARS {
            trimmed = true;
            break;
        }
        out.push('\n');
        out.push_str(&rendered);
        used += cost;
    }

    // Only reachable when the always-emitted first result overshoots on its
    // own (a pathological title or URL — those are not content-capped, since a
    // truncated URL is useless for a `web_fetch` follow-up).
    if used > MAX_TOTAL_OUTPUT_CHARS {
        out = truncate_with_ellipsis(&out, MAX_TOTAL_OUTPUT_CHARS);
        trimmed = true;
    }

    if trimmed {
        out.push('\n');
        out.push_str(TRUNCATED_RESULTS_NOTE.as_str());
    }

    out
}

// ── DuckDuckGo scrape hygiene ────────────────────────────────────────────────
//
// The default provider scrapes `html.duckduckgo.com`, and DuckDuckGo blocks
// machines that look automated — which is why this module ships block
// detection at all. Two cheap signals are worth removing: a single fixed
// User-Agent, and a burst of back-to-back requests with no human-scale gap.

/// Realistic desktop browser User-Agents, rotated per request. A single fixed
/// UA is a trivially stable fingerprint across every ZeroClaw install.
const DUCKDUCKGO_USER_AGENTS: &[&str] = &[
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:133.0) Gecko/20100101 Firefox/133.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15",
];

/// `Accept-Language` values varied alongside the User-Agent, so the header set
/// as a whole varies rather than one field moving under a constant remainder.
const DUCKDUCKGO_ACCEPT_LANGUAGES: &[&str] = &[
    "en-US,en;q=0.9",
    "en-US,en;q=0.8",
    "en-GB,en;q=0.9",
    "en-US,en;q=0.9,en-GB;q=0.7",
];

/// `Accept` value sent with every scrape. Static on purpose: real browsers
/// send an essentially fixed value here, so varying it would stand out.
const DUCKDUCKGO_ACCEPT: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8";

/// The browser-shaped header set selected for one scrape request.
struct DuckDuckGoRequestHeaders {
    user_agent: &'static str,
    accept_language: &'static str,
}

/// Select a header set from `entropy`. Pure and total: every input maps to a
/// pool member, so there is no "unlucky value" that yields a ZeroClaw-branded
/// or empty header.
fn duckduckgo_request_headers(entropy: u64) -> DuckDuckGoRequestHeaders {
    let ua_len = DUCKDUCKGO_USER_AGENTS.len() as u64;
    let lang_len = DUCKDUCKGO_ACCEPT_LANGUAGES.len() as u64;
    DuckDuckGoRequestHeaders {
        user_agent: DUCKDUCKGO_USER_AGENTS[(entropy % ua_len) as usize],
        // Divide out the UA index first so the language is not locked to the
        // User-Agent in a fixed pairing.
        accept_language: DUCKDUCKGO_ACCEPT_LANGUAGES[((entropy / ua_len) % lang_len) as usize],
    }
}

/// Minimum randomized gap between two consecutive DuckDuckGo scrapes.
const DUCKDUCKGO_MIN_GAP_MS: u64 = 500;
/// Maximum randomized gap between two consecutive DuckDuckGo scrapes.
const DUCKDUCKGO_MAX_GAP_MS: u64 = 2_000;

/// Map raw entropy onto the inter-request gap, inclusive at both ends.
fn duckduckgo_gap(entropy: u64) -> Duration {
    let span = DUCKDUCKGO_MAX_GAP_MS - DUCKDUCKGO_MIN_GAP_MS + 1;
    Duration::from_millis(DUCKDUCKGO_MIN_GAP_MS + entropy % span)
}

/// Non-cryptographic entropy for scrape jitter and header rotation.
///
/// Deliberately not `rand`: the crate only carries it for the CSPRNG secrets
/// in `mcp_oauth`, and the requirement here is only "not a fixed,
/// fingerprintable pattern", not unpredictability against an adversary. A
/// seeded xorshift64 over one atomic meets that at zero extra cost.
fn scrape_entropy() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);

    let mut next = 0u64;
    // `try_update` retries on contention, so concurrent callers advance the
    // stream rather than reading the same value.
    let _ = STATE.try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
        // xorshift64 requires non-zero state; `| 1` guarantees it even if the
        // clock read fails or lands on a zero low word.
        let mut x = if previous == 0 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9E37_79B9_7F4A_7C15)
                | 1
        } else {
            previous
        };
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        next = x;
        Some(x)
    });

    next
}

/// Serializes scrape requests so concurrent searches cannot burst.
#[derive(Default)]
struct ScrapeThrottle {
    /// Earliest instant at which the next scrape may start. `None` until the
    /// first request has gone out.
    next_allowed: tokio::sync::Mutex<Option<Instant>>,
}

impl ScrapeThrottle {
    /// Block until this caller's turn, then reserve the following `gap`.
    ///
    /// The mutex is held across the sleep on purpose: that is what makes
    /// concurrent callers queue behind one another. Releasing it before
    /// sleeping would let every waiter observe the same `next_allowed` and
    /// fire simultaneously — exactly the burst this exists to prevent.
    async fn acquire(&self, gap: Duration) {
        let mut next_allowed = self.next_allowed.lock().await;

        if let Some(deadline) = *next_allowed {
            let now = Instant::now();
            if deadline > now {
                tokio::time::sleep(deadline - now).await;
            }
        }

        *next_allowed = Some(Instant::now() + gap);
    }
}

/// Process-global: DuckDuckGo rate-limits per source address, so the gap has
/// to hold across every agent and tool instance in the process, not per tool.
static DUCKDUCKGO_THROTTLE: LazyLock<ScrapeThrottle> = LazyLock::new(ScrapeThrottle::default);

fn duckduckgo_endpoint(route: WebSearchProviderRoute) -> &'static str {
    if route == WebSearchProviderRoute::DuckDuckGoLite {
        duckduckgo_lite::URL
    } else {
        "https://html.duckduckgo.com/html/"
    }
}

fn decode_ddg_redirect_url(raw_url: &str) -> String {
    if let Some((_, encoded)) = raw_url.split_once("uddg=") {
        let encoded = encoded.split('&').next().unwrap_or(encoded);
        if let Ok(decoded) = urlencoding::decode(encoded) {
            return decoded.into_owned();
        }
    }

    raw_url.to_string()
}

/// Fluent key for the unconfigured-SearXNG guidance.
const SEARXNG_NOT_CONFIGURED_KEY: &str = "tool-web-search-tool-error-searxng-not-configured";

/// Names only surfaces that exist: no code reads a `SEARXNG_INSTANCE_URL` env
/// var, so the env route is the generic `ZEROCLAW_<path>` override grammar
/// (`.` -> `__`) implemented in `zeroclaw-config::env_overrides`.
static SEARXNG_NOT_CONFIGURED_MESSAGE: LazyLock<String> =
    LazyLock::new(|| crate::i18n::get_required_tool_string(SEARXNG_NOT_CONFIGURED_KEY));

/// Fluent key for the DuckDuckGo block guidance.
const DUCKDUCKGO_BLOCK_MESSAGE_KEY: &str = "tool-web-search-tool-error-duckduckgo-blocked";

/// Addressed to the model, not to a human operator: this text is returned as a
/// tool error and the model is the only reader. Retrying or rephrasing is the
/// default instinct and the worst possible response — it deepens the block — so
/// the message names the recoveries explicitly instead of describing the fault.
static DUCKDUCKGO_BLOCK_MESSAGE: LazyLock<String> =
    LazyLock::new(|| crate::i18n::get_required_tool_string(DUCKDUCKGO_BLOCK_MESSAGE_KEY));

fn record_codex_sources<'a>(query: &str, sources: impl Iterator<Item = &'a str>) {
    if let Some(store) = zeroclaw_api::link_provenance::LinkProvenance::current() {
        let links = sources
            .filter_map(|s| reqwest::Url::parse(s).ok())
            .collect();
        crate::helpers::link_provenance::record_search_urls(&store, query, links);
    }
}

fn codex_search_failure(err: anyhow::Error) -> anyhow::Error {
    use zeroclaw_providers::openai_codex::{search::SearchError, usage::CodexUsageError};
    // Only the tool's own dispatch callback has already selected a Fluent message.
    // Never forward an opaque provider error, including its source chain.
    let key = match err.downcast::<SearchError>() {
        Ok(SearchError::Dispatch(refusal)) => return refusal,
        Ok(SearchError::RateLimited) => {
            return http_search_failure("codex", reqwest::StatusCode::TOO_MANY_REQUESTS);
        }
        Ok(SearchError::Http(status)) => {
            return anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-codex-http",
                &[("status", &status.to_string())],
            ));
        }
        Ok(SearchError::Expired) => "tool-web-search-tool-error-codex-expired",
        Ok(SearchError::Reauthenticate) => "tool-web-search-tool-error-codex-reauth",
        Ok(SearchError::External) => "tool-web-search-tool-error-codex-external",
        Ok(SearchError::Credentials(reason)) => match reason {
            CodexUsageError::ProfileNotFound { .. } => "tool-web-search-tool-error-codex-not-found",
            CodexUsageError::AuthStoreUnreadable => "tool-web-search-tool-error-codex-unreadable",
            CodexUsageError::AccountIdMismatch => "tool-web-search-tool-error-codex-mismatch",
            _ => "tool-web-search-tool-error-codex-credentials",
        },
        Ok(SearchError::Query) => "tool-web-search-tool-error-codex-query",
        Ok(SearchError::Model) => "tool-web-search-tool-error-codex-model",
        Ok(SearchError::Profile) => "tool-web-search-tool-error-codex-profile",
        Ok(SearchError::Endpoint) => "tool-web-search-tool-error-codex-endpoint",
        Ok(SearchError::Client) => "tool-web-search-tool-error-codex-client",
        Ok(SearchError::Request) => "tool-web-search-tool-error-codex-request",
        Ok(SearchError::Transport) => "tool-web-search-tool-error-codex-transport",
        Ok(SearchError::Interrupted) => "tool-web-search-tool-error-codex-interrupted",
        Ok(SearchError::TooLarge) => "tool-web-search-tool-error-codex-too-large",
        Ok(SearchError::InvalidResponse) => "tool-web-search-tool-error-codex-invalid-response",
        Ok(SearchError::Incomplete) => "tool-web-search-tool-error-codex-incomplete",
        Ok(SearchError::Uncited) => "tool-web-search-tool-error-codex-uncited",
        Err(_) => "tool-web-search-tool-error-codex-failed",
    };
    anyhow::Error::msg(get_required_tool_string(key))
}

/// Fluent key for the HTTP 429 guidance.
const RATE_LIMITED_HINT_KEY: &str = "tool-web-search-tool-error-rate-limited";

/// Addressed to the model. A 429 answers a burst of searches, so the generic
/// "retry" hint invites the next call in the same turn to hit the same limit.
/// This hint forbids that and names the recoveries the model can take alone.
static RATE_LIMITED_HINT: LazyLock<String> =
    LazyLock::new(|| crate::i18n::get_required_tool_string(RATE_LIMITED_HINT_KEY));

fn duckduckgo_block_message(
    status: reqwest::StatusCode,
    final_url_is_block: bool,
    html_contains_block: bool,
) -> Option<&'static str> {
    if status == reqwest::StatusCode::FORBIDDEN || final_url_is_block || html_contains_block {
        Some(DUCKDUCKGO_BLOCK_MESSAGE.as_str())
    } else {
        None
    }
}

/// Classify a non-2xx HTTP status into a coarse search status for the agent-
/// visible error tag. Called only on the failure path (`!status.is_success()`);
/// 2xx never reaches here.
///
/// These classes are coarse heuristics, not verified provider contracts — a
/// status code alone does not prove why a provider refused the request, and
/// providers differ. 451 stays `Blocked` because RFC 9110 ties it to a
/// legal-refusal reason; 5xx, 429, and 408 are `Unavailable` (provider-side or
/// transient); other non-2xx statuses fall through to `ClientError` (request/
/// credential side). DuckDuckGo's confirmed CAPTCHA block is intercepted
/// upstream by `duckduckgo_block_message`, so this helper only sees non-block
/// failures. The agent should treat the tag as a hint to verify, not a diagnosis.
fn classify_http_status(status: reqwest::StatusCode) -> SearchStatus {
    match status.as_u16() {
        451 => SearchStatus::Blocked, // legal block (RFC-tied refusal reason)
        408 | 429 | 500..=599 => SearchStatus::Unavailable, // provider-side / transient
        _ => SearchStatus::ClientError, // other non-success → request/credential side (coarse)
    }
}

/// Build a provider HTTP-failure error whose message carries a precise
/// `search_status` tag (blocked / unavailable / client_error) and an actionable
/// hint matching the class. The central tool executor owns the failure log
/// record; this helper emits no log of its own.
///
/// The runtime (`tool_execution.rs`) forwards the `Err` returned by `execute`
/// to the agent as readable text, so placing actionable hints in the message
/// makes them visible to the agent. A 429 keeps the `unavailable` tag but gets
/// its own hint, because retrying is the wrong move for a rate limit.
fn http_search_failure(provider: &str, status: reqwest::StatusCode) -> anyhow::Error {
    let search_status = classify_http_status(status);
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let summary = get_required_tool_string_with_args(
            "tool-web-search-tool-error-http-summary",
            &[("provider", provider)],
        );
        return anyhow::Error::msg(format!(
            "{summary} (search_status={}, http={}). {}",
            search_status.as_str(),
            status.as_u16(),
            RATE_LIMITED_HINT.as_str(),
        ));
    }
    let hint = search_status_hint(search_status);
    anyhow::Error::msg(format!(
        "{provider} search failed (search_status={}, http={status}). {hint}",
        search_status.as_str(),
    ))
}

/// Actionable hint matching a `search_status` class, shared by the HTTP-status
/// and transport failure builders so the agent sees one vocabulary.
fn search_status_hint(search_status: SearchStatus) -> &'static str {
    match search_status {
        SearchStatus::Blocked | SearchStatus::Unavailable => {
            "Provider may be transiently unavailable or blocking the request; retry, or try a different provider (SearXNG, Brave, or Tavily)."
        }
        SearchStatus::ClientError => {
            "The provider refused the request; verify the query, credentials, billing or quota, and provider configuration."
        }
    }
}

/// Build a provider transport-failure error (request send or response decode)
/// that is safe to forward to the model.
///
/// `reqwest::Error` displays the request URL, and for GET providers that URL
/// carries the model-supplied query, so the raw error must never reach the
/// model-visible tool result (the runtime forwards `execute` errors as text).
/// Only the provider, the failing stage and a coarse failure category survive;
/// the URL and the error's source chain are dropped. Mirrors the
/// `search_status=` tagging of `http_search_failure`, with `transport=` in
/// place of `http=`.
fn transport_search_failure(provider: &str, stage: &str, err: &reqwest::Error) -> anyhow::Error {
    let (search_status, category) = if err.is_timeout() {
        (SearchStatus::Unavailable, "timeout")
    } else if err.is_connect() {
        (SearchStatus::Unavailable, "connect")
    } else if err.is_decode() {
        (SearchStatus::Unavailable, "decode")
    } else if err.is_body() {
        (SearchStatus::Unavailable, "body")
    } else if err.is_redirect() {
        (SearchStatus::Unavailable, "redirect")
    } else if err.is_builder() || err.is_request() {
        (SearchStatus::ClientError, "request")
    } else {
        (SearchStatus::Unavailable, "transport")
    };
    anyhow::Error::msg(format!(
        "{provider} search failed (search_status={}, transport={category}, stage={stage}). {}",
        search_status.as_str(),
        search_status_hint(search_status)
    ))
}

/// Build a provider failure for the bounded success-body path (stream read,
/// byte-cap overflow, or JSON decode of the capped bytes), mirroring
/// `transport_search_failure`'s tag vocabulary. `category` is a compile-time
/// tag (`body`, `oversized`, `decode`); the response bytes, the JSON parse
/// error (which can quote body fragments), and the query-bearing URL never
/// reach the message.
fn bounded_body_search_failure(provider: &str, category: &str) -> anyhow::Error {
    anyhow::Error::msg(format!(
        "{provider} search failed (search_status={}, transport={category}, stage=response). {}",
        SearchStatus::Unavailable.as_str(),
        search_status_hint(SearchStatus::Unavailable)
    ))
}

/// Upper bound on a success body from the providers that have no limit of
/// their own, enforced while the body streams in and before any decoding. A
/// result page is tens of kilobytes; anything past this is refused instead of
/// buffered by this long-lived process.
const SEARCH_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;

/// Read a provider's success body through the shared bounded reader. Read
/// failures keep `transport_search_failure`'s tags, because reqwest's own
/// message carries the request URL, which holds the query for GET providers.
async fn read_success_body(provider: &str, response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let body = response_body::read_bounded(response, Some(SEARCH_RESPONSE_LIMIT_BYTES))
        .await
        .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
            Some(err) => transport_search_failure(provider, "response", err),
            None => bounded_body_search_failure(provider, "body"),
        })?;
    if body.overflowed {
        return Err(bounded_body_search_failure(provider, "oversized"));
    }
    Ok(body.bytes)
}

/// Decode a bounded success body as JSON. The parser's error can quote body
/// fragments, so only the `decode` tag reaches the message.
fn decode_success_json(provider: &str, body: &[u8]) -> anyhow::Result<serde_json::Value> {
    serde_json::from_slice(body).map_err(|_| bounded_body_search_failure(provider, "decode"))
}

/// One-based line of a TOML parse failure, derived from the error span so the
/// parser's own text, which quotes the offending line, never has to be
/// rendered. `None` when the parser attached no span.
fn toml_error_line(contents: &str, error: &toml::de::Error) -> Option<usize> {
    let start = error.span()?.start.min(contents.len());
    let newlines = contents.as_bytes()[..start]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count();
    Some(newlines + 1)
}

/// Structured attributes for the Keenable config-parse failure record: the
/// path, the stable error code, and the derived line. No parser output.
fn keenable_config_parse_attrs(config_path: &Path, line: Option<usize>) -> serde_json::Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "keenable",
        "error_code": KEENABLE_CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

/// Collapse every run of whitespace (including line breaks) to one space.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Flatten one rendered result line onto a single physical line. The leading
/// spaces are the renderer's own indent and are kept; everything after them
/// has its whitespace collapsed, so no line break survives.
fn single_line(line: &str) -> String {
    let text = line.trim_start_matches(' ');
    // The trimmed indent is all spaces, so rebuild it instead of slicing.
    let indent = " ".repeat(line.len() - text.len());
    format!("{indent}{}", collapse_whitespace(text))
}

/// Structured attributes for the Firecrawl config-parse failure record: the
/// path, the stable error code, and the derived line. No parser output.
fn firecrawl_config_parse_attrs(config_path: &Path, line: Option<usize>) -> serde_json::Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "firecrawl",
        "error_code": FIRECRAWL_CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn strip_tags(content: &str) -> String {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<[^>]+>").expect("strip_tags regex must compile"));
    RE.replace_all(content, "").to_string()
}

/// Plain text of a scraped HTML fragment: tags are dropped first, then
/// character references (`&amp;`, `&#x27;`, ...) are decoded, so an escaped
/// `&lt;b&gt;` comes through as literal text instead of being stripped.
fn html_fragment_text(fragment: &str) -> String {
    nanohtml2text::html2text(&strip_tags(fragment))
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search_tool"
    }

    fn description(&self) -> &str {
        "Search the web for information. Returns search results, or a cited answer and source URLs with the Codex backend. Use this to find current information, news, or research topics."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let mut properties = json!({
            "query": {
                "type": "string",
                "description": "The search query. Be specific for better results."
            }
        });
        if resolve_web_search_provider(&self.model_provider).route
            == WebSearchProviderRoute::Keenable
            && self.keenable_objective.enabled()
        {
            properties["objective"] = json!({
                "type": "string",
                "description": "Optional one to three sentences describing what you are trying to achieve. Keenable uses it to rank results toward that goal."
            });
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": ["query"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.execute_with_deepseek_origin(args, DEEPSEEK_SEARCH_ORIGIN)
            .await
    }
}

impl WebSearchTool {
    async fn execute_with_deepseek_origin(
        &self,
        args: serde_json::Value,
        deepseek_origin: &str,
    ) -> anyhow::Result<ToolResult> {
        let query = args.get("query").and_then(|q| q.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "query"})),
                "web_search: missing query parameter"
            );
            anyhow::Error::msg("Missing required parameter: query")
        })?;

        if query.trim().is_empty() {
            anyhow::bail!("Search query cannot be empty");
        }
        let objective = args
            .get("objective")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let resolution = resolve_web_search_provider(&self.model_provider);
        // The query is tool input, which the operator's tool I/O logging
        // policy and denylist govern, so this record carries its length and
        // never its text.
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "search_provider": resolution.canonical_provider,
                    "query_chars": query.chars().count(),
                })
            ),
            "web_search: searching"
        );
        if resolution.used_fallback {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "Unknown web search model_provider '{}'; falling back to '{}'",
                    self.model_provider, resolution.canonical_provider
                )
            );
        }

        let result = match resolution.route {
            WebSearchProviderRoute::DuckDuckGo | WebSearchProviderRoute::DuckDuckGoLite => {
                self.search_duckduckgo(resolution.route, query).await?
            }
            WebSearchProviderRoute::Codex => {
                return self.search_codex(query).await.inspect_err(|_| {
                    // Record the failure once without exposing the query, profile, or upstream body.
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"search_provider": "codex"})),
                        "web_search: Codex lookup failed"
                    );
                });
            }
            WebSearchProviderRoute::Brave => self.search_brave(query).await?,
            WebSearchProviderRoute::Tavily => self.search_tavily(query).await?,
            WebSearchProviderRoute::SearXNG => self.search_searxng(query).await?,
            WebSearchProviderRoute::Jina => self.search_jina(query).await?,
            WebSearchProviderRoute::Bocha => self.search_bocha(query).await?,
            WebSearchProviderRoute::AnySearch => self.search_anysearch(query).await?,
            WebSearchProviderRoute::Serply => self.search_serply(query).await?,
            WebSearchProviderRoute::Parallel => self.search_parallel(parallel::URL, query).await?,
            WebSearchProviderRoute::ContextDev => {
                self.search_contextdev(contextdev::URL, query).await?
            }
            WebSearchProviderRoute::Keenable => self.search_keenable(query, objective).await?,
            WebSearchProviderRoute::Firecrawl => self.search_firecrawl(query).await?,
            WebSearchProviderRoute::SpecStream => self.search_specstream(query).await?,
            WebSearchProviderRoute::Exa => self.search_exa(query).await?,
            WebSearchProviderRoute::Autom => self.search_autom(query).await?,
            WebSearchProviderRoute::Sofya => self.search_sofya(query).await?,
            WebSearchProviderRoute::SearchApi => self.search_searchapi(query).await?,
            WebSearchProviderRoute::TinyFish => self.search_tinyfish(query).await?,
            WebSearchProviderRoute::Perplexity => {
                self.search_perplexity(perplexity::URL, query).await?
            }
            WebSearchProviderRoute::DeepSeek => {
                self.search_deepseek(query, deepseek_origin).await?
            }
            WebSearchProviderRoute::AimlApi => self.search_aimlapi(query).await?,
        };

        // Result links count as seen for the fetch provenance rule; the
        // runtime scopes a store only when that rule is on.
        if let Some(store) = zeroclaw_api::link_provenance::LinkProvenance::current() {
            crate::helpers::link_provenance::record_search_results(&store, query, &result);
        }

        Ok(ToolResult {
            success: true,
            output: result.into(),
            error: None,
        })
    }
}

/// Upper bound for a SearXNG CA bundle, as for MCP server CAs.
const MAX_SEARXNG_TLS_CA_BYTES: usize = 1024 * 1024;

/// Add the `[web_search] searxng_tls_ca_cert_path` roots to a SearXNG client builder.
///
/// The CA is additive (built-in roots stay, chain and hostname checks stay on). A private CA
/// only makes sense over TLS, so the instance URL must be `https://`, and a redirect to
/// plaintext is refused rather than silently leaving TLS.
fn searxng_builder_with_ca(
    builder: reqwest::ClientBuilder,
    base_url: &str,
    ca_path: &str,
) -> anyhow::Result<reqwest::ClientBuilder> {
    let scheme_ok = reqwest::Url::parse(base_url)
        .map(|url| url.scheme() == "https")
        .unwrap_or(false);
    if !scheme_ok {
        anyhow::bail!(
            "web_search: searxng_tls_ca_cert_path requires an https:// searxng_instance_url; refusing plaintext"
        );
    }
    if !Path::new(ca_path).is_absolute() {
        anyhow::bail!("web_search: searxng_tls_ca_cert_path must be absolute: `{ca_path}`");
    }
    let pem = read_searxng_ca_pem(ca_path)?;
    let certificates = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
        anyhow::Error::msg(format!(
            "web_search: invalid PEM CA bundle at `{ca_path}`: {e}"
        ))
    })?;
    if certificates.is_empty() {
        anyhow::bail!("web_search: CA bundle `{ca_path}` contained no certificates");
    }
    let mut builder = builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error(std::io::Error::other("web_search: too many redirects"))
        } else if attempt.url().scheme() == "https" {
            attempt.follow()
        } else {
            attempt.error(std::io::Error::other(
                "web_search: searxng_tls_ca_cert_path forbids redirecting to plaintext",
            ))
        }
    }));
    for certificate in certificates {
        builder = builder.add_root_certificate(certificate);
    }
    Ok(builder)
}

/// Read the CA bundle through one handle: `O_NONBLOCK` so a FIFO swapped in at the path cannot
/// park the thread, the file type checked on that handle, and the size capped while reading.
fn read_searxng_ca_pem(path: &str) -> anyhow::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| {
        anyhow::Error::msg(format!(
            "web_search: cannot read CA bundle at `{path}`: {e}"
        ))
    })?;
    let meta = file.metadata().map_err(|e| {
        anyhow::Error::msg(format!(
            "web_search: cannot inspect CA bundle at `{path}`: {e}"
        ))
    })?;
    if !meta.file_type().is_file() {
        anyhow::bail!("web_search: CA bundle path must name a regular file: `{path}`");
    }
    let mut pem = Vec::new();
    file.take(MAX_SEARXNG_TLS_CA_BYTES as u64 + 1)
        .read_to_end(&mut pem)
        .map_err(|e| {
            anyhow::Error::msg(format!(
                "web_search: cannot read CA bundle at `{path}`: {e}"
            ))
        })?;
    if pem.len() > MAX_SEARXNG_TLS_CA_BYTES {
        anyhow::bail!(
            "web_search: CA bundle at `{path}` exceeds the {MAX_SEARXNG_TLS_CA_BYTES}-byte limit"
        );
    }
    Ok(pem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use WebSearchProviderRoute::DuckDuckGo;

    #[tokio::test]
    async fn codex_search_records_exact_sources_only_in_the_current_conversation() {
        use crate::helpers::link_provenance::{ProvenanceMatch, check};
        use zeroclaw_api::link_provenance::LinkProvenance;

        let store = Arc::new(LinkProvenance::new());
        let cited = "https://docs.example/guide?edition=2";
        let extra = "https://other.example/part!";
        let echoed = "https://sub.query.example/page";
        let seen = |s: &str| check(&reqwest::Url::parse(s).unwrap(), Some(&store), &[]);
        assert_eq!(seen(cited), None);
        zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
            .scope(Some(store.clone()), async {
                record_codex_sources("query.example", [cited, extra, echoed].into_iter());
            })
            .await;
        assert_eq!(seen(cited), Some(ProvenanceMatch::SeenLink));
        assert_eq!(seen(extra), Some(ProvenanceMatch::SeenLink));
        assert_eq!(seen(echoed), None);
        assert_eq!(seen("https://docs.example/guide?edition=3"), None);
        assert_eq!(seen("https://other.example/part"), None);
        assert!(!store.has_principal_host("docs.example"));
        let other = LinkProvenance::new();
        assert_eq!(
            check(&reqwest::Url::parse(cited).unwrap(), Some(&other), &[]),
            None
        );
        record_codex_sources("another query", ["https://unscoped.example/a"].into_iter());
        assert_eq!(seen("https://unscoped.example/a"), None);
    }

    #[test]
    fn codex_search_uses_shared_guidance_only_for_provider_rate_limits() {
        use zeroclaw_providers::openai_codex::search::SearchError;
        let msg = codex_search_failure(SearchError::RateLimited.into()).to_string();
        assert_eq!(
            msg,
            http_search_failure("codex", reqwest::StatusCode::TOO_MANY_REQUESTS).to_string()
        );
        assert!(msg.ends_with(RATE_LIMITED_HINT.as_str()), "{msg}");
        let other = codex_search_failure(SearchError::Http(503).into()).to_string();
        assert_eq!(
            other,
            get_required_tool_string_with_args(
                "tool-web-search-tool-error-codex-http",
                &[("status", "503")],
            )
        );
        assert!(other.contains("503") && !other.contains(RATE_LIMITED_HINT.as_str()));
    }

    // Tool locale and catalogs are cached process-wide. Use a fresh process so
    // neither the default language nor this test leaks into concurrent tests.
    #[test]
    fn codex_search_uses_disk_translations_and_safe_fallbacks() {
        use zeroclaw_providers::openai_codex::search::SearchError;
        const CHILD: &str = "ZEROCLAW_TEST_CODEX_SEARCH_LOCALE";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let locale = dir.path().join("data/ftl/fi");
            std::fs::create_dir_all(&locale).unwrap();
            std::fs::write(dir.path().join("config.toml"), "locale = 'fi'\n").unwrap();
            std::fs::write(locale.join("tools.ftl"), concat!(
                "tool-web-search-tool-error-codex-http = Haku palautti HTTP-tilan { $status }.\n",
                "tool-web-search-tool-error-codex-interrupted = Vastaus katkesi.\n",
                "tool-web-search-tool-error-http-summary = Haku epäonnistui: { $provider }\n",
                "tool-web-search-tool-error-rate-limited = Älä yritä uudelleen.\n",
                "tool-web-search-tool-error-codex-failed = Haku epäonnistui.\n",
            )).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "web_search_tool::tests::codex_search_uses_disk_translations_and_safe_fallbacks", "--nocapture"])
                .env(CHILD, "1")
                .env("ZEROCLAW_CONFIG_DIR", dir.path())
                .output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }
        let render = |reason: SearchError| {
            let err = codex_search_failure(anyhow::Error::new(reason).context("private marker"));
            format!("{err:#}")
        };
        assert_eq!(
            render(SearchError::Http(503)),
            "Haku palautti HTTP-tilan 503."
        );
        assert_eq!(render(SearchError::Interrupted), "Vastaus katkesi.");
        assert_eq!(
            render(SearchError::RateLimited),
            "Haku epäonnistui: codex (search_status=unavailable, http=429). Älä yritä uudelleen."
        );
        // A missing translation must fall back to the embedded English catalog.
        assert_eq!(
            render(SearchError::Incomplete),
            "Codex search did not complete."
        );
        let unknown = codex_search_failure(anyhow::Error::msg("private body or query"));
        assert_eq!(format!("{unknown:#}"), "Haku epäonnistui.");
        let refusal = get_required_tool_string("tool-web-search-tool-error-codex-changed");
        let denied = SearchError::Dispatch(anyhow::Error::msg(refusal.clone()));
        assert_eq!(codex_search_failure(denied.into()).to_string(), refusal);
    }

    #[tokio::test]
    async fn codex_search_failure_log_omits_query() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut events = zeroclaw_log::subscribe_or_install();
        const QUERY: &str = "synthetic-search-trace-marker";
        // The absent model rejects locally; no credential or network access.
        let tool = WebSearchTool::new("codex".into(), None, None, 1, 1);
        assert!(tool.execute(json!({"query": QUERY})).await.is_err());
        let mut saw_failure = false;
        while let Ok(event) = events.try_recv() {
            assert!(!event.to_string().contains(QUERY));
            if event["message"] == "web_search: Codex lookup failed" {
                assert_eq!(event["attributes"]["search_provider"], "codex");
                saw_failure = true;
            }
        }
        assert!(saw_failure, "expected a provider failure record");
    }

    #[tokio::test]
    async fn codex_backend_requires_explicit_model_and_auth_store_without_fallback() {
        let tool = WebSearchTool::new(" CODEX ".to_owned(), None, None, 3, 10);
        let q = json!({"query":"RFC 9110"});
        assert!(
            tool.execute(q.clone())
                .await
                .unwrap_err()
                .to_string()
                .contains("codex_model")
        );
        let mut config = zeroclaw_config::schema::WebSearchConfig {
            codex_model: Some("model".into()),
            ..Default::default()
        };
        let tool = tool.with_codex_config(&config, None);
        assert!(
            tool.execute(q.clone())
                .await
                .unwrap_err()
                .to_string()
                .contains("codex_auth_profile")
        );
        config.codex_auth_profile = Some("research".into());
        let tool = tool.with_codex_config(&config, None);
        assert!(
            tool.execute(q)
                .await
                .unwrap_err()
                .to_string()
                .contains("auth store")
        );
    }

    #[tokio::test]
    async fn codex_search_relative_config_and_missing_profile_leave_action_available() {
        let dir = tempfile::tempdir().unwrap();
        let relative = std::path::Path::new(".")
            .join("synthetic-missing-store")
            .join("config.toml");
        let mut tool = WebSearchTool::new("codex".into(), None, None, 1, 1);
        tool.config_path = relative;
        let config = zeroclaw_config::schema::WebSearchConfig {
            codex_model: Some("test-model".into()),
            codex_auth_profile: Some("synthetic-missing".into()),
            ..Default::default()
        };
        let budget = Arc::new(SecurityPolicy {
            workspace_dir: dir.path().into(),
            max_actions_per_hour: 1,
            ..Default::default()
        });
        let tool = tool.with_codex_config(&config, None);
        assert!(tool.config_path.is_absolute());
        let tool = tool.rate_limited(budget.clone());
        let error = tool.execute(json!({"query":"query"})).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            get_required_tool_string("tool-web-search-tool-error-codex-not-found")
        );
        budget
            .reserve_action()
            .expect("local rejection must not consume budget")
            .commit();
        let denied = tool.execute(json!({"query":"query"})).await.unwrap();
        assert!(!denied.success);
        assert!(denied.error.unwrap().contains("Rate limit exceeded"));
    }

    #[tokio::test]
    async fn retained_codex_search_cannot_charge_either_profile_until_rebuilt() {
        use zeroclaw_config::{live::LiveConfig, schema::Config};
        let mut config = Config::default();
        config.web_search.enabled = true;
        config.web_search.search_provider = "codex".into();
        config.web_search.codex_auth_profile = Some("b".into());
        config.web_search.codex_model = Some("test".into());
        let live = LiveConfig::new(config.clone());
        let build = |cfg: &Config| {
            WebSearchTool::new("codex".into(), None, None, 1, 1)
                .with_codex_config(&cfg.web_search, Some(live.handle()))
        };
        let retained = build(&config);
        let before = retained.with_codex_settings(|s| Ok(s.clone())).unwrap();
        let budget = SecurityPolicy {
            max_actions_per_hour: 1,
            ..Default::default()
        };
        config.web_search.codex_auth_profile = Some("c".into());
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        // Already prepared B and a fresh lookup through the retained tool both fail locally.
        assert!(
            retained
                .admit_codex_dispatch(&before, budget.reserve_action().unwrap())
                .is_err()
        );
        let err = retained
            .execute(json!({"query":"synthetic"}))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            get_required_tool_string("tool-web-search-tool-error-codex-reload")
        );
        let rebuilt = build(&config);
        let after = rebuilt.with_codex_settings(|s| Ok(s.clone())).unwrap();
        assert_eq!(after.profile.as_deref(), Some("c"));
        assert!(
            rebuilt
                .admit_codex_dispatch(&before, budget.reserve_action().unwrap())
                .is_err()
        );
        rebuilt
            .admit_codex_dispatch(&after, budget.reserve_action().unwrap())
            .unwrap();
        assert!(budget.reserve_action().is_none());
    }

    #[test]
    fn retained_codex_search_uses_published_selection_and_honors_revocation() {
        use zeroclaw_config::{live::LiveConfig, schema::Config};
        let mut config = Config::default();
        config.web_search.search_provider = "codex".into();
        config.web_search.enabled = true;
        config.web_search.codex_model = Some("first".into());
        config.web_search.codex_auth_profile = Some("one".into());
        let live = LiveConfig::new(config.clone());
        let tool = WebSearchTool::new("codex".into(), None, None, 1, 1)
            .with_codex_config(&config.web_search, Some(live.handle()));
        let settings = || tool.with_codex_settings(|current| Ok(current.clone()));
        let budget = SecurityPolicy {
            max_actions_per_hour: 1,
            ..Default::default()
        };
        let admit = |prepared: &CodexSearchSettings| {
            tool.admit_codex_dispatch(prepared, budget.reserve_action().unwrap())
        };
        let original = settings().unwrap();
        config.web_search.codex_model = Some("second".into());
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        assert!(admit(&original).is_err());
        let rotated = settings().unwrap();
        assert_eq!(rotated.model.as_deref(), Some("second"));
        assert_eq!(rotated.profile.as_deref(), Some("one"));

        // Changing just the limits also invalidates an already prepared request.
        config.web_search.timeout_secs = 93;
        config.web_search.max_results = 8;
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        assert!(admit(&rotated).is_err());
        let updated = settings().unwrap();
        assert_eq!(updated.timeout, Duration::from_secs(93));
        assert_eq!(updated.max_results, 8);

        config.web_search.enabled = false;
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        assert!(admit(&updated).is_err());
        config.web_search.enabled = true;
        config.web_search.search_provider = "searxng".into();
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        assert!(admit(&updated).is_err());
        config.web_search.search_provider = "codex".into();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        admit(&settings().unwrap()).unwrap();
        assert!(
            budget.reserve_action().is_none(),
            "only the admitted dispatch was charged"
        );
    }

    #[test]
    fn web_search_from_config_preserves_serply_override_state() {
        let mut config = Config::default();
        let path = "web_search.serply_api_key";
        config.set_prop(path, "stored-key").unwrap();
        assert_eq!(
            WebSearchTool::from_config(&config).serply_api_key_override,
            None
        );

        config.set_prop(path, "env-key").unwrap();
        config.env_overridden_paths.insert(path.into());
        assert_eq!(
            WebSearchTool::from_config(&config).serply_api_key_override,
            Some(Some("env-key".into()))
        );

        config.set_prop(path, "").unwrap();
        assert_eq!(
            WebSearchTool::from_config(&config).serply_api_key_override,
            Some(None)
        );
    }

    #[tokio::test]
    async fn deepseek_sends_configured_search_and_renders_ranked_results() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy_guard = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config: Config = toml::from_str(
            "[web_search]\nsearch_provider = \"deepseek\"\ndeepseek_api_key = \"fixture-key\"\nmax_results = 2\n",
        )
        .unwrap();
        config.config_path = tmp.path().join("config.toml");
        config.data_dir = tmp.path().join("data");
        config.secrets.encrypt = true;
        config.save().await.unwrap();
        let saved: Config =
            toml::from_str(&std::fs::read_to_string(&config.config_path).unwrap()).unwrap();
        assert!(SecretStore::is_encrypted(
            saved.web_search.deepseek_api_key.as_deref().unwrap()
        ));

        let tool = WebSearchTool::from_config(&config);
        let server = MockServer::start().await;
        let query = "\"async Rust\" site:example.com";
        Mock::given(method("POST"))
            .and(path("/v1/tools/search"))
            .and(header("authorization", "Bearer fixture-key"))
            .and(header("content-type", "application/json"))
            .and(body_json(json!({"query": query, "count": 2})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                {"title": "First", "url": "https://example.com/one", "snippet": "First description", "summary": "Unused long summary"},
                {"title": "Second", "url": "https://example.com/two", "snippet": "Second description"},
                {"title": "Third", "url": "https://example.com/three", "snippet": "Outside the result limit"}
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        let result = tool
            .execute_with_deepseek_origin(json!({"query": query}), &server.uri())
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(
            result.output.as_str(),
            format!(
                "Search results for: {query} (via DeepSeek)\n1. First\n   https://example.com/one\n   First description\n2. Second\n   https://example.com/two\n   Second description"
            )
        );

        std::fs::write(
            &config.config_path,
            "[web_search]\ndeepseek_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(
            tool.resolve_deepseek_api_key().await.unwrap(),
            "rotated-key"
        );
        std::fs::write(&config.config_path, "[web_search]\n").unwrap();
        assert!(tool.resolve_deepseek_api_key().await.is_err());
    }

    #[tokio::test]
    async fn deepseek_checks_unicode_query_bounds_and_uses_tool_count_limits() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy_guard = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let mut config = Config::default();
        config.web_search.search_provider = "  DeepSeek  ".into();
        config.web_search.deepseek_api_key = Some("override-key".into());
        config
            .env_overridden_paths
            .insert("web_search.deepseek_api_key".into());
        let server = MockServer::start().await;
        let query = "界".repeat(128);
        for (configured_count, expected_count) in [(0, 1), (50, 10)] {
            config.web_search.max_results = configured_count;
            let tool = WebSearchTool::from_config(&config);
            Mock::given(method("POST"))
                .and(path("/v1/tools/search"))
                .and(header("authorization", "Bearer override-key"))
                .and(body_json(json!({"query": query, "count": expected_count})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
                .expect(1)
                .mount(&server)
                .await;
            let result = tool
                .execute_with_deepseek_origin(json!({"query": format!(" {query} ")}), &server.uri())
                .await
                .unwrap();
            assert_eq!(result.output.as_str(), no_results_message(&query));
        }

        let tool = WebSearchTool::from_config(&config);
        let too_long = tool
            .execute_with_deepseek_origin(json!({"query": format!("{query}界")}), &server.uri())
            .await
            .unwrap_err();
        assert!(too_long.to_string().contains("128"));
        assert!(
            tool.execute_with_deepseek_origin(json!({"query": " \u{3000}\t"}), &server.uri())
                .await
                .unwrap_err()
                .to_string()
                .contains("cannot be empty")
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn deepseek_rejects_blank_override_and_redacts_malformed_credentials() {
        let _proxy_guard = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let server = wiremock::MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.web_search.search_provider = "deepseek".into();
        config.config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config.config_path,
            "[web_search]\ndeepseek_api_key = \"stored-key\"\n",
        )
        .unwrap();
        config
            .env_overridden_paths
            .insert("web_search.deepseek_api_key".into());
        let error = WebSearchTool::from_config(&config)
            .execute_with_deepseek_origin(json!({"query": "rust"}), &server.uri())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            get_required_tool_string("tool-web-search-tool-error-deepseek-key-missing")
        );

        config.env_overridden_paths.clear();
        let tool = WebSearchTool::from_config(&config);
        for (contents, message) in [
            (
                "[web_search]\ndeepseek_api_key = \"private-marker\n",
                "tool-web-search-tool-error-deepseek-config-parse",
            ),
            (
                "[web_search]\ndeepseek_api_key = \"op://private-marker\"\n",
                "tool-web-search-tool-error-deepseek-key-resolve",
            ),
        ] {
            std::fs::write(&config.config_path, contents).unwrap();
            let error = tool
                .execute_with_deepseek_origin(json!({"query": "rust"}), &server.uri())
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), get_required_tool_string(message));
            assert!(!format!("{error:#}").contains("private-marker"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn deepseek_reports_http_and_body_failures_without_echoing_the_response() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy_guard = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let mut config = Config::default();
        config.web_search.search_provider = "deepseek".into();
        config.web_search.deepseek_api_key = Some("fixture-key".into());
        config
            .env_overridden_paths
            .insert("web_search.deepseek_api_key".into());
        let tool = WebSearchTool::from_config(&config);
        let server = MockServer::start().await;
        for (response, expected_error) in [
            (
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/redirected", server.uri())),
                "http=307",
            ),
            (
                ResponseTemplate::new(401).set_body_string("fixture-key"),
                "http=401",
            ),
            (
                ResponseTemplate::new(200).set_body_string("fixture-key"),
                "transport=decode",
            ),
            (
                ResponseTemplate::new(200)
                    .set_body_bytes(vec![b'x'; DEEPSEEK_RESPONSE_LIMIT_BYTES + 1]),
                "transport=oversized",
            ),
        ] {
            server.reset().await;
            Mock::given(method("POST"))
                .and(path("/v1/tools/search"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let error = tool
                .execute_with_deepseek_origin(json!({"query": "rust"}), &server.uri())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
            assert!(!format!("{error:#}").contains("fixture-key"));
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[test]
    fn test_tool_name() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        assert_eq!(tool.name(), "web_search_tool");
    }

    #[test]
    fn test_tool_description() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        assert!(tool.description().contains("Search the web"));
    }

    #[test]
    fn test_parameters_schema() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let schema = tool.parameters_schema();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["query"].is_object());
    }

    #[test]
    fn test_strip_tags() {
        let html = "<b>Hello</b> <i>World</i>";
        assert_eq!(strip_tags(html), "Hello World");
    }

    #[test]
    fn test_parse_duckduckgo_results_empty() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let result = tool
            .parse_duckduckgo_results("<html>No results here</html>", "test")
            .unwrap();
        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_parse_duckduckgo_results_with_data() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let html = r#"
            <a class="result__a" href="https://example.com">Example Title</a>
            <a class="result__snippet">This is a description</a>
        "#;
        let result = tool.parse_duckduckgo_results(html, "test").unwrap();
        assert!(result.contains("Example Title"));
        assert!(result.contains("https://example.com"));
    }

    #[test]
    fn test_parse_duckduckgo_results_decodes_redirect_url() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let html = r#"
            <a class="result__a" href="https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fpath%3Fa%3D1&amp;rut=test">Example Title</a>
            <a class="result__snippet">This is a description</a>
        "#;
        let result = tool.parse_duckduckgo_results(html, "test").unwrap();
        assert!(result.contains("https://example.com/path?a=1"));
        assert!(!result.contains("rut=test"));
    }

    #[test]
    fn test_parse_duckduckgo_results_decodes_html_entities() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let html = r#"
            <a class="result__a" href="https://example.com">Tom &amp; Jerry&#x27;s <b>Guide</b></a>
            <a class="result__snippet">It&#x27;s a &quot;classic&quot; &lt;b&gt; tag</a>
        "#;
        let result = tool.parse_duckduckgo_results(html, "test").unwrap();
        assert!(result.contains("1. Tom & Jerry's Guide"), "{result}");
        assert!(result.contains("It's a \"classic\" <b> tag"), "{result}");
        assert!(!result.contains("&amp;"), "{result}");
    }

    #[test]
    fn test_duckduckgo_block_detection_reports_forbidden_status() {
        let message = duckduckgo_block_message(reqwest::StatusCode::FORBIDDEN, false, false)
            .expect("403 responses should be classified as a DuckDuckGo block");

        assert_eq!(message, DUCKDUCKGO_BLOCK_MESSAGE.as_str());
        assert!(message.contains("SearXNG"));
    }

    #[test]
    fn test_duckduckgo_block_detection_reports_verification_redirect() {
        let message = duckduckgo_block_message(reqwest::StatusCode::OK, true, false)
            .expect("verification redirects should be classified as a DuckDuckGo block");

        assert_eq!(message, DUCKDUCKGO_BLOCK_MESSAGE.as_str());
        assert!(message.contains("SearXNG"));
    }

    #[test]
    fn test_duckduckgo_block_detection_reports_verification_form_in_html() {
        let message = duckduckgo_block_message(reqwest::StatusCode::OK, false, true)
            .expect("verification form HTML should be classified as a DuckDuckGo block");

        assert_eq!(message, DUCKDUCKGO_BLOCK_MESSAGE.as_str());
        assert!(message.contains("SearXNG"));
    }

    #[test]
    fn test_duckduckgo_block_detection_ignores_normal_empty_results() {
        let message = duckduckgo_block_message(reqwest::StatusCode::OK, false, false);

        assert!(message.is_none());
    }

    #[test]
    fn test_duckduckgo_block_detection_is_case_insensitive_without_allocating_html() {
        assert!(contains_ascii_case_insensitive(
            r#"<form action="/WR.DO?u=https%3A%2F%2Fhtml.duckduckgo.com%2Fhtml%2F"></form>"#,
            "/wr.do?"
        ));
    }

    #[test]
    fn http_search_failure_classifies_legal_block_as_blocked() {
        // 451 (legal block) is the one status RFC 9110 ties to a refusal reason,
        // so it is the one status classified as `Blocked`. It must surface
        // search_status=blocked and the "different provider" hint. (403 and other
        // 4xx fall through to client_error — see that case.)
        let err = http_search_failure("brave", reqwest::StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        let msg = format!("{err}");
        assert!(
            msg.contains("search_status=blocked"),
            "451 must tag search_status=blocked, got: {msg}"
        );
        assert!(msg.contains("http=451"));
        assert!(
            msg.contains("different provider"),
            "blocked status must suggest switching providers, got: {msg}"
        );
    }

    #[tokio::test]
    async fn transport_search_failure_redacts_query_bearing_url() {
        let query = "private 多字节 query";
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("test should reserve a task-owned loopback port");
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
            .expect("test client should build without proxy discovery");
        let error = client
            .get(format!("http://{address}/search?q={query}"))
            .send()
            .await
            .expect_err("closed local port should produce a deterministic transport error");

        assert!(error.is_connect());
        assert!(
            !error.is_timeout(),
            "the task-owned closed port must refuse: {error}"
        );
        let message = transport_search_failure("duckduckgo", "request", &error).to_string();
        assert!(message.contains("duckduckgo search failed"));
        assert!(message.contains("transport=connect"));
        assert!(!message.contains(query));
        assert!(!message.contains("%E5%A4%9A"));
        assert!(!message.contains("http://"));
    }

    #[test]
    fn http_search_failure_classifies_provider_side_failures_as_unavailable() {
        // 5xx outages and 408 timeout are provider-side or transient —
        // retrying or switching provider is the actionable remedy; each must
        // tag `search_status=unavailable` and surface the "different provider"
        // hint. 429 has its own hint, pinned below.
        for status in [
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
            reqwest::StatusCode::REQUEST_TIMEOUT,
        ] {
            let err = http_search_failure("searxng", status);
            let msg = format!("{err}");
            assert!(
                msg.contains("search_status=unavailable"),
                "{status} must classify as unavailable, got: {msg}"
            );
            assert!(
                msg.contains(&format!("http={}", status.as_u16())),
                "message must include the HTTP status code, got: {msg}"
            );
            assert!(
                msg.contains("different provider"),
                "unavailable status must suggest switching providers, got: {msg}"
            );
        }
    }

    /// A rate limit keeps the `unavailable` tag, but the hint must stop the
    /// model from retrying in the same turn and name what it can do instead.
    #[test]
    fn http_search_failure_tells_the_model_not_to_retry_a_rate_limit() {
        let msg =
            http_search_failure("keenable", reqwest::StatusCode::TOO_MANY_REQUESTS).to_string();
        assert!(msg.contains("search_status=unavailable"), "{msg}");
        assert!(msg.contains("http=429"), "{msg}");
        assert!(msg.ends_with(RATE_LIMITED_HINT.as_str()), "{msg}");
        assert!(msg.contains("Do not retry"), "{msg}");
        assert!(msg.contains("web_fetch"), "{msg}");
        assert!(!msg.contains("; retry,"), "{msg}");
    }

    #[test]
    fn http_search_failure_classifies_client_errors_as_client_error() {
        // 400/401/402/403/404/410 all fall through to client_error as a coarse
        // request/credential-side bucket — a status code alone doesn't prove the
        // cause, so the hint stays neutral and asks the agent to verify, not to
        // switch provider. DuckDuckGo's confirmed-block 403 is intercepted
        // upstream by duckduckgo_block_message.
        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::PAYMENT_REQUIRED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::GONE,
        ] {
            let err = http_search_failure("tavily", status);
            let msg = format!("{err}");
            assert!(
                msg.contains("search_status=client_error"),
                "{status} must classify as client_error, got: {msg}"
            );
            assert!(
                msg.contains(&format!("http={}", status.as_u16())),
                "message must include the HTTP status code, got: {msg}"
            );
            assert!(
                msg.contains("provider refused the request"),
                "client_error hint must stay neutral, got: {msg}"
            );
            assert!(
                !msg.contains("different provider"),
                "client_error must NOT suggest switching providers, got: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn test_duckduckgo_request_reports_forbidden_status() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .and(query_param("q", "test"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let err = tool
            .search_duckduckgo_at(DuckDuckGo, &format!("{}/html/", server.uri()), "test")
            .await
            .expect_err("403 should be reported as a DuckDuckGo block");

        assert!(err.to_string().contains(DUCKDUCKGO_BLOCK_MESSAGE.as_str()));
        assert!(err.to_string().contains("SearXNG"));
    }

    #[tokio::test]
    async fn test_duckduckgo_request_reports_non_block_failure_with_status_tag() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .and(query_param("q", "test"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let err = tool
            .search_duckduckgo_at(DuckDuckGo, &format!("{}/html/", server.uri()), "test")
            .await
            .expect_err("500 should be reported as a non-block HTTP failure");

        let msg = err.to_string();
        assert!(
            msg.contains("search_status=unavailable"),
            "non-block DDG failure must carry the search_status tag, got: {msg}"
        );
        assert!(
            msg.contains("http=500"),
            "non-block DDG failure must carry the HTTP status code, got: {msg}"
        );
    }

    #[tokio::test]
    async fn test_duckduckgo_request_reports_verification_redirect_url() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .and(query_param("q", "test"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/wr.do?u=blocked", server.uri())),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wr.do"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html></html>"))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let err = tool
            .search_duckduckgo_at(DuckDuckGo, &format!("{}/html/", server.uri()), "test")
            .await
            .expect_err("verification redirects should be reported as a DuckDuckGo block");

        assert!(err.to_string().contains(DUCKDUCKGO_BLOCK_MESSAGE.as_str()));
        assert!(err.to_string().contains("SearXNG"));
    }

    #[tokio::test]
    async fn test_duckduckgo_request_reports_verification_form_html() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .and(query_param("q", "test"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<form action="/wr.do?u=https%3A%2F%2Fhtml.duckduckgo.com%2Fhtml%2F"></form>"#,
            ))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let err = tool
            .search_duckduckgo_at(DuckDuckGo, &format!("{}/html/", server.uri()), "test")
            .await
            .expect_err("verification HTML should be reported as a DuckDuckGo block");

        assert!(err.to_string().contains(DUCKDUCKGO_BLOCK_MESSAGE.as_str()));
        assert!(err.to_string().contains("SearXNG"));
    }

    #[tokio::test]
    async fn test_duckduckgo_request_reports_anomaly_modal_block() {
        // DuckDuckGo's anti-bot page now ships an
        // `anomaly-modal` interstitial (HTTP 200/202, no `/wr.do?` redirect,
        // no verification form), and the old detector slid past it,
        // returning a misleading "No results found" message to the agent.
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .and(query_param("q", "test"))
            .respond_with(ResponseTemplate::new(202).set_body_string(
                r#"<html><body><div class="anomaly-modal__title">Unusual Traffic Detected</div></body></html>"#,
            ))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let err = tool
            .search_duckduckgo_at(DuckDuckGo, &format!("{}/html/", server.uri()), "test")
            .await
            .expect_err("anomaly-modal page should be reported as a DuckDuckGo block");

        assert!(err.to_string().contains(DUCKDUCKGO_BLOCK_MESSAGE.as_str()));
        assert!(err.to_string().contains("SearXNG"));
    }

    #[tokio::test]
    async fn test_duckduckgo_request_preserves_normal_empty_results() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .and(query_param("q", "test"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("<html>No results here</html>"),
            )
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let result = tool
            .search_duckduckgo_at(DuckDuckGo, &format!("{}/html/", server.uri()), "test")
            .await
            .expect("normal empty result HTML should still parse");

        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_constructor_clamps_web_search_limits() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 0, 0);
        let html = r#"
            <a class="result__a" href="https://example.com">Example Title</a>
            <a class="result__snippet">This is a description</a>
        "#;
        let result = tool.parse_duckduckgo_results(html, "test").unwrap();
        assert!(result.contains("Example Title"));
    }

    #[tokio::test]
    async fn test_execute_missing_query() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_execute_empty_query() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let result = tool.execute(json!({"query": ""})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_execute_brave_without_api_key() {
        let tool = WebSearchTool::new("brave".to_string(), None, None, 5, 15);
        let result = tool.execute(json!({"query": "test"})).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("API key"));
    }

    #[test]
    fn test_resolve_brave_api_key_uses_boot_key() {
        let tool = WebSearchTool::new(
            "brave".to_string(),
            Some("sk-plaintext-key".to_string()),
            None,
            5,
            15,
        );
        let key = tool.resolve_brave_api_key().unwrap();
        assert_eq!(key, "sk-plaintext-key");
    }

    #[test]
    fn test_resolve_brave_api_key_reloads_from_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nbrave_api_key = \"fresh-key-from-disk\"\n",
        )
        .unwrap();

        // No boot key -- forces reload from config
        let tool = WebSearchTool::new_with_config(
            "brave".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let key = tool.resolve_brave_api_key().unwrap();
        assert_eq!(key, "fresh-key-from-disk");
    }

    #[test]
    fn test_resolve_brave_api_key_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("brave-secret-key").unwrap();

        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nbrave_api_key = \"{}\"\n", encrypted),
        )
        .unwrap();

        // Boot key is the encrypted blob -- should trigger reload + decrypt
        let tool = WebSearchTool::new_with_config(
            "brave".to_string(),
            Some(encrypted),
            None,
            None,
            None,
            5,
            15,
            config_path,
            true,
        );
        let key = tool.resolve_brave_api_key().unwrap();
        assert_eq!(key, "brave-secret-key");
    }

    #[tokio::test]
    async fn test_execute_searxng_without_instance_url() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();

        let tool = WebSearchTool::new_with_config(
            "searxng".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let result = tool.execute(json!({"query": "test"})).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains(SEARXNG_NOT_CONFIGURED_MESSAGE.as_str())
        );
    }

    #[test]
    fn test_parse_tavily_results_empty() {
        let tool = WebSearchTool::new("tavily".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"results": []});
        let result = tool.parse_tavily_results(&json, "test").unwrap();
        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_parse_tavily_results_with_data() {
        let tool = WebSearchTool::new("tavily".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "query": "test",
            "results": [
                {
                    "title": "Tavily Example",
                    "url": "https://example.com",
                    "content": "Pre-cleaned summary content from Tavily",
                    "score": 0.91
                },
                {
                    "title": "Another Result",
                    "url": "https://example.org",
                    "content": "Second result body"
                }
            ]
        });
        let result = tool.parse_tavily_results(&json, "test").unwrap();
        assert!(result.contains("Tavily Example"));
        assert!(result.contains("https://example.com"));
        assert!(result.contains("Pre-cleaned summary content from Tavily"));
        assert!(result.contains("via Tavily"));
    }

    #[test]
    fn test_parse_tavily_results_invalid_response() {
        let tool = WebSearchTool::new("tavily".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"error": "bad api key"});
        let result = tool.parse_tavily_results(&json, "test");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid Tavily API response")
        );
    }

    #[tokio::test]
    async fn test_execute_tavily_without_api_key() {
        // No boot key + no config field → resolve_tavily_api_key must error
        // before any network call is attempted.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();

        let tool = WebSearchTool::new_with_config(
            "tavily".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let result = tool.execute(json!({"query": "test"})).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Tavily API key not configured")
        );
    }

    #[test]
    fn test_resolve_tavily_api_key_uses_boot_key() {
        let tool = WebSearchTool::new_with_config(
            "tavily".to_string(),
            None,
            Some("tvly-boot-key".to_string()),
            None,
            None,
            5,
            15,
            PathBuf::new(),
            false,
        );
        let key = tool.resolve_tavily_api_key().unwrap();
        assert_eq!(key, "tvly-boot-key");
    }

    #[test]
    fn test_resolve_tavily_api_key_reloads_from_config() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\ntavily_api_key = \"tvly-fresh-from-disk\"\n",
        )
        .unwrap();

        // No boot key — forces reload from config
        let tool = WebSearchTool::new_with_config(
            "tavily".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let key = tool.resolve_tavily_api_key().unwrap();
        assert_eq!(key, "tvly-fresh-from-disk");
    }

    #[test]
    fn test_resolve_tavily_api_key_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("tvly-secret-key").unwrap();

        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\ntavily_api_key = \"{}\"\n", encrypted),
        )
        .unwrap();

        // Boot key is the encrypted blob -- should trigger reload + decrypt
        let tool = WebSearchTool::new_with_config(
            "tavily".to_string(),
            None,
            None,
            Some(encrypted),
            None,
            5,
            15,
            config_path,
            true,
        );
        let key = tool.resolve_tavily_api_key().unwrap();
        assert_eq!(key, "tvly-secret-key");
    }

    #[tokio::test]
    async fn test_tavily_request_uses_bearer_auth_header_not_body_field() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("authorization", "Bearer tvly-test-key"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": "what is rust",
                "results": []
            })))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new_with_config(
            "tavily".to_string(),
            None,
            Some("tvly-test-key".to_string()),
            None,
            None,
            5,
            15,
            PathBuf::new(),
            false,
        );

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let result = tool
            .search_tavily_with_client(&client, &format!("{}/search", server.uri()), "what is rust")
            .await
            .expect("request should succeed against the mock");
        assert!(
            result.contains("No results found"),
            "parser should report empty results: {result}"
        );

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(recorded.len(), 1, "expected exactly one POST /search");

        let body: serde_json::Value =
            serde_json::from_slice(&recorded[0].body).expect("body should be JSON");

        // Auth must NOT leak into the body — bearer header is the only auth channel.
        assert!(
            body.get("api_key").is_none(),
            "api_key must not appear in the request body; got: {body}"
        );

        // The documented body fields must still be present so the search
        // contract continues to match the upstream API spec.
        assert_eq!(body["query"], "what is rust");
        assert_eq!(body["search_depth"], "basic");
        assert_eq!(body["max_results"], 5);
        assert_eq!(body["include_answer"], false);
        assert_eq!(body["include_raw_content"], false);
    }

    #[test]
    fn test_parse_searxng_results_empty() {
        let tool = WebSearchTool::new("searxng".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"results": []});
        let result = tool.parse_searxng_results(&json, "test").unwrap();
        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_parse_searxng_results_with_data() {
        let tool = WebSearchTool::new("searxng".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "results": [
                {
                    "title": "SearXNG Example",
                    "url": "https://example.com",
                    "content": "A privacy-respecting metasearch engine"
                },
                {
                    "title": "Another Result",
                    "url": "https://example.org",
                    "content": "More information here"
                }
            ]
        });
        let result = tool.parse_searxng_results(&json, "test").unwrap();
        assert!(result.contains("SearXNG Example"));
        assert!(result.contains("https://example.com"));
        assert!(result.contains("A privacy-respecting metasearch engine"));
        assert!(result.contains("via SearXNG"));
    }

    #[test]
    fn test_parse_searxng_results_invalid_response() {
        let tool = WebSearchTool::new("searxng".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"error": "bad request"});
        let result = tool.parse_searxng_results(&json, "test");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid SearXNG API response")
        );
    }

    #[tokio::test]
    async fn duckduckgo_refuses_an_oversized_result_page() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("x".repeat(SEARCH_RESPONSE_LIMIT_BYTES + 1)),
            )
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let message = tool
            .search_duckduckgo_at(
                DuckDuckGo,
                &format!("{}/html/", server.uri()),
                "private query",
            )
            .await
            .expect_err("a page past the limit should be refused")
            .to_string();

        assert!(message.contains("duckduckgo search failed"), "{message}");
        assert!(message.contains("transport=oversized"), "{message}");
        assert!(!message.contains("private"), "{message}");
    }

    #[tokio::test]
    async fn searxng_decode_failure_names_neither_the_query_nor_the_body() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>body-fragment"))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new_with_config(
            "searxng".to_string(),
            None,
            None,
            None,
            Some(server.uri()),
            5,
            15,
            PathBuf::new(),
            false,
        );
        let message = tool
            .search_searxng("private query")
            .await
            .expect_err("a body that is not JSON should fail to decode")
            .to_string();

        assert!(message.contains("searxng search failed"), "{message}");
        assert!(message.contains("transport=decode"), "{message}");
        assert!(!message.contains("private"), "{message}");
        assert!(!message.contains("body-fragment"), "{message}");
        assert!(!message.contains("http://"), "{message}");
    }

    #[tokio::test]
    async fn tavily_refuses_an_oversized_response() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("x".repeat(SEARCH_RESPONSE_LIMIT_BYTES + 1)),
            )
            .mount(&server)
            .await;

        let tool = WebSearchTool::new_with_config(
            "tavily".to_string(),
            None,
            Some("tvly-test-key".to_string()),
            None,
            None,
            5,
            15,
            PathBuf::new(),
            false,
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let message = tool
            .search_tavily_with_client(&client, &format!("{}/search", server.uri()), "query")
            .await
            .expect_err("a response past the limit should be refused")
            .to_string();

        assert!(message.contains("tavily search failed"), "{message}");
        assert!(message.contains("transport=oversized"), "{message}");
    }

    #[tokio::test]
    async fn tavily_transport_failure_is_tagged_not_raw() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("test should reserve a task-owned loopback port");
        let address = listener.local_addr().unwrap();
        drop(listener);

        let tool = WebSearchTool::new_with_config(
            "tavily".to_string(),
            None,
            Some("tvly-test-key".to_string()),
            None,
            None,
            5,
            15,
            PathBuf::new(),
            false,
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
            .expect("client builder should succeed without a proxy");
        let message = tool
            .search_tavily_with_client(&client, &format!("http://{address}/search"), "query")
            .await
            .expect_err("a closed port should fail to connect")
            .to_string();

        assert!(message.contains("tavily search failed"), "{message}");
        assert!(message.contains("transport=connect"), "{message}");
        assert!(!message.contains("http://"), "{message}");
    }

    #[tokio::test]
    async fn bocha_decode_failure_does_not_echo_the_body() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/web-search"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{\"code\": body-fragment"))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nbocha_api_key = \"bocha-test-key\"\n",
        )
        .unwrap();
        let tool = bocha_tool(config_path, false);
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let message = tool
            .search_bocha_with_client(&client, &format!("{}/v1/web-search", server.uri()), "query")
            .await
            .expect_err("a body that is not JSON should fail to decode")
            .to_string();

        assert!(message.contains("bocha search failed"), "{message}");
        assert!(message.contains("transport=decode"), "{message}");
        assert!(!message.contains("body-fragment"), "{message}");
    }

    #[test]
    fn test_resolve_searxng_instance_url_from_boot() {
        let tool = WebSearchTool::new_with_config(
            "searxng".into(),
            None,
            None,
            None,
            Some("https://searx.example.com".into()),
            5,
            15,
            PathBuf::new(),
            false,
        );
        let url = tool.resolve_searxng_instance_url().unwrap();
        assert_eq!(url, "https://searx.example.com");
    }

    #[test]
    fn test_resolve_searxng_instance_url_reloads_from_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nsearxng_instance_url = \"https://search.local\"\n",
        )
        .unwrap();

        let tool = WebSearchTool::new_with_config(
            "searxng".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let url = tool.resolve_searxng_instance_url().unwrap();
        assert_eq!(url, "https://search.local");
    }

    #[test]
    fn test_resolve_brave_api_key_picks_up_runtime_update() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");

        // Start with no key in config
        std::fs::write(&config_path, "[web_search]\n").unwrap();

        let tool = WebSearchTool::new_with_config(
            "brave".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path.clone(),
            false,
        );

        // Key not configured yet -- should fail
        assert!(tool.resolve_brave_api_key().is_err());

        // Simulate runtime config update (e.g. via web_search_config set)
        std::fs::write(
            &config_path,
            "[web_search]\nbrave_api_key = \"runtime-updated-key\"\n",
        )
        .unwrap();

        // Now should succeed with the updated key
        let key = tool.resolve_brave_api_key().unwrap();
        assert_eq!(key, "runtime-updated-key");
    }

    #[test]
    fn test_resolve_jina_api_key_uses_boot_key() {
        let tool = WebSearchTool::new_with_config(
            "jina".to_string(),
            None,
            None,
            Some("jina-boot-key".to_string()),
            None,
            5,
            15,
            PathBuf::new(),
            false,
        );
        let key = tool.resolve_jina_api_key().unwrap();
        assert_eq!(key, "jina-boot-key");
    }

    #[test]
    fn test_resolve_jina_api_key_reloads_from_config() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\njina_api_key = \"jina-fresh-from-disk\"\n",
        )
        .unwrap();

        // No boot key — forces reload from config
        let tool = WebSearchTool::new_with_config(
            "jina".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let key = tool.resolve_jina_api_key().unwrap();
        assert_eq!(key, "jina-fresh-from-disk");
    }

    #[test]
    fn test_parse_jina_results_empty() {
        let tool = WebSearchTool::new("jina".to_string(), None, None, 5, 15);
        // Jina API returns {"code": 200, "status": 20000, "data": [...]}
        let json = serde_json::json!({"data": []});
        let result = tool.parse_jina_results(&json, "test").unwrap();
        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_parse_jina_results_with_data() {
        let tool = WebSearchTool::new("jina".to_string(), None, None, 5, 15);
        // Jina API returns {"code": 200, "status": 20000, "data": [...]}
        let json = serde_json::json!({
            "data": [
                {
                    "title": "Jina AI",
                    "url": "https://jina.ai/",
                    "content": "Best-in-class embeddings, rerankers, web reader, deepsearch"
                },
                {
                    "title": "Jina AI on GitHub",
                    "url": "https://github.com/jina-ai",
                    "description": "Open-source AI infrastructure"
                }
            ]
        });
        let result = tool.parse_jina_results(&json, "test").unwrap();
        assert!(result.contains("Jina AI"));
        assert!(result.contains("https://jina.ai/"));
        assert!(result.contains("via Jina AI"));
        // content field should be read when available
        assert!(result.contains("Best-in-class embeddings"));
    }

    #[test]
    fn test_parse_jina_results_falls_back_to_description() {
        let tool = WebSearchTool::new("jina".to_string(), None, None, 5, 15);
        // When content is absent, fall back to description
        let json = serde_json::json!({
            "data": [
                {
                    "title": "Test",
                    "url": "https://example.com",
                    "description": "Fallback description"
                }
            ]
        });
        let result = tool.parse_jina_results(&json, "test").unwrap();
        assert!(result.contains("Fallback description"));
    }

    #[test]
    fn test_parse_jina_results_invalid_response() {
        let tool = WebSearchTool::new("jina".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"error": "bad api key"});
        let result = tool.parse_jina_results(&json, "test");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid Jina AI API response")
        );
    }

    #[tokio::test]
    async fn test_execute_jina_without_api_key() {
        // No boot key + no config field → resolve_jina_api_key must error
        // before any network call is attempted.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();

        let tool = WebSearchTool::new_with_config(
            "jina".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let result = tool.execute(json!({"query": "test"})).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Jina AI API key not configured")
        );
    }

    /// Build a Bocha-routed tool over `config_path`. There is no boot-time
    /// Bocha key parameter by design — the key always comes from config.
    fn bocha_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "bocha".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            secrets_encrypt,
        )
    }

    #[tokio::test]
    async fn test_execute_bocha_without_api_key() {
        // No config field → resolve_bocha_api_key must error before any
        // network call is attempted.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();

        let tool = bocha_tool(config_path, false);
        let result = tool.execute(json!({"query": "test"})).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Bocha AI API key not configured")
        );
    }

    #[test]
    fn test_resolve_bocha_api_key_reads_from_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nbocha_api_key = \"fresh-bocha-from-disk\"\n",
        )
        .unwrap();

        let tool = bocha_tool(config_path, false);
        let key = tool.resolve_bocha_api_key().unwrap();
        assert_eq!(key, "fresh-bocha-from-disk");
    }

    #[test]
    fn test_resolve_bocha_api_key_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("bocha-secret-key").unwrap();

        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nbocha_api_key = \"{}\"\n", encrypted),
        )
        .unwrap();

        let tool = bocha_tool(config_path, true);
        let key = tool.resolve_bocha_api_key().unwrap();
        assert_eq!(key, "bocha-secret-key");
    }

    #[test]
    fn test_resolve_bocha_api_key_tracks_rotation_and_removal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nbocha_api_key = \"initial-key\"\n",
        )
        .unwrap();

        let tool = bocha_tool(config_path.clone(), false);
        assert_eq!(tool.resolve_bocha_api_key().unwrap(), "initial-key");

        // Operator rotates the key on disk — same tool instance must pick
        // up the new value.
        std::fs::write(
            &config_path,
            "[web_search]\nbocha_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_bocha_api_key().unwrap(), "rotated-key");

        // Operator removes the key — the tool must fail instead of serving
        // any previously observed value.
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let result = tool.resolve_bocha_api_key();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Bocha AI API key not configured")
        );
    }

    #[test]
    fn test_parse_bocha_results_empty() {
        let tool = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "code": 200,
            "msg": null,
            "data": {"webPages": {"value": []}}
        });
        let result = tool.parse_bocha_results(&json, "test").unwrap();
        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_parse_bocha_results_with_data() {
        let tool = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "code": 200,
            "msg": null,
            "data": {
                "webPages": {
                    "totalEstimatedMatches": 42,
                    "value": [
                        {
                            "name": "Bocha Example Title",
                            "url": "https://example.com/a",
                            "snippet": "raw snippet body",
                            "summary": "AI summary of the page",
                            "siteName": "Example Site",
                            "datePublished": "2025-01-15"
                        },
                        {
                            "name": "Second Result",
                            "url": "https://example.org/b",
                            "snippet": "second snippet only",
                            "siteName": "Org Site"
                        }
                    ]
                }
            }
        });
        let result = tool.parse_bocha_results(&json, "test").unwrap();
        assert!(result.contains("via Bocha"));
        assert!(result.contains("Bocha Example Title"));
        assert!(result.contains("https://example.com/a"));
        // AI summary preferred over the raw snippet when both are present.
        assert!(result.contains("AI summary of the page"));
        assert!(!result.contains("raw snippet body"));
        // Attribution line combines siteName and date.
        assert!(result.contains("Example Site · 2025-01-15"));
        // Snippet fallback when summary is absent.
        assert!(result.contains("second snippet only"));
    }

    #[test]
    fn test_parse_bocha_results_surfaces_business_error() {
        // Bocha reports business-logic failures as HTTP 200 with a non-200
        // `code` in the body — the parser must surface them instead of
        // returning a misleading "No results found".
        let tool = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "code": 403,
            "msg": "Insufficient balance",
            "data": null
        });
        let result = tool.parse_bocha_results(&json, "test");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("code 403"));
        assert!(err.contains("Insufficient balance"));
    }

    #[test]
    fn test_parse_bocha_results_invalid_response() {
        let tool = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"unexpected": "shape"});
        let result = tool.parse_bocha_results(&json, "test");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid Bocha AI API response")
        );
    }

    #[tokio::test]
    async fn test_bocha_request_uses_bearer_auth_and_documented_body() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/web-search"))
            .and(header("authorization", "Bearer bocha-test-key"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 200,
                "msg": null,
                "data": {"webPages": {"value": []}}
            })))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nbocha_api_key = \"bocha-test-key\"\n",
        )
        .unwrap();
        let tool = bocha_tool(config_path, false);

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let result = tool
            .search_bocha_with_client(
                &client,
                &format!("{}/v1/web-search", server.uri()),
                "什么是 Rust",
            )
            .await
            .expect("request should succeed against the mock");
        assert!(
            result.contains("No results found"),
            "parser should report empty results: {result}"
        );

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(
            recorded.len(),
            1,
            "expected exactly one POST /v1/web-search"
        );

        let body: serde_json::Value =
            serde_json::from_slice(&recorded[0].body).expect("body should be JSON");

        // Auth must NOT leak into the body — bearer header is the only auth channel.
        assert!(body.get("api_key").is_none());
        assert!(body.get("apiKey").is_none());
        assert!(body.get("token").is_none());

        assert_eq!(body["query"], "什么是 Rust");
        assert_eq!(body["count"], 5);
        assert_eq!(body["summary"], true);
        assert_eq!(body["freshness"], "noLimit");
    }

    fn anysearch_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "anysearch".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            secrets_encrypt,
        )
    }

    #[test]
    fn test_resolve_anysearch_api_key_supports_anonymous_rotation_and_encryption() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = anysearch_tool(config_path.clone(), true);
        assert_eq!(tool.resolve_anysearch_api_key().unwrap(), None);

        std::fs::write(
            &config_path,
            "[web_search]\nanysearch_api_key = \"plain-key\"\n",
        )
        .unwrap();
        assert_eq!(
            tool.resolve_anysearch_api_key().unwrap().as_deref(),
            Some("plain-key")
        );

        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("rotated-secret").unwrap();
        std::fs::write(
            &config_path,
            format!("[web_search]\nanysearch_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        assert_eq!(
            tool.resolve_anysearch_api_key().unwrap().as_deref(),
            Some("rotated-secret")
        );
    }

    #[test]
    fn test_resolve_anysearch_api_key_uses_environment_override_without_disk_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = WebSearchTool::new_with_config_and_anysearch_override(
            "anysearch".to_string(),
            None,
            None,
            None,
            Some(Some("environment-only-key".to_string())),
            None,
            5,
            15,
            config_path,
            true,
        );

        assert_eq!(
            tool.resolve_anysearch_api_key().unwrap().as_deref(),
            Some("environment-only-key")
        );
    }

    #[test]
    fn test_resolve_anysearch_api_key_blank_environment_override_forces_anonymous_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nanysearch_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let tool = WebSearchTool::new_with_config_and_anysearch_override(
            "anysearch".to_string(),
            None,
            None,
            None,
            Some(None),
            None,
            5,
            15,
            config_path,
            true,
        );

        assert_eq!(tool.resolve_anysearch_api_key().unwrap(), None);
    }

    /// A credential written without quotes: valid-looking to an operator
    /// mid-rotation, invalid TOML to the parser, and the exact case where the
    /// parser's own rendering would quote the credential back.
    const MALFORMED_SERPLY_KEY_LINE: &str =
        "[web_search]\nserply_api_key = sk-live-serply-DO-NOT-LEAK-9f3a2b\n";
    const MALFORMED_SERPLY_SECRET: &str = "sk-live-serply-DO-NOT-LEAK-9f3a2b";

    #[test]
    fn test_serply_toml_parse_error_display_would_leak_the_credential_line() {
        // Guards the tests below: if a toml upgrade ever stops quoting the
        // offending line, this fails and tells us the fixture no longer
        // reproduces the disclosure the fix exists to prevent.
        let error = toml::from_str::<zeroclaw_config::schema::Config>(MALFORMED_SERPLY_KEY_LINE)
            .unwrap_err();
        assert!(
            error.to_string().contains(MALFORMED_SERPLY_SECRET),
            "fixture no longer reproduces the raw-line disclosure: {error}"
        );
    }

    #[test]
    fn test_serply_config_parse_error_is_not_model_visible_credential() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, MALFORMED_SERPLY_KEY_LINE).unwrap();
        let tool = serply_tool(config_path.clone(), false);

        let err = tool.resolve_serply_api_key().unwrap_err();
        // `execute` hands this string to the model verbatim, so check the
        // rendering the runtime uses as well as the bare message.
        for rendered in [format!("{err}"), format!("{err:#}"), format!("{err:?}")] {
            assert!(
                !rendered.contains(MALFORMED_SERPLY_SECRET),
                "model-visible error leaked the credential: {rendered}"
            );
        }
        let message = err.to_string();
        assert!(message.contains("invalid TOML"), "{message}");
        assert!(message.contains("at line 2"), "{message}");
    }

    #[test]
    fn test_serply_config_parse_failure_log_attrs_carry_no_source_text() {
        let failure = SerplyConfigParseFailure::new(
            MALFORMED_SERPLY_KEY_LINE,
            &toml::from_str::<zeroclaw_config::schema::Config>(MALFORMED_SERPLY_KEY_LINE)
                .unwrap_err(),
        );
        let path = Path::new("/tmp/zeroclaw/config.toml");
        let attrs = failure.log_attrs(path);

        // This is the value handed to `record!`, so it is exactly what the
        // writer persists for this event.
        let serialized = attrs.to_string();
        assert!(
            !serialized.contains(MALFORMED_SERPLY_SECRET),
            "persisted log attributes leaked the credential: {serialized}"
        );
        assert_eq!(attrs["error_code"], "config_toml_parse_failed");
        assert_eq!(attrs["error_line"], 2);
        assert_eq!(attrs["search_provider"], "serply");
        assert_eq!(attrs["path"], "/tmp/zeroclaw/config.toml");
    }

    #[test]
    fn test_serply_config_parse_failure_without_span_omits_the_line() {
        // A parse failure the parser cannot place still has to produce a
        // usable message rather than an empty or misleading location.
        let failure = SerplyConfigParseFailure {
            code: SerplyConfigParseFailure::CODE,
            line: None,
        };
        let path = Path::new("/tmp/zeroclaw/config.toml");
        let message = failure.message(path);
        assert!(message.contains("invalid TOML."), "{message}");
        assert!(!message.contains("at line"), "{message}");
        assert_eq!(
            failure.log_attrs(path)["error_line"],
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn test_execute_serply_with_malformed_config_hides_the_credential() {
        // End to end through the tool surface the model actually calls.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, MALFORMED_SERPLY_KEY_LINE).unwrap();
        let tool = serply_tool(config_path, false);

        let err = tool.execute(json!({"query": "test"})).await.unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            !rendered.contains(MALFORMED_SERPLY_SECRET),
            "tool history leaked the credential: {rendered}"
        );
        assert!(rendered.contains("invalid TOML"), "{rendered}");
    }

    #[tokio::test]
    async fn test_anysearch_malformed_config_error_never_discloses_source() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let secret = "secret-that-must-not-escape";
        let contents = format!("[web_search]\nanysearch_api_key = {secret}\n");
        std::fs::write(&config_path, &contents).unwrap();
        let tool = anysearch_tool(config_path.clone(), false);

        let parse_error = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("unquoted credential must be rejected");
        let line = anysearch_config_parse_line(&contents, &parse_error);
        assert_eq!(line, Some(2));
        assert_eq!(
            anysearch_config_parse_attrs(&config_path, line),
            serde_json::json!({
                "path": config_path.display().to_string(),
                "search_provider": "anysearch",
                "error_code": ANYSEARCH_CONFIG_PARSE_ERROR,
                "line": 2,
            })
        );

        let error = tool.resolve_anysearch_api_key().unwrap_err();
        for rendering in [
            error.to_string(),
            format!("{error:#}"),
            format!("{error:?}"),
        ] {
            assert!(rendering.contains(ANYSEARCH_CONFIG_PARSE_ERROR));
            assert!(!rendering.contains(secret));
            assert!(!rendering.contains("anysearch_api_key"));
        }

        let end_to_end_error = tool
            .search_anysearch_with_client(
                &reqwest::Client::new(),
                "http://127.0.0.1:1/v1/search",
                "query",
            )
            .await
            .unwrap_err();
        assert!(!format!("{end_to_end_error:?}").contains(secret));
        assert!(
            end_to_end_error
                .to_string()
                .contains(ANYSEARCH_CONFIG_PARSE_ERROR)
        );
    }

    #[test]
    fn test_parse_anysearch_results_and_errors() {
        let tool = WebSearchTool::new("anysearch".to_string(), None, None, 5, 15);
        let response = serde_json::json!({
            "code": 0,
            "message": "success",
            "data": {
                "results": [
                    {
                        "title": "AnySearch Example",
                        "url": "https://example.com/result",
                        "snippet": "short snippet",
                        "content": "long content"
                    },
                    {
                        "title": "Content fallback",
                        "url": "https://example.org/result",
                        "content": "fallback content"
                    }
                ],
                "metadata": {"total_results": 2, "search_time_ms": 10}
            }
        });
        let rendered = tool.parse_anysearch_results(&response, "rust").unwrap();
        assert!(rendered.contains("via AnySearch"));
        assert!(rendered.contains("AnySearch Example"));
        assert!(rendered.contains("long content"));
        assert!(!rendered.contains("short snippet"));
        assert!(rendered.contains("fallback content"));

        let empty = serde_json::json!({"code": 0, "data": {"results": []}});
        assert!(
            tool.parse_anysearch_results(&empty, "rust")
                .unwrap()
                .contains("No results found")
        );

        let api_error = serde_json::json!({"code": -1, "message": "invalid request"});
        let error = tool
            .parse_anysearch_results(&api_error, "rust")
            .unwrap_err();
        assert!(error.to_string().contains("code -1"));
        assert!(error.to_string().contains("invalid request"));

        let invalid = serde_json::json!({"code": 0, "data": {}});
        assert!(
            tool.parse_anysearch_results(&invalid, "rust")
                .unwrap_err()
                .to_string()
                .contains("Invalid AnySearch API response")
        );

        for malformed in [
            serde_json::json!({"data": {"results": []}}),
            serde_json::json!({"code": "0", "data": {"results": []}}),
            serde_json::json!({"code": 0, "data": {"results": [null]}}),
        ] {
            assert_eq!(
                tool.parse_anysearch_results(&malformed, "rust")
                    .unwrap_err()
                    .to_string(),
                get_required_tool_string("tool-web-search-tool-error-anysearch-invalid-response")
            );
        }

        let missing_title = serde_json::json!({
            "code": 0,
            "data": {"results": [{"url": "https://example.com"}]}
        });
        assert!(
            tool.parse_anysearch_results(&missing_title, "rust")
                .unwrap()
                .contains(&get_required_tool_string(
                    "tool-web-search-tool-anysearch-no-title"
                ))
        );

        let whitespace_fields = serde_json::json!({
            "code": 0,
            "data": {"results": [{
                "title": " \t",
                "url": " https://example.com/result ",
                "content": " \r\n",
                "snippet": "fallback snippet"
            }]}
        });
        let rendered = tool
            .parse_anysearch_results(&whitespace_fields, "rust")
            .unwrap();
        assert!(rendered.contains("No title"));
        assert!(rendered.contains("https://example.com/result"));
        assert!(rendered.contains("fallback snippet"));

        let indented_content = "    alpha\n    beta";
        let indented_response = serde_json::json!({
            "code": 0,
            "data": {"results": [{
                "url": "https://example.com/indented",
                "content": indented_content
            }]}
        });
        let rendered = tool
            .parse_anysearch_results(&indented_response, "rust")
            .unwrap();
        assert!(
            rendered.contains("   alpha beta\n") || rendered.ends_with("   alpha beta"),
            "multi-line content must render on one line: {rendered}"
        );

        for invalid_result in [
            serde_json::json!({"title": "title", "url": 123}),
            serde_json::json!({"title": 123, "url": "https://example.com"}),
            serde_json::json!({"content": false, "url": "https://example.com"}),
            serde_json::json!({"snippet": [], "url": "https://example.com"}),
            serde_json::json!({"title": "title"}),
            serde_json::json!({"title": "title", "url": "javascript:alert(1)"}),
            serde_json::json!({"title": "title", "url": "https://example.com\nforged"}),
            serde_json::json!({}),
        ] {
            let response = serde_json::json!({
                "code": 0,
                "data": {"results": [invalid_result]}
            });
            assert_eq!(
                tool.parse_anysearch_results(&response, "rust")
                    .unwrap_err()
                    .to_string(),
                get_required_tool_string("tool-web-search-tool-error-anysearch-invalid-response")
            );
        }

        let mut beyond_limit_results = vec![
            serde_json::json!({"title": "valid", "url": "https://example.com"});
            tool.max_results
        ];
        beyond_limit_results.push(serde_json::json!({"title": "invalid"}));
        let invalid_after_limit = serde_json::json!({
            "code": 0,
            "data": {"results": beyond_limit_results}
        });
        assert!(
            tool.parse_anysearch_results(&invalid_after_limit, "rust")
                .is_err()
        );

        for message in [serde_json::Value::Null, serde_json::json!(" \t\r\n")] {
            let api_error = serde_json::json!({"code": 429, "message": message});
            let error = tool
                .parse_anysearch_results(&api_error, "rust")
                .unwrap_err()
                .to_string();
            assert!(error.contains("no error details"));
        }
    }

    #[tokio::test]
    async fn test_anysearch_requests_omit_or_send_authorization_as_configured() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .and(header("x-anysearch-client", ANYSEARCH_CLIENT_HEADER))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "message": "success",
                "data": {"results": []}
            })))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = anysearch_tool(config_path.clone(), false);
        let client = reqwest::Client::new();
        let endpoint = format!("{}/v1/search", server.uri());
        tool.search_anysearch_with_client(&client, &endpoint, "anonymous query")
            .await
            .unwrap();

        let anonymous_requests = server.received_requests().await.unwrap();
        assert_eq!(anonymous_requests.len(), 1);
        assert!(!anonymous_requests[0].headers.contains_key("authorization"));
        let anonymous_body: serde_json::Value =
            serde_json::from_slice(&anonymous_requests[0].body).unwrap();
        assert_eq!(anonymous_body["query"], "anonymous query");
        assert_eq!(anonymous_body["max_results"], 5);
        assert!(anonymous_body.get("api_key").is_none());

        let authenticated_server = MockServer::start().await;
        std::fs::write(
            &config_path,
            "[web_search]\nanysearch_api_key = \"anysearch-secret\"\n",
        )
        .unwrap();
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .and(header("x-anysearch-client", ANYSEARCH_CLIENT_HEADER))
            .and(header("authorization", "Bearer anysearch-secret"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&authenticated_server)
            .await;
        let error = tool
            .search_anysearch_with_client(
                &client,
                &format!("{}/v1/search", authenticated_server.uri()),
                "authenticated query",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("anysearch"));
        assert!(error.contains("search_status=unavailable"));
        assert!(!error.contains("anysearch-secret"));
        let authenticated_requests = authenticated_server.received_requests().await.unwrap();
        assert_eq!(authenticated_requests.len(), 1);
        let authenticated_body: serde_json::Value =
            serde_json::from_slice(&authenticated_requests[0].body).unwrap();
        assert!(authenticated_body.get("api_key").is_none());
        assert!(
            !String::from_utf8_lossy(&authenticated_requests[0].body).contains("anysearch-secret")
        );
    }

    #[tokio::test]
    async fn test_anysearch_request_respects_client_timeout() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(200))
                    .set_body_json(serde_json::json!({
                        "code": 0,
                        "data": {"results": []}
                    })),
            )
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = anysearch_tool(config_path, false);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(20))
            .build()
            .unwrap();
        let error = tool
            .search_anysearch_with_client(
                &client,
                &format!("{}/v1/search", server.uri()),
                "timeout query",
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("search_status=unavailable, transport=timeout, stage=request"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_anysearch_rejects_chunked_response_at_byte_limit_without_waiting_for_eof() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0_u8; 1024];
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let oversized = vec![b'x'; ANYSEARCH_RESPONSE_LIMIT_BYTES + 1];
            stream
                .write_all(format!("{:x}\r\n", oversized.len()).as_bytes())
                .await
                .unwrap();
            stream.write_all(&oversized).await.unwrap();
            stream.write_all(b"\r\n").await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = anysearch_tool(config_path, false);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            tool.search_anysearch_with_client(
                &reqwest::Client::new(),
                &format!("http://{addr}/v1/search"),
                "bounded query",
            ),
        )
        .await
        .expect("bounded reader must reject overflow before the server closes")
        .unwrap_err();
        assert!(result.to_string().contains("1048576 byte size limit"));
    }

    /// A loopback address with nothing listening, so a send fails with a
    /// deterministic connection-refused error.
    fn closed_loopback_address() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("test should reserve a task-owned loopback port");
        let address = listener.local_addr().unwrap();
        drop(listener);
        address
    }

    #[tokio::test]
    async fn anysearch_connection_failure_is_tagged_and_url_free() {
        let address = closed_loopback_address();
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = anysearch_tool(config_path, false);
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client builder should succeed without a proxy");

        let err = tool
            .search_anysearch_with_client(
                &client,
                &format!("http://{address}/v1/search"),
                "private query",
            )
            .await
            .expect_err("a closed port must fail");

        let message = format!("{err:#}");
        assert!(
            message.starts_with(
                "anysearch search failed (search_status=unavailable, transport=connect, stage=request)"
            ),
            "{message}"
        );
        assert!(message.contains("Provider may be transiently unavailable"));
        assert!(!message.contains("http://"), "{message}");
        assert!(!message.contains("private query"), "{message}");
    }

    // ── Serply transport-error boundary ──────────────────────────────────
    //
    // Serply is a GET provider, so the request URL carries the model-supplied
    // query. `reqwest::Error` displays that URL; the runtime forwards tool
    // errors into the model-visible history verbatim. These tests pin that a
    // failed send or decode yields a provider-only, category-tagged error and
    // that neither the raw query nor its percent-encoded form leaks through.

    /// Long multibyte query used by the transport-error regressions. Long
    /// enough that a leaked URL would dominate the message, multibyte so the
    /// percent-encoded form differs from the raw text.
    const SERPLY_PRIVATE_QUERY_FRAGMENT: &str = "私的な検索クエリ ";
    /// Percent-encoding of `私`, the first character of the fragment above.
    const SERPLY_PRIVATE_QUERY_ENCODED_MARKER: &str = "%E7%A7%81";

    fn serply_private_query() -> String {
        SERPLY_PRIVATE_QUERY_FRAGMENT.repeat(40)
    }

    fn assert_serply_transport_error_is_query_free(
        err: &anyhow::Error,
        query: &str,
        endpoint: &str,
    ) {
        let message = format!("{err:#}");
        assert!(
            message.starts_with("serply search failed (search_status="),
            "error must carry the provider + search_status tag: {message}"
        );
        assert!(
            !message.contains(query) && !message.contains(SERPLY_PRIVATE_QUERY_FRAGMENT.trim()),
            "raw query leaked into the model-visible error: {message}"
        );
        assert!(
            !message.contains(SERPLY_PRIVATE_QUERY_ENCODED_MARKER) && !message.contains("q="),
            "percent-encoded query leaked into the model-visible error: {message}"
        );
        assert!(
            !message.contains(endpoint)
                && !message.contains("http://")
                && !message.contains("https://"),
            "request URL leaked into the model-visible error: {message}"
        );
        assert!(
            message.contains("Provider may be transiently unavailable"),
            "transport failures must keep the actionable hint: {message}"
        );
    }

    fn serply_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nserply_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = serply_tool(config_path, false);
        (tmp, tool)
    }

    #[tokio::test]
    async fn test_serply_request_timeout_error_is_query_free() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/search/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []}))
                    .set_delay(Duration::from_secs(5)),
            )
            .mount(&server)
            .await;

        let (_tmp, tool) = serply_tool_with_key("serply-test-key");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .expect("client builder should succeed without a proxy");
        let query = serply_private_query();
        let endpoint = format!("{}/v1/search/", server.uri());

        let err = tool
            .search_serply_with_client(&client, &endpoint, &query)
            .await
            .expect_err("a 5 s response against a 200 ms client timeout must fail");

        assert_serply_transport_error_is_query_free(&err, &query, &endpoint);
        assert!(
            err.to_string()
                .contains("search_status=unavailable, transport=timeout, stage=request"),
            "timeout must be classified as an unavailable request-stage failure: {err}"
        );
    }

    #[tokio::test]
    async fn test_serply_connection_refused_error_is_query_free() {
        // Use loopback port 1: it is below every ephemeral range, so no
        // parallel test can be handed it, and with no listener there the
        // kernel refuses the connect on every platform. An ephemeral port
        // cannot give both. A released one can be taken by a parallel test
        // before the request, and one held by a bound but non-listening socket
        // is refused on Linux but silently dropped on macOS, where the request
        // then times out. The trade-off is assuming nothing on the test host
        // listens on port 1; a listener there would fail this test rather than
        // pass it.
        let addr = "127.0.0.1:1";

        let (_tmp, tool) = serply_tool_with_key("serply-test-key");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client builder should succeed without a proxy");
        let query = serply_private_query();
        let endpoint = format!("http://{addr}/v1/search/");

        let err = tool
            .search_serply_with_client(&client, &endpoint, &query)
            .await
            .expect_err("connecting to a closed port must fail");

        assert_serply_transport_error_is_query_free(&err, &query, &endpoint);
        assert!(
            err.to_string()
                .contains("search_status=unavailable, transport=connect, stage=request"),
            "refused connection must be classified as an unavailable request-stage failure: {err}"
        );
    }

    #[tokio::test]
    async fn test_serply_response_decode_error_is_query_free() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/search/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string("<html>upstream gateway page, not JSON</html>"),
            )
            .mount(&server)
            .await;

        let (_tmp, tool) = serply_tool_with_key("serply-test-key");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let query = serply_private_query();
        let endpoint = format!("{}/v1/search/", server.uri());

        let err = tool
            .search_serply_with_client(&client, &endpoint, &query)
            .await
            .expect_err("a non-JSON 200 body must fail to decode");

        assert_serply_transport_error_is_query_free(&err, &query, &endpoint);
        assert!(
            err.to_string()
                .contains("search_status=unavailable, transport=decode, stage=response"),
            "undecodable body must be classified as an unavailable response-stage failure: {err}"
        );
    }

    #[tokio::test]
    async fn test_serply_oversized_response_is_rejected_and_query_free() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A 200 whose valid-JSON body exceeds the byte cap: the bounded reader
        // must reject it instead of handing a multi-megabyte value to
        // serde_json, and the rejection must stay query-free.
        let padding = "x".repeat(SERPLY_RESPONSE_LIMIT_BYTES);
        let body = format!("{{\"results\": [], \"padding\": \"{padding}\"}}");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/search/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let (_tmp, tool) = serply_tool_with_key("serply-test-key");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let query = serply_private_query();
        let endpoint = format!("{}/v1/search/", server.uri());

        let err = tool
            .search_serply_with_client(&client, &endpoint, &query)
            .await
            .expect_err("a body over the byte cap must be rejected");

        assert_serply_transport_error_is_query_free(&err, &query, &endpoint);
        assert!(
            err.to_string()
                .contains("search_status=unavailable, transport=oversized, stage=response"),
            "an over-cap body must be classified as an unavailable response-stage failure: {err}"
        );
    }

    #[tokio::test]
    async fn test_serply_bounded_reader_stops_at_the_cap_without_content_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A chunked response with no Content-Length whose terminal chunk is
        // withheld until the test releases it. The server streams one byte
        // more than the cap and then parks, so the only way the call can
        // return before the 15 s client timeout is for the bounded reader to
        // stop at the cap instead of buffering the unterminated stream.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let server = zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0_u8; 1024];
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "client closed before completing request headers");
                request.extend_from_slice(&buffer[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            let mut remaining = SERPLY_RESPONSE_LIMIT_BYTES + 1;
            while remaining > 0 {
                let chunk_len = remaining.min(chunk.len());
                stream
                    .write_all(format!("{chunk_len:x}\r\n").as_bytes())
                    .await
                    .unwrap();
                stream.write_all(&chunk[..chunk_len]).await.unwrap();
                stream.write_all(b"\r\n").await.unwrap();
                remaining -= chunk_len;
            }
            let _ = release_rx.await;
            let _ = stream.write_all(b"0\r\n\r\n").await;
        });

        let (_tmp, tool) = serply_tool_with_key("serply-test-key");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let query = serply_private_query();
        let endpoint = format!("http://{addr}/v1/search/");

        let started = Instant::now();
        let err = tool
            .search_serply_with_client(&client, &endpoint, &query)
            .await
            .expect_err("an over-cap unterminated stream must be rejected");

        assert_serply_transport_error_is_query_free(&err, &query, &endpoint);
        assert!(
            err.to_string()
                .contains("search_status=unavailable, transport=oversized, stage=response"),
            "an over-cap chunked body must be classified as oversized, not timeout: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the reader must stop at the cap while the server still holds the stream open"
        );

        drop(release_tx);
        let _ = server.await;
    }

    // ── Keenable ─────────────────────────────────────────────────────────

    fn keenable_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "keenable".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            secrets_encrypt,
        )
    }

    #[test]
    fn test_resolve_keenable_api_key_is_none_without_config_field() {
        // No key in config is the supported zero-config case, not an error.
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();

        let tool = keenable_tool(config_path, false);
        assert_eq!(tool.resolve_keenable_api_key().unwrap(), None);
    }

    #[test]
    fn test_resolve_keenable_api_key_is_none_with_empty_config_path() {
        // `WebSearchTool::new` has no config path at all; that must resolve
        // to keyless rather than to a "failed to read config" error.
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        assert_eq!(tool.resolve_keenable_api_key().unwrap(), None);
    }

    #[test]
    fn test_resolve_keenable_api_key_reads_from_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"fresh-keenable-from-disk\"\n",
        )
        .unwrap();

        let tool = keenable_tool(config_path, false);
        assert_eq!(
            tool.resolve_keenable_api_key().unwrap().as_deref(),
            Some("fresh-keenable-from-disk")
        );
    }

    #[test]
    fn test_resolve_keenable_api_key_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("keenable-secret-key").unwrap();

        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nkeenable_api_key = \"{}\"\n", encrypted),
        )
        .unwrap();

        let tool = keenable_tool(config_path, true);
        assert_eq!(
            tool.resolve_keenable_api_key().unwrap().as_deref(),
            Some("keenable-secret-key")
        );
    }

    #[test]
    fn test_resolve_keenable_api_key_tracks_rotation_and_removal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"initial-key\"\n",
        )
        .unwrap();

        let tool = keenable_tool(config_path.clone(), false);
        assert_eq!(
            tool.resolve_keenable_api_key().unwrap().as_deref(),
            Some("initial-key")
        );

        // Operator rotates the key on disk — same tool instance must pick
        // up the new value.
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(
            tool.resolve_keenable_api_key().unwrap().as_deref(),
            Some("rotated-key")
        );

        // Operator removes the key — the tool must drop back to the public
        // endpoint instead of serving any previously observed value.
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        assert_eq!(tool.resolve_keenable_api_key().unwrap(), None);
    }

    #[test]
    fn test_firecrawl_api_key_override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        // No override: the tool keeps resolving the key from config.toml.
        config.web_search.firecrawl_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::firecrawl_api_key_override(&config), None);

        // `ZEROCLAW_web_search__firecrawl_api_key=env-key` applied by the loader.
        config.web_search.firecrawl_api_key = Some("env-key".to_string());
        config
            .env_overridden_paths
            .insert(FIRECRAWL_API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::firecrawl_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );

        // A blank override stays overridden, so the tool must report "not
        // configured" rather than read the disk key.
        config.web_search.firecrawl_api_key = None;
        assert_eq!(
            WebSearchTool::firecrawl_api_key_override(&config),
            Some(None)
        );
    }

    #[test]
    fn test_keenable_api_key_override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.web_search.keenable_api_key = Some("stored-key".to_string());
        // Not overridden: the on-disk field stays the source of truth and the
        // in-memory value is not carried into the tool.
        assert_eq!(WebSearchTool::keenable_api_key_override(&config), None);

        config
            .env_overridden_paths
            .insert(KEENABLE_API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::keenable_api_key_override(&config).as_deref(),
            Some("stored-key")
        );

        // A blank override is still an override, whichever way the loader
        // represents an empty value.
        config.web_search.keenable_api_key = Some(String::new());
        assert_eq!(
            WebSearchTool::keenable_api_key_override(&config).as_deref(),
            Some("")
        );
        config.web_search.keenable_api_key = None;
        assert_eq!(
            WebSearchTool::keenable_api_key_override(&config).as_deref(),
            Some("")
        );
    }

    #[test]
    fn test_resolve_keenable_api_key_override_ignores_disk_rotation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"disk-key\"\n",
        )
        .unwrap();
        let tool = keenable_tool(config_path.clone(), false)
            .with_keenable_api_key_override(Some("env-key".to_string()));
        assert_eq!(
            tool.resolve_keenable_api_key().unwrap().as_deref(),
            Some("env-key")
        );

        // Env vars do not rotate on disk: a later edit or removal of the
        // stored key changes nothing while the override is active.
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(
            tool.resolve_keenable_api_key().unwrap().as_deref(),
            Some("env-key")
        );
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        assert_eq!(
            tool.resolve_keenable_api_key().unwrap().as_deref(),
            Some("env-key")
        );
    }

    /// Mount a catch-all 200 on `server`, run one search through the
    /// production client, and hand back the single request it recorded.
    async fn keenable_single_request(
        tool: &WebSearchTool,
        server: &wiremock::MockServer,
    ) -> wiremock::Request {
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": "what is rust",
                "results": []
            })))
            .mount(server)
            .await;

        let client = tool
            .keenable_client()
            .expect("client builder should succeed without a proxy");
        tool.search_keenable_with_client(&client, &server.uri(), "what is rust", None)
            .await
            .expect("request should succeed against the mock");

        let mut recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(recorded.len(), 1, "expected exactly one request");
        recorded.remove(0)
    }

    #[tokio::test]
    async fn test_keenable_env_only_key_selects_the_keyed_endpoint() {
        let server = wiremock::MockServer::start().await;

        // Nothing on disk; the key exists only as an env override.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = keenable_tool(config_path, false)
            .with_keenable_api_key_override(Some("env-only-key".to_string()));

        let request = keenable_single_request(&tool, &server).await;
        assert_eq!(request.url.path(), "/v1/search");
        assert_eq!(
            request
                .headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok()),
            Some("env-only-key"),
            "an env-only key must not fall through to the public endpoint"
        );
    }

    #[tokio::test]
    async fn test_keenable_env_override_takes_precedence_over_the_stored_key() {
        let server = wiremock::MockServer::start().await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"disk-key\"\n",
        )
        .unwrap();
        let tool = keenable_tool(config_path, false)
            .with_keenable_api_key_override(Some("env-key".to_string()));

        let request = keenable_single_request(&tool, &server).await;
        assert_eq!(request.url.path(), "/v1/search");
        assert_eq!(
            request
                .headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok()),
            Some("env-key"),
            "the env override must win over the key stored on disk"
        );
    }

    #[tokio::test]
    async fn test_keenable_blank_env_override_does_not_send_the_stored_key() {
        let server = wiremock::MockServer::start().await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"disk-key\"\n",
        )
        .unwrap();
        let tool =
            keenable_tool(config_path, false).with_keenable_api_key_override(Some(String::new()));

        let request = keenable_single_request(&tool, &server).await;
        assert_eq!(
            request.url.path(),
            "/v1/search/public",
            "a blank override means keyless search, not the stored key"
        );
        assert!(
            !request.headers.contains_key("x-api-key"),
            "a blank override must suppress the stored key entirely"
        );
    }

    #[test]
    fn test_parse_keenable_results_empty() {
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"query": "test", "results": []});
        let result = tool.parse_keenable_results(&json, "test").unwrap();
        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_parse_keenable_results_with_data() {
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "query": "test",
            "results": [
                {
                    "title": "Keenable Example",
                    "url": "https://example.com/keenable",
                    "description": "",
                    "snippet": "Page text returned as the snippet",
                    "acquired_at": "2025-01-15T00:00:00Z"
                }
            ]
        });
        let result = tool.parse_keenable_results(&json, "test").unwrap();
        assert!(result.contains("Keenable Example"));
        assert!(result.contains("https://example.com/keenable"));
        assert!(result.contains("Page text returned as the snippet"));
        assert!(result.contains("via Keenable"));
    }

    #[test]
    fn test_parse_keenable_results_falls_back_to_description() {
        // `snippet` is the primary body field; an empty one must not shadow a
        // populated `description`.
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "results": [
                {
                    "title": "Only Description",
                    "url": "https://example.com/desc",
                    "description": "Description text",
                    "snippet": ""
                }
            ]
        });
        let result = tool.parse_keenable_results(&json, "test").unwrap();
        assert!(result.contains("Description text"));
    }

    #[test]
    fn test_parse_keenable_results_invalid_response() {
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"error": "unexpected"});
        let result = tool.parse_keenable_results(&json, "test");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid Keenable API response")
        );
    }

    #[tokio::test]
    async fn test_keenable_keyless_request_uses_public_endpoint_and_title_header() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/search/public"))
            .and(header("x-keenable-title", "zeroclaw"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": "what is rust",
                "results": []
            })))
            .mount(&server)
            .await;

        // A config file with no key: the resolver must read it and still
        // choose the public endpoint.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = keenable_tool(config_path, false);

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let result = tool
            .search_keenable_with_client(&client, &server.uri(), "what is rust", None)
            .await
            .expect("request should succeed against the mock");
        assert!(
            result.contains("No results found"),
            "parser should report empty results: {result}"
        );

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(
            recorded.len(),
            1,
            "expected exactly one POST /v1/search/public"
        );
        assert!(
            !recorded[0].headers.contains_key("x-api-key"),
            "keyless request must not carry an X-API-Key header"
        );

        let body: serde_json::Value =
            serde_json::from_slice(&recorded[0].body).expect("body should be JSON");
        assert!(body.get("api_key").is_none());
        assert_eq!(body["query"], "what is rust");
        assert_eq!(body["max_results"], 5);
        assert_eq!(body["snippet_max_length"], MAX_RESULT_CONTENT_CHARS);
    }

    fn keenable_objective_config(enabled: bool) -> Config {
        let mut config = Config::default();
        config.web_search.search_provider = "keenable".into();
        config.web_search.keenable_objective = enabled;
        config
    }

    #[test]
    fn test_keenable_objective_is_off_unless_configured() {
        let expected = WebSearchTool::new("brave".into(), None, None, 5, 15).parameters_schema();
        assert!(!Config::default().web_search.keenable_objective);
        let unset: Config =
            toml::from_str("[web_search]\nsearch_provider = \"keenable\"\n").unwrap();
        for tool in [
            keenable_tool(PathBuf::new(), false),
            keenable_tool(PathBuf::new(), false)
                .with_keenable_objective_config(&unset.web_search, None),
        ] {
            assert_eq!(tool.parameters_schema(), expected);
        }
    }

    /// The setting governs what leaves the machine, so a published change
    /// must reach the schema and the request of a tool that already exists.
    #[tokio::test]
    async fn test_keenable_objective_follows_live_setting() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        use zeroclaw_config::live::LiveConfig;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        let live = LiveConfig::new(keenable_objective_config(false));
        // The loaded value says on: with a live handle it must not decide.
        let tool = keenable_tool(PathBuf::new(), false).with_keenable_objective_config(
            &keenable_objective_config(true).web_search,
            Some(live.handle()),
        );
        let client = tool.keenable_client().unwrap();

        for enabled in [false, true, false] {
            live.publish(
                live.next_revision().unwrap(),
                keenable_objective_config(enabled),
            )
            .unwrap();
            assert_eq!(
                tool.parameters_schema()["properties"]
                    .get("objective")
                    .is_some(),
                enabled
            );
            tool.search_keenable_with_client(
                &client,
                &server.uri(),
                "what is rust",
                Some("Prepare a talk for a named client"),
            )
            .await
            .unwrap();
            let requests = server.received_requests().await.unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&requests.last().unwrap().body).unwrap();
            let mut expected = json!({
                "query": "what is rust",
                "max_results": 5,
                "snippet_max_length": MAX_RESULT_CONTENT_CHARS,
            });
            if enabled {
                expected["objective"] = json!("Prepare a talk for a named client");
            }
            assert_eq!(body, expected);
        }
    }

    #[test]
    fn test_keenable_schema_exposes_optional_objective() {
        let schema = keenable_tool(PathBuf::new(), false)
            .with_keenable_objective_config(&keenable_objective_config(true).web_search, None)
            .parameters_schema();
        assert_eq!(schema["required"], json!(["query"]));
        assert_eq!(schema["properties"]["query"]["type"], "string");
        assert_eq!(schema["properties"]["objective"]["type"], "string");
        assert!(
            schema["properties"]["objective"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("one to three sentences")),
            "objective description should explain its expected shape: {schema}"
        );
    }

    #[test]
    fn test_non_keenable_schema_is_unchanged_without_objective() {
        let expected = json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query. Be specific for better results."
                }
            },
            "required": ["query"]
        });
        for provider in ["duckduckgo", "brave", "deepseek", "firecrawl"] {
            let tool = WebSearchTool::new(provider.to_string(), None, None, 5, 15);
            assert_eq!(
                tool.parameters_schema(),
                expected,
                "non-Keenable schema changed for {provider}"
            );
        }
    }

    #[tokio::test]
    async fn test_keenable_request_includes_objective_only_when_nonblank() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "what is rust",
                "results": []
            })))
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = keenable_tool(config_path, false)
            .with_keenable_objective_config(&keenable_objective_config(true).web_search, None);
        let client = tool.keenable_client().unwrap();

        tool.search_keenable_with_client(
            &client,
            &server.uri(),
            "what is rust",
            Some("  Explain Rust ownership to a new developer. Focus on borrow rules.  "),
        )
        .await
        .expect("objective request should succeed against the mock");
        tool.search_keenable_with_client(&client, &server.uri(), "what is rust", Some("   "))
            .await
            .expect("blank objective request should succeed against the mock");

        let recorded = server.received_requests().await.unwrap();
        assert_eq!(recorded.len(), 2);
        let with_objective: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(
            with_objective["objective"],
            "Explain Rust ownership to a new developer. Focus on borrow rules."
        );
        assert_eq!(with_objective["query"], "what is rust");
        let without_objective: serde_json::Value =
            serde_json::from_slice(&recorded[1].body).unwrap();
        assert!(
            without_objective.get("objective").is_none(),
            "a blank objective must leave the Keenable request unchanged: {without_objective}"
        );
        assert_eq!(
            without_objective,
            json!({
                "query": "what is rust",
                "max_results": 5,
                "snippet_max_length": MAX_RESULT_CONTENT_CHARS,
            })
        );
    }

    #[tokio::test]
    async fn test_non_keenable_request_ignores_objective_argument() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy_guard = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config: Config = toml::from_str(
            "[web_search]\nsearch_provider = \"deepseek\"\ndeepseek_api_key = \"fixture-key\"\nmax_results = 2\n",
        )
        .unwrap();
        config.config_path = tmp.path().join("config.toml");
        config.data_dir = tmp.path().join("data");
        config.secrets.encrypt = true;
        config.save().await.unwrap();
        let tool = WebSearchTool::from_config(&config);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tools/search"))
            .and(header("authorization", "Bearer fixture-key"))
            .and(header("content-type", "application/json"))
            .and(body_json(json!({"query": "rust", "count": 2})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "First",
                    "url": "https://example.com/one",
                    "snippet": "First description"
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = tool
            .execute_with_deepseek_origin(
                json!({"query": "rust", "objective": "Understand ownership"}),
                &server.uri(),
            )
            .await
            .unwrap();
        assert!(result.success);
    }

    #[tokio::test]
    async fn test_keenable_keyed_request_uses_api_key_header_and_keyed_endpoint() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .and(header("x-api-key", "keenable-test-key"))
            .and(header("x-keenable-title", "zeroclaw"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": "what is rust",
                "results": []
            })))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"keenable-test-key\"\n",
        )
        .unwrap();
        let tool = keenable_tool(config_path, false);

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let result = tool
            .search_keenable_with_client(&client, &server.uri(), "what is rust", None)
            .await
            .expect("request should succeed against the mock");
        assert!(result.contains("No results found"));

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(recorded.len(), 1, "expected exactly one POST /v1/search");

        // Auth must NOT leak into the body — the header is the only auth channel.
        let body: serde_json::Value =
            serde_json::from_slice(&recorded[0].body).expect("body should be JSON");
        assert!(body.get("api_key").is_none());
        assert!(body.get("apiKey").is_none());
    }

    #[tokio::test]
    async fn test_keenable_rate_limit_surfaces_as_unavailable() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // The public endpoint's per-IP limit answers 429 with a Retry-After
        // header and a JSON body; the tool must classify it, not parse it.
        Mock::given(method("POST"))
            .and(path("/v1/search/public"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "3")
                    .set_body_json(serde_json::json!({
                        "error": "Rate limit exceeded",
                        "message": "Too many requests",
                        "retryAfter": 3
                    })),
            )
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let err = tool
            .search_keenable_with_client(&client, &server.uri(), "what is rust", None)
            .await
            .expect_err("429 must surface as an error");
        let msg = err.to_string();
        assert!(msg.contains("keenable search failed"), "{msg}");
        assert!(msg.contains("search_status=unavailable"), "{msg}");
        assert!(msg.contains("http=429"), "{msg}");
        assert!(msg.contains("Do not retry"), "{msg}");
    }

    /// The search record names the provider and the query length, never the
    /// query text.
    #[tokio::test]
    async fn search_record_carries_query_length_not_text() {
        const QUERY: &str = "private DISTINCTIVE query 多字节";

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        // No SearXNG instance is configured, so the search fails before any
        // request is sent; the record is written before dispatch.
        let tool = WebSearchTool::new("searxng".to_string(), None, None, 5, 15);
        let _ = tool.execute(serde_json::json!({"query": QUERY})).await;

        let event = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(event) = rx.recv().await
                    && event.get("message").and_then(|value| value.as_str())
                        == Some("web_search: searching")
                {
                    return event;
                }
            }
        })
        .await
        .expect("expected the search record before timeout");
        let serialized = event.to_string();
        assert!(!serialized.contains("DISTINCTIVE"), "{serialized}");
        assert_eq!(event["attributes"]["search_provider"], "searxng");
        assert_eq!(
            event["attributes"]["query_chars"],
            QUERY.chars().count() as u64
        );
        while let Ok(other) = rx.try_recv() {
            let other = other.to_string();
            assert!(!other.contains("DISTINCTIVE"), "query text logged: {other}");
        }
    }

    /// A malformed `keenable_api_key` line must not surface the line itself:
    /// not in the resolver error, not in the structured log record, and not
    /// in what the tool executor hands back to the model.
    #[tokio::test]
    async fn test_keenable_config_parse_failure_withholds_the_offending_line() {
        const SECRET: &str = "kn-live-7f3a9c2e-DISTINCTIVE-5b8d1e0f";

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        // An unterminated string: the parser quotes this line in its message.
        let contents = format!("[web_search]\nkeenable_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        // The premise the test guards against: the parser text carries the
        // credential, and the derived line number points at it.
        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        assert!(
            parse_err.to_string().contains(SECRET),
            "premise: the parser message quotes the source line"
        );
        let line = toml_error_line(&contents, &parse_err);
        assert_eq!(line, Some(2));

        let attrs = keenable_config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");
        assert!(attrs.contains(KEENABLE_CONFIG_PARSE_ERROR_CODE), "{attrs}");
        assert!(attrs.contains("\"line\":2"), "{attrs}");

        let tool = keenable_tool(config_path, false);
        let err = tool
            .resolve_keenable_api_key()
            .expect_err("a broken config must not degrade to keyless search");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "resolver error leaks: {msg}");
        assert!(msg.contains(KEENABLE_CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");

        // The record exactly as the log pipeline serializes it.
        let event = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(event) = rx.recv().await
                    && event.get("message").and_then(|value| value.as_str())
                        == Some("web_search: failed to parse config for Keenable API key")
                {
                    return event;
                }
            }
        })
        .await
        .expect("expected the parse-failure log record before timeout");
        let serialized = event.to_string();
        assert!(
            !serialized.contains(SECRET),
            "log record leaks: {serialized}"
        );
        assert_eq!(
            event["attributes"]["error_code"],
            KEENABLE_CONFIG_PARSE_ERROR_CODE
        );
        assert_eq!(event["attributes"]["line"], 2);
        assert!(event["attributes"].get("error").is_none(), "{serialized}");

        // End to end through the executor entry point, with no network call.
        let err = tool
            .execute(serde_json::json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure, not search keyless");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "tool error leaks: {msg}");
        assert!(msg.contains(KEENABLE_CONFIG_PARSE_ERROR_CODE), "{msg}");
    }

    #[tokio::test]
    async fn test_keenable_keyed_request_does_not_follow_a_cross_origin_redirect() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let origin = MockServer::start().await;
        let elsewhere = MockServer::start().await;

        // The configured origin answers with a redirect to a different origin.
        // Following it would replay the POST, `X-API-Key` included, there.
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(ResponseTemplate::new(307).insert_header(
                "location",
                format!("{}/v1/search", elsewhere.uri()).as_str(),
            ))
            .mount(&origin)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": "what is rust",
                "results": []
            })))
            .mount(&elsewhere)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nkeenable_api_key = \"keenable-test-key\"\n",
        )
        .unwrap();
        let tool = keenable_tool(config_path, false);
        let client = tool
            .keenable_client()
            .expect("client builder should succeed without a proxy");

        let err = tool
            .search_keenable_with_client(&client, &origin.uri(), "what is rust", None)
            .await
            .expect_err("a redirect must surface as a failure, not be followed");
        let msg = err.to_string();
        assert!(msg.contains("keenable search failed"), "{msg}");
        assert!(msg.contains("http=307"), "{msg}");

        let first = origin.received_requests().await.unwrap();
        assert_eq!(first.len(), 1, "the configured origin sees one request");
        assert!(first[0].headers.contains_key("x-api-key"));
        let second = elsewhere.received_requests().await.unwrap();
        assert!(
            second.is_empty(),
            "the redirect target must never receive the request or the key: {second:?}"
        );
    }

    /// An unterminated chunked body must be rejected at the cap before JSON
    /// decoding, and its connection must be abandoned while the Client lives.
    /// Send exactly cap + 1 body bytes without a terminal chunk, then observe
    /// EOF or connection reset directly. Successful server writes do not
    /// measure how much the client consumed: a finite write budget can fit in
    /// socket buffers before the peer's close becomes visible.
    #[tokio::test]
    async fn test_keenable_oversized_chunked_response_is_rejected_before_decoding() {
        use std::io::ErrorKind;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const CHUNK_BYTES: usize = 64 * 1024;
        const REQUEST_BYTES: usize = 4096;

        struct AbortServerOnDrop(tokio::task::AbortHandle);

        impl Drop for AbortServerOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut head = [0_u8; REQUEST_BYTES];
            let mut head_len = 0;
            while !head[..head_len]
                .windows(4)
                .any(|window| window == b"\r\n\r\n")
            {
                assert!(
                    head_len < head.len(),
                    "request head exceeds fixture capacity"
                );
                let read = stream
                    .read(&mut head[head_len..])
                    .await
                    .expect("read request head");
                assert!(read > 0, "client closed before finishing the request");
                head_len += read;
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                      Transfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .expect("write response head");

            // One complete data chunk, but no terminal chunk or complete JSON.
            // A reader that waits for EOF cannot finish this response.
            let prefix = b"{\"results\":[{\"snippet\":\"";
            let body_bytes = KEENABLE_MAX_RESPONSE_BYTES + 1;
            assert!(prefix.len() < body_bytes, "prefix exceeds fixture body");
            let mut chunk_header = [0_u8; 32];
            let chunk_header_len = {
                let mut cursor = std::io::Cursor::new(&mut chunk_header[..]);
                std::io::Write::write_fmt(&mut cursor, format_args!("{body_bytes:x}\r\n"))
                    .expect("format chunk header");
                usize::try_from(cursor.position()).expect("chunk header fits the fixed buffer")
            };
            stream
                .write_all(&chunk_header[..chunk_header_len])
                .await
                .expect("write chunk header");
            stream.write_all(prefix).await.expect("write JSON prefix");

            let filler = [b'a'; CHUNK_BYTES];
            let mut sent = prefix.len();
            while sent < body_bytes {
                let chunk_len = (body_bytes - sent).min(filler.len());
                stream
                    .write_all(&filler[..chunk_len])
                    .await
                    .expect("write controlled body");
                sent += chunk_len;
            }
            // The reader can abandon after the overflow byte, before this
            // framing write. A write error still is not the close oracle.
            match stream.write_all(b"\r\n").await {
                Ok(()) => {}
                Err(error) => {
                    assert!(
                        matches!(
                            error.kind(),
                            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                        ),
                        "write trailing chunk framing: {error}"
                    );
                }
            }

            let mut close_buffer = [0_u8; 1024];
            let mut residual_request_bytes = 0;
            let client_closed = loop {
                match stream.read(&mut close_buffer).await {
                    Ok(0) => break true,
                    Ok(read) => {
                        residual_request_bytes += read;
                        assert!(
                            residual_request_bytes <= REQUEST_BYTES,
                            "residual request body exceeds fixture capacity"
                        );
                    }
                    Err(error) if error.kind() == ErrorKind::ConnectionReset => break true,
                    Err(error) => panic!("observe client close: {error}"),
                }
            };
            (sent, client_closed)
        });
        let _server_cleanup = AbortServerOnDrop(server.abort_handle());

        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let client = tool
            .keenable_client()
            .expect("client builder should succeed without a proxy");
        let err = tool
            .search_keenable_with_client(&client, &format!("http://{addr}"), "what is rust", None)
            .await
            .expect_err("a body past the cap must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("keenable search failed"), "{msg}");
        assert!(
            msg.contains(&KEENABLE_MAX_RESPONSE_BYTES.to_string()),
            "{msg}"
        );
        assert!(msg.contains("was not decoded"), "{msg}");
        assert!(!msg.contains("aaaa"), "error echoes the body: {msg}");

        let (sent, client_closed) = tokio::time::timeout(Duration::from_secs(20), server)
            .await
            .expect("the client must close the connection instead of stalling the server")
            .expect("server task");
        assert!(client_closed, "the client never closed the connection");
        assert_eq!(sent, KEENABLE_MAX_RESPONSE_BYTES + 1);
        // The close observation above must happen before dropping the Client.
        drop(client);
    }

    #[tokio::test]
    async fn keenable_connection_failure_is_tagged_and_url_free() {
        let address = closed_loopback_address();
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let client = tool
            .keenable_client()
            .expect("client builder should succeed without a proxy");

        let err = tool
            .search_keenable_with_client(
                &client,
                &format!("http://{address}"),
                "private query",
                None,
            )
            .await
            .expect_err("a closed port must fail");

        let message = format!("{err:#}");
        assert!(
            message.starts_with(
                "keenable search failed (search_status=unavailable, transport=connect, stage=request)"
            ),
            "{message}"
        );
        assert!(message.contains("Provider may be transiently unavailable"));
        assert!(!message.contains("http://"), "{message}");
        assert!(!message.contains("private query"), "{message}");
    }

    // ── Format characterization ──────────────────────────────────────────
    //
    // These pin the *exact* rendered output of every provider parser for
    // inputs that sit comfortably under both caps. They were written against
    // the pre-cap implementation and must keep passing afterwards: capping is
    // only allowed to change output that actually exceeds a cap.

    #[test]
    fn ddg_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let html = r#"
            <a class="result__a" href="https://example.com/one">First Title</a>
            <a class="result__a" href="https://example.org/two">Second Title</a>
            <a class="result__snippet">First snippet</a>
            <a class="result__snippet">Second snippet</a>
        "#;
        let result = tool.parse_duckduckgo_results(html, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via DuckDuckGo)\n\
             1. First Title\n   https://example.com/one\n   First snippet\n\
             2. Second Title\n   https://example.org/two\n   Second snippet"
        );
    }

    #[test]
    fn brave_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("brave".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"web": {"results": [
            {"title": "First Title", "url": "https://example.com/one", "description": "First body"},
            {"title": "Second Title", "url": "https://example.org/two", "description": ""},
        ]}});
        let result = tool.parse_brave_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Brave)\n\
             1. First Title\n   https://example.com/one\n   First body\n\
             2. Second Title\n   https://example.org/two"
        );
    }

    #[test]
    fn tavily_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("tavily".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"results": [
            {"title": "First Title", "url": "https://example.com/one", "content": "First body"},
        ]});
        let result = tool.parse_tavily_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Tavily)\n1. First Title\n   https://example.com/one\n   First body"
        );
    }

    #[test]
    fn searxng_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("searxng".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"results": [
            {"title": "First Title", "url": "https://example.com/one", "content": "First body"},
        ]});
        let result = tool.parse_searxng_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via SearXNG)\n1. First Title\n   https://example.com/one\n   First body"
        );
    }

    #[test]
    fn jina_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("jina".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"data": [
            {"title": "First Title", "url": "https://example.com/one", "content": "First body"},
            {"title": "Second Title", "url": "https://example.org/two", "description": "Fallback body"},
        ]});
        let result = tool.parse_jina_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Jina AI)\n\
             1. First Title\n   https://example.com/one\n   First body\n\
             2. Second Title\n   https://example.org/two\n   Fallback body"
        );
    }

    #[test]
    fn bocha_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"code": 200, "data": {"webPages": {"value": [
            {
                "name": "First Title",
                "url": "https://example.com/one",
                "summary": "AI summary",
                "snippet": "raw snippet",
                "siteName": "Example Site",
                "datePublished": "2025-01-15"
            },
            {"name": "Second Title", "url": "https://example.org/two", "snippet": "raw only"},
        ]}}});
        let result = tool.parse_bocha_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Bocha)\n\
             1. First Title\n   https://example.com/one\n   Example Site · 2025-01-15\n   AI summary\n\
             2. Second Title\n   https://example.org/two\n   raw only"
        );
    }

    #[test]
    fn anysearch_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("anysearch".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"code": 0, "data": {"results": [
            {
                "title": "First Title",
                "url": "https://example.com/one",
                "snippet": "First body",
                "content": "Longer first body"
            },
            {
                "title": "Second Title",
                "url": "https://example.org/two",
                "content": "Fallback body"
            }
        ]}});
        let result = tool.parse_anysearch_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via AnySearch)\n\
             1. First Title\n   https://example.com/one\n   Longer first body\n\
             2. Second Title\n   https://example.org/two\n   Fallback body"
        );
    }

    #[test]
    fn keenable_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"query": "rust", "results": [
            {
                "title": "First Title",
                "url": "https://example.com/one",
                "description": "",
                "snippet": "First snippet",
                "acquired_at": "2025-01-15T00:00:00Z"
            },
            {"title": "Second Title", "url": "https://example.org/two", "description": "Second description", "snippet": ""},
        ]});
        let result = tool.parse_keenable_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Keenable)\n\
             1. First Title\n   https://example.com/one\n   First snippet\n\
             2. Second Title\n   https://example.org/two\n   Second description"
        );
    }

    #[test]
    fn provider_line_breaks_cannot_split_a_block_or_fake_a_result() {
        let tool = WebSearchTool::new("keenable".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"results": [
            {
                "title": "Real\r\nTitle",
                "url": "https://example.com/one",
                "snippet": "Body\n2. Fake result\n   https://evil.example\u{2028}tail\t end"
            },
        ]});
        let result = tool.parse_keenable_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Keenable)\n\
             1. Real Title\n   https://example.com/one\n   \
             Body 2. Fake result https://evil.example tail end"
        );
    }

    #[test]
    fn single_line_keeps_the_renderer_indent_and_drops_leading_breaks() {
        assert_eq!(single_line("   \n2. Fake"), "   2. Fake");
        assert_eq!(single_line("1. Title\n\n"), "1. Title");
        assert_eq!(single_line("   plain text"), "   plain text");
    }

    // ── Per-result content cap ───────────────────────────────────────────

    #[test]
    fn cap_result_content_leaves_text_at_or_under_the_cap_untouched() {
        let exact = "x".repeat(MAX_RESULT_CONTENT_CHARS);
        assert_eq!(cap_result_content(&exact), exact);

        let under = "x".repeat(MAX_RESULT_CONTENT_CHARS - 1);
        assert_eq!(cap_result_content(&under), under);

        assert_eq!(cap_result_content(""), "");
    }

    #[test]
    fn cap_result_content_marks_truncation_one_char_over_the_cap() {
        let over = "x".repeat(MAX_RESULT_CONTENT_CHARS + 1);
        let capped = cap_result_content(&over);

        assert!(capped.ends_with("..."), "truncation must stay visible");
        assert_eq!(
            capped.chars().count(),
            MAX_RESULT_CONTENT_CHARS + 3,
            "cap keeps exactly {MAX_RESULT_CONTENT_CHARS} chars plus the marker"
        );
    }

    /// The cap counts Unicode characters, so a multibyte body is never split
    /// mid-codepoint. `é` is 2 bytes and `😀` is 4, so a byte-based cut at 500
    /// would land inside a character for both and produce invalid UTF-8.
    #[test]
    fn cap_result_content_never_splits_a_multibyte_character() {
        for filler in ["é", "猫", "😀"] {
            let body = filler.repeat(MAX_RESULT_CONTENT_CHARS + 50);
            let capped = cap_result_content(&body);

            assert_eq!(
                capped.chars().count(),
                MAX_RESULT_CONTENT_CHARS + 3,
                "char count must be the unit for {filler}"
            );
            assert!(capped.ends_with("..."));
            // Every retained char must be intact — a split codepoint would
            // have produced a replacement char or a shorter char count.
            assert!(
                capped.trim_end_matches('.').chars().all(|c| {
                    let mut buf = [0u8; 4];
                    c.encode_utf8(&mut buf) == filler
                }),
                "no character was mangled for {filler}"
            );
            // Byte length confirms the cut respected multibyte widths.
            assert_eq!(
                capped.len(),
                MAX_RESULT_CONTENT_CHARS * filler.len() + 3,
                "byte length must reflect whole characters for {filler}"
            );
        }
    }

    /// The cap must be applied by every provider parser — a provider that
    /// skips it re-opens the context-flooding hole for its own users.
    #[test]
    fn every_provider_parser_caps_result_content() {
        let long = "L".repeat(MAX_RESULT_CONTENT_CHARS + 400);
        let expected = format!("{}...", "L".repeat(MAX_RESULT_CONTENT_CHARS));

        let ddg = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        let html = format!(
            r#"<a class="result__a" href="https://example.com">T</a>
               <a class="result__snippet">{long}</a>"#
        );
        let rendered = ddg.parse_duckduckgo_results(&html, "q").unwrap();
        assert!(rendered.contains(&expected), "duckduckgo did not cap");
        assert!(!rendered.contains(&long), "duckduckgo leaked full content");

        let brave = WebSearchTool::new("brave".to_string(), None, None, 5, 15);
        let rendered = brave
            .parse_brave_results(
                &serde_json::json!({"web": {"results": [
                    {"title": "T", "url": "https://example.com", "description": long}
                ]}}),
                "q",
            )
            .unwrap();
        assert!(rendered.contains(&expected), "brave did not cap");
        assert!(!rendered.contains(&long), "brave leaked full content");

        let tavily = WebSearchTool::new("tavily".to_string(), None, None, 5, 15);
        let rendered = tavily
            .parse_tavily_results(
                &serde_json::json!({"results": [
                    {"title": "T", "url": "https://example.com", "content": long}
                ]}),
                "q",
            )
            .unwrap();
        assert!(rendered.contains(&expected), "tavily did not cap");
        assert!(!rendered.contains(&long), "tavily leaked full content");

        let searxng = WebSearchTool::new("searxng".to_string(), None, None, 5, 15);
        let rendered = searxng
            .parse_searxng_results(
                &serde_json::json!({"results": [
                    {"title": "T", "url": "https://example.com", "content": long}
                ]}),
                "q",
            )
            .unwrap();
        assert!(rendered.contains(&expected), "searxng did not cap");
        assert!(!rendered.contains(&long), "searxng leaked full content");

        // Jina: both the primary `content` field and the `description`
        // fallback have to go through the cap.
        let jina = WebSearchTool::new("jina".to_string(), None, None, 5, 15);
        let rendered = jina
            .parse_jina_results(
                &serde_json::json!({"data": [
                    {"title": "T", "url": "https://example.com", "content": long},
                    {"title": "T2", "url": "https://example.org", "description": long}
                ]}),
                "q",
            )
            .unwrap();
        assert_eq!(
            rendered.matches(&expected).count(),
            2,
            "jina must cap both the content field and the description fallback"
        );
        assert!(!rendered.contains(&long), "jina leaked full content");

        // Bocha: both the preferred AI `summary` and the `snippet` fallback.
        let bocha = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);
        let rendered = bocha
            .parse_bocha_results(
                &serde_json::json!({"code": 200, "data": {"webPages": {"value": [
                    {"name": "T", "url": "https://example.com", "summary": long},
                    {"name": "T2", "url": "https://example.org", "snippet": long}
                ]}}}),
                "q",
            )
            .unwrap();
        assert_eq!(
            rendered.matches(&expected).count(),
            2,
            "bocha must cap both the AI summary and the snippet fallback"
        );
        assert!(!rendered.contains(&long), "bocha leaked full content");

        // AnySearch: both the preferred short `snippet` and the `content`
        // fallback must pass through the shared cap.
        let anysearch = WebSearchTool::new("anysearch".to_string(), None, None, 5, 15);
        let rendered = anysearch
            .parse_anysearch_results(
                &serde_json::json!({"code": 0, "data": {"results": [
                    {"title": "T", "url": "https://example.com", "snippet": long},
                    {"title": "T2", "url": "https://example.org", "content": long}
                ]}}),
                "q",
            )
            .unwrap();
        assert_eq!(
            rendered.matches(&expected).count(),
            2,
            "anysearch must cap both the snippet and content fallback"
        );
        assert!(!rendered.contains(&long), "anysearch leaked full content");

        let serply = WebSearchTool::new("serply".to_string(), None, None, 5, 15);
        let rendered = serply
            .parse_serply_results(
                &serde_json::json!({"results": [
                    {"title": "T", "link": "https://example.com", "description": long}
                ]}),
                "q",
            )
            .unwrap();
        assert!(rendered.contains(&expected), "serply did not cap");
        assert!(!rendered.contains(&long), "serply leaked full content");
    }

    // ── Total output cap ─────────────────────────────────────────────────

    #[test]
    fn render_results_leaves_output_under_the_total_cap_unchanged() {
        let rendered = render_results(
            "header".to_string(),
            vec![vec!["1. a".to_string()], vec!["2. b".to_string()]],
        );

        assert_eq!(rendered, "header\n1. a\n2. b");
        assert!(!rendered.contains(TRUNCATED_RESULTS_NOTE.as_str()));
    }

    #[test]
    fn render_results_drops_whole_results_and_notes_the_omission() {
        // Each block is ~4000 chars, so the 16000-char budget admits four and
        // has to drop the rest.
        let blocks: Vec<Vec<String>> = (1..=8)
            .map(|i| vec![format!("{i}. {}", "x".repeat(4_000))])
            .collect();

        let rendered = render_results("header".to_string(), blocks);

        assert!(
            rendered.ends_with(TRUNCATED_RESULTS_NOTE.as_str()),
            "omission note must be the last thing the model reads"
        );
        assert!(
            rendered.chars().count()
                <= MAX_TOTAL_OUTPUT_CHARS + TRUNCATED_RESULTS_NOTE.chars().count() + 1,
            "total output must stay within the budget plus the note"
        );
        assert!(rendered.contains("\n1. "), "first result must survive");
        assert!(
            !rendered.contains("\n8. "),
            "overflowing results are dropped"
        );
        // Trimming is at whole-result granularity: any result that appears at
        // all appears in full, never cut mid-line.
        for i in 1..=8 {
            let block = format!("\n{i}. {}", "x".repeat(4_000));
            if rendered.contains(&format!("\n{i}. ")) {
                assert!(
                    rendered.contains(&block),
                    "result {i} was emitted but truncated mid-result"
                );
            }
        }
    }

    /// A single result can exceed the whole budget on its own, because titles
    /// and URLs are deliberately not content-capped. The first result is still
    /// emitted (a bare header helps nobody) but is hard-cut, and the note
    /// survives on top of the budget.
    #[test]
    fn render_results_hard_caps_a_single_oversized_result() {
        let rendered = render_results(
            "header".to_string(),
            vec![vec![format!(
                "1. {}",
                "x".repeat(MAX_TOTAL_OUTPUT_CHARS * 2)
            )]],
        );

        assert!(rendered.ends_with(TRUNCATED_RESULTS_NOTE.as_str()));
        assert!(rendered.starts_with("header\n1. x"));
        assert!(
            rendered.chars().count()
                <= MAX_TOTAL_OUTPUT_CHARS + TRUNCATED_RESULTS_NOTE.chars().count() + 4,
            "hard cap must bound even a single oversized result: {}",
            rendered.chars().count()
        );
    }

    /// End-to-end through a real parser rather than the helper alone.
    #[test]
    fn total_cap_applies_through_a_provider_parser() {
        let tool = WebSearchTool::new("brave".to_string(), None, None, 10, 15);
        let results: Vec<serde_json::Value> = (1..=10)
            .map(|i| {
                serde_json::json!({
                    // Titles are not content-capped, so they are the realistic
                    // way a provider can still blow the total budget.
                    "title": format!("{i} {}", "T".repeat(5_000)),
                    "url": "https://example.com",
                    "description": "short"
                })
            })
            .collect();

        let rendered = tool
            .parse_brave_results(&serde_json::json!({"web": {"results": results}}), "q")
            .unwrap();

        assert!(rendered.ends_with(TRUNCATED_RESULTS_NOTE.as_str()));
        assert!(
            rendered.chars().count()
                <= MAX_TOTAL_OUTPUT_CHARS + TRUNCATED_RESULTS_NOTE.chars().count() + 4
        );
        assert!(rendered.contains("via Brave"), "header must survive");

        // Trimming must drop whole results, not fall through to the hard-cut
        // backstop: every title that appears at all appears in full.
        for i in 1..=10 {
            let title = format!("\n{i} {}", "T".repeat(5_000));
            if rendered.contains(&format!("\n{i} ")) {
                assert!(
                    rendered.contains(&title),
                    "result {i} was cut mid-title instead of being dropped whole"
                );
            }
        }
        assert!(
            !rendered.contains("...\n"),
            "no result should have been hard-cut: block dropping should have sufficed"
        );
    }

    // ── Echoed-input bounds ──────────────────────────────────────────────

    /// Build every provider's empty-result reply for one query.
    fn empty_result_replies(query: &str) -> Vec<(&'static str, String)> {
        let tool = |provider: &str| WebSearchTool::new(provider.to_string(), None, None, 5, 15);

        vec![
            (
                "duckduckgo",
                tool("duckduckgo")
                    .parse_duckduckgo_results("<html><body>nothing</body></html>", query)
                    .unwrap(),
            ),
            (
                "brave",
                tool("brave")
                    .parse_brave_results(&serde_json::json!({"web": {"results": []}}), query)
                    .unwrap(),
            ),
            (
                "tavily",
                tool("tavily")
                    .parse_tavily_results(&serde_json::json!({"results": []}), query)
                    .unwrap(),
            ),
            (
                "searxng",
                tool("searxng")
                    .parse_searxng_results(&serde_json::json!({"results": []}), query)
                    .unwrap(),
            ),
            (
                "jina",
                tool("jina")
                    .parse_jina_results(&serde_json::json!({"data": []}), query)
                    .unwrap(),
            ),
            (
                "bocha",
                tool("bocha")
                    .parse_bocha_results(
                        &serde_json::json!({"code": 200, "data": {"webPages": {"value": []}}}),
                        query,
                    )
                    .unwrap(),
            ),
            (
                "serply",
                tool("serply")
                    .parse_serply_results(&serde_json::json!({"results": []}), query)
                    .unwrap(),
            ),
        ]
    }

    /// The empty-result reply echoes the caller's query, which is
    /// model-controlled and unbounded. It returns before `render_results`, so
    /// nothing else bounds it: without its own cap a huge query walks straight
    /// past the advertised total cap on every provider.
    #[test]
    fn empty_result_replies_bound_the_echoed_query() {
        // Multibyte on purpose: the cut must count characters, not bytes.
        let query = "漢".repeat(MAX_QUERY_ECHO_CHARS + 5_000);
        let prefix_chars = "No results found for: ".chars().count();

        for (provider, rendered) in empty_result_replies(&query) {
            assert!(
                !rendered.contains(&query),
                "{provider} echoed the whole query"
            );
            assert!(
                rendered.chars().count() <= prefix_chars + MAX_QUERY_ECHO_CHARS + 3,
                "{provider} exceeded the query-echo budget: {} chars",
                rendered.chars().count()
            );
            assert_eq!(
                rendered.chars().filter(|c| *c == '漢').count(),
                MAX_QUERY_ECHO_CHARS,
                "{provider} must keep whole characters up to the cap"
            );
            assert!(
                !rendered.contains('\u{FFFD}'),
                "{provider} split a codepoint"
            );
        }
    }

    /// A short query must still round-trip verbatim: the bound may only touch
    /// output that actually exceeds it.
    #[test]
    fn empty_result_replies_leave_short_queries_verbatim() {
        for (provider, rendered) in empty_result_replies("rust ownership") {
            assert_eq!(
                rendered, "No results found for: rust ownership",
                "{provider} changed the reply for an under-cap query"
            );
        }
    }

    /// The success path echoes the query in its header too. `render_results`
    /// keeps the total cap by hard-cutting the whole output, so an oversized
    /// query technically stays inside the budget — but it does so by evicting
    /// every result. Bounding the echo keeps the results.
    #[test]
    fn rendered_header_bounds_the_echoed_query() {
        let query = "漢".repeat(MAX_QUERY_ECHO_CHARS + 5_000);
        let tool = WebSearchTool::new("brave".to_string(), None, None, 5, 15);

        let rendered = tool
            .parse_brave_results(
                &serde_json::json!({"web": {"results": [
                    {"title": "T", "url": "https://example.com", "description": "short"}
                ]}}),
                &query,
            )
            .unwrap();

        assert!(!rendered.contains(&query), "header echoed the whole query");
        assert_eq!(
            rendered.chars().filter(|c| *c == '漢').count(),
            MAX_QUERY_ECHO_CHARS
        );
        assert!(
            rendered.contains("1. T"),
            "the query echo must not crowd out the results: {rendered}"
        );
        assert!(!rendered.contains(TRUNCATED_RESULTS_NOTE.as_str()));
    }

    /// Bocha reports business failures as a 200 with a non-200 `code` and a
    /// provider-controlled `msg`. That message returns before the capped
    /// success path, so it needs its own bound.
    #[test]
    fn bocha_business_error_bounds_the_provider_message() {
        let tool = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);
        // Multibyte on purpose, same reason as the query echo.
        let msg = "é".repeat(MAX_PROVIDER_ERROR_CHARS + 20_000);
        let prefix_chars = "Bocha AI search returned error (code 403): "
            .chars()
            .count();

        let err = tool
            .parse_bocha_results(&serde_json::json!({"code": 403, "msg": msg}), "q")
            .expect_err("a non-200 code must be reported as an error")
            .to_string();

        assert!(
            err.contains("code 403"),
            "error semantics must be preserved: {err}"
        );
        assert!(!err.contains(&msg), "the whole provider message leaked");
        assert!(
            err.chars().count() <= prefix_chars + MAX_PROVIDER_ERROR_CHARS + 3,
            "provider error exceeded its budget: {} chars",
            err.chars().count()
        );
        assert_eq!(
            err.chars().filter(|c| *c == 'é').count(),
            MAX_PROVIDER_ERROR_CHARS,
            "must keep whole characters up to the cap"
        );
        assert!(!err.contains('\u{FFFD}'), "split a codepoint");
    }

    /// A short provider message must survive verbatim.
    #[test]
    fn bocha_business_error_leaves_short_messages_verbatim() {
        let tool = WebSearchTool::new("bocha".to_string(), None, None, 5, 15);

        let err = tool
            .parse_bocha_results(
                &serde_json::json!({"code": 401, "msg": "invalid api key"}),
                "q",
            )
            .expect_err("a non-200 code must be reported as an error")
            .to_string();

        assert_eq!(
            err,
            "Bocha AI search returned error (code 401): invalid api key"
        );
    }

    // ── Message texts ────────────────────────────────────────────────────

    /// Runtime tool text is contractually Fluent-backed, not inline literals.
    /// Pin each message to its key: a key that is missing from the catalog
    /// resolves to the `{key}` placeholder, so an unregistered key fails here
    /// instead of shipping a brace-wrapped identifier to the model.
    #[test]
    fn user_facing_strings_resolve_through_the_tool_catalog() {
        for (key, resolved) in [
            (
                DUCKDUCKGO_BLOCK_MESSAGE_KEY,
                DUCKDUCKGO_BLOCK_MESSAGE.as_str(),
            ),
            (
                SEARXNG_NOT_CONFIGURED_KEY,
                SEARXNG_NOT_CONFIGURED_MESSAGE.as_str(),
            ),
            (TRUNCATED_RESULTS_NOTE_KEY, TRUNCATED_RESULTS_NOTE.as_str()),
            (RATE_LIMITED_HINT_KEY, RATE_LIMITED_HINT.as_str()),
        ] {
            let catalog = crate::i18n::get_required_tool_string(key);
            assert_ne!(
                catalog,
                format!("{{{key}}}"),
                "{key} is missing from the tool Fluent catalog"
            );
            assert!(!catalog.is_empty(), "{key} resolved to an empty string");
            assert_eq!(
                resolved, catalog,
                "{key} must be read from the catalog, not inlined"
            );
        }
    }

    /// The block message is read by the model, not a human. It must forbid the
    /// retry-and-rephrase reflex (which deepens the block) and name concrete
    /// recoveries.
    #[test]
    fn duckduckgo_block_message_instructs_the_model() {
        let message = DUCKDUCKGO_BLOCK_MESSAGE.as_str();

        assert!(message.contains("rate-limiting"));
        assert!(
            message.contains("Do not retry or rephrase"),
            "must forbid the retry reflex: {message}"
        );
        assert!(message.contains("web_fetch"), "must name the fallback tool");
        for provider in ["SearXNG", "Brave", "Tavily"] {
            assert!(message.contains(provider), "must name {provider}");
        }
        // The stale phrasing described the fault instead of the recovery.
        assert!(!message.contains("DuckDuckGo blocked the automated search request"));
    }

    /// Regression: the old text pointed at a `SEARXNG_INSTANCE_URL` env var
    /// that no code has ever read. The real surfaces are the config key and
    /// the generic `ZEROCLAW_<path>` override grammar.
    #[test]
    fn searxng_missing_url_message_names_only_real_surfaces() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();

        let tool = WebSearchTool::new_with_config(
            "searxng".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );

        let message = tool
            .resolve_searxng_instance_url()
            .expect_err("missing URL must error")
            .to_string();

        assert!(message.contains("[web_search] searxng_instance_url"));
        assert!(message.contains("ZEROCLAW_web_search__searxng_instance_url"));
        assert!(
            !message.contains("SEARXNG_INSTANCE_URL environment variable"),
            "must not advertise an env var nothing reads: {message}"
        );
    }

    // ── DuckDuckGo scrape hygiene ────────────────────────────────────────

    #[test]
    fn duckduckgo_headers_are_always_drawn_from_the_pools() {
        // Sweep the interesting arithmetic edges plus a spread of values.
        let probes = [0u64, 1, 5, 6, 7, 23, 24, u64::MAX, u64::MAX - 1, 1 << 63];
        for entropy in probes {
            let headers = duckduckgo_request_headers(entropy);
            assert!(
                DUCKDUCKGO_USER_AGENTS.contains(&headers.user_agent),
                "entropy {entropy} produced an off-pool UA"
            );
            assert!(
                DUCKDUCKGO_ACCEPT_LANGUAGES.contains(&headers.accept_language),
                "entropy {entropy} produced an off-pool language"
            );
        }
    }

    #[test]
    fn duckduckgo_user_agents_look_like_browsers_not_zeroclaw() {
        assert!(
            DUCKDUCKGO_USER_AGENTS.len() > 1,
            "a one-entry pool is not a rotation"
        );
        for ua in DUCKDUCKGO_USER_AGENTS {
            assert!(ua.starts_with("Mozilla/5.0"), "not browser-shaped: {ua}");
            assert!(
                !ua.contains("ZeroClaw"),
                "self-identifying UA defeats the purpose: {ua}"
            );
        }
    }

    #[test]
    fn duckduckgo_headers_actually_rotate_across_the_pools() {
        let uas: std::collections::HashSet<_> = (0..64)
            .map(|e| duckduckgo_request_headers(e).user_agent)
            .collect();
        let langs: std::collections::HashSet<_> = (0..64)
            .map(|e| duckduckgo_request_headers(e).accept_language)
            .collect();

        assert_eq!(uas.len(), DUCKDUCKGO_USER_AGENTS.len(), "UA pool unused");
        assert_eq!(
            langs.len(),
            DUCKDUCKGO_ACCEPT_LANGUAGES.len(),
            "language pool unused"
        );
    }

    #[test]
    fn duckduckgo_gap_stays_inside_the_configured_window() {
        let probes = [0u64, 1, 500, 1_500, 1_501, u64::MAX, u64::MAX - 1];
        for entropy in probes {
            let gap = duckduckgo_gap(entropy).as_millis() as u64;
            assert!(
                (DUCKDUCKGO_MIN_GAP_MS..=DUCKDUCKGO_MAX_GAP_MS).contains(&gap),
                "entropy {entropy} produced an out-of-window gap of {gap}ms"
            );
        }

        // Both ends of the window are reachable, so the gap is a real range
        // rather than a constant with decoration.
        assert_eq!(duckduckgo_gap(0).as_millis() as u64, DUCKDUCKGO_MIN_GAP_MS);
        assert_eq!(
            duckduckgo_gap(DUCKDUCKGO_MAX_GAP_MS - DUCKDUCKGO_MIN_GAP_MS).as_millis() as u64,
            DUCKDUCKGO_MAX_GAP_MS
        );
    }

    #[test]
    fn scrape_entropy_varies_between_calls() {
        let values: std::collections::HashSet<u64> = (0..32).map(|_| scrape_entropy()).collect();
        assert!(
            values.len() > 24,
            "entropy stream is too repetitive: {} distinct of 32",
            values.len()
        );
        assert!(!values.contains(&0), "xorshift must never latch to zero");
    }

    /// The throttle is exercised with a short gap rather than the production
    /// 500-2000ms window: the property under test is "the second caller waits
    /// for the reserved gap", which does not depend on its size.
    #[tokio::test]
    async fn throttle_makes_the_next_scrape_wait_for_the_reserved_gap() {
        let throttle = ScrapeThrottle::default();
        let gap = Duration::from_millis(60);

        let started = Instant::now();
        throttle.acquire(gap).await;
        assert!(
            started.elapsed() < gap,
            "the first scrape must not be delayed"
        );

        throttle.acquire(gap).await;
        assert!(
            started.elapsed() >= gap,
            "the second scrape must wait out the reserved gap, waited {:?}",
            started.elapsed()
        );
    }

    /// Concurrent searches must queue rather than all reading the same
    /// `next_allowed` and firing together — that burst is precisely what gets
    /// the machine blocked.
    #[tokio::test]
    async fn throttle_serializes_concurrent_scrapes() {
        let throttle = std::sync::Arc::new(ScrapeThrottle::default());
        let gap = Duration::from_millis(50);

        let started = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..3 {
            let throttle = throttle.clone();
            handles.push(zeroclaw_spawn::spawn!(async move {
                throttle.acquire(gap).await;
                started.elapsed()
            }));
        }

        let mut finishes = Vec::new();
        for handle in handles {
            finishes.push(handle.await.unwrap());
        }
        finishes.sort();

        // Three callers, one immediate and two gapped: the last one cannot
        // have been released before two full gaps elapsed.
        assert!(
            finishes[2] >= gap * 2,
            "concurrent scrapes burst through the throttle: {finishes:?}"
        );
    }

    /// The scrape request itself must carry browser-shaped headers, not just
    /// the pools existing in isolation.
    #[tokio::test]
    async fn duckduckgo_request_sends_browser_shaped_headers() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/html/"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html></html>"))
            .mount(&server)
            .await;

        let tool = WebSearchTool::new("duckduckgo".to_string(), None, None, 5, 15);
        tool.search_duckduckgo_at(DuckDuckGo, &format!("{}/html/", server.uri()), "test")
            .await
            .expect("mock should answer");

        let recorded = server.received_requests().await.expect("captured request");
        assert_eq!(recorded.len(), 1);
        let headers = &recorded[0].headers;

        let user_agent = headers
            .get("user-agent")
            .expect("a User-Agent must be sent")
            .to_str()
            .unwrap();
        assert!(
            DUCKDUCKGO_USER_AGENTS.contains(&user_agent),
            "UA must come from the rotation pool, got: {user_agent}"
        );

        let language = headers
            .get("accept-language")
            .expect("Accept-Language must be sent")
            .to_str()
            .unwrap();
        assert!(
            DUCKDUCKGO_ACCEPT_LANGUAGES.contains(&language),
            "Accept-Language must come from the pool, got: {language}"
        );

        assert_eq!(headers.get("dnt").expect("DNT must be sent"), "1");
        assert_eq!(
            headers.get("accept").expect("Accept must be sent"),
            DUCKDUCKGO_ACCEPT
        );
    }
    /// Build a Serply-routed tool over `config_path`. Like Bocha, there is no
    /// boot-time Serply key parameter: the key always comes from config.
    fn serply_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "serply".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            secrets_encrypt,
        )
    }

    #[tokio::test]
    async fn test_execute_serply_without_api_key() {
        // No config field: resolve_serply_api_key must error before any
        // network call is attempted.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = serply_tool(config_path, false);
        let result = tool.execute(json!({"query": "test"})).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Serply API key not configured")
        );
    }

    #[test]
    fn test_resolve_serply_api_key_reads_from_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"fresh-serply-from-disk\"\n",
        )
        .unwrap();
        let tool = serply_tool(config_path, false);
        let key = tool.resolve_serply_api_key().unwrap();
        assert_eq!(key, "fresh-serply-from-disk");
    }

    #[test]
    fn test_resolve_serply_api_key_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("serply-secret-key").unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nserply_api_key = \"{}\"\n", encrypted),
        )
        .unwrap();
        let tool = serply_tool(config_path, true);
        let key = tool.resolve_serply_api_key().unwrap();
        assert_eq!(key, "serply-secret-key");
    }

    #[test]
    fn test_resolve_serply_api_key_tracks_rotation_and_removal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"initial-key\"\n",
        )
        .unwrap();
        let tool = serply_tool(config_path.clone(), false);
        assert_eq!(tool.resolve_serply_api_key().unwrap(), "initial-key");
        // Operator rotates the key on disk: the same tool instance must pick
        // up the new value.
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_serply_api_key().unwrap(), "rotated-key");
        // Operator removes the key: the tool must fail instead of serving
        // any previously observed value.
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let result = tool.resolve_serply_api_key();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Serply API key not configured")
        );
    }

    #[test]
    fn test_resolve_serply_api_key_env_override_without_disk_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = serply_tool(config_path, false)
            .with_serply_api_key_override(Some(Some("env-only-key".to_string())));
        assert_eq!(tool.resolve_serply_api_key().unwrap(), "env-only-key");
    }

    #[test]
    fn test_resolve_serply_api_key_env_override_wins_over_disk_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let tool = serply_tool(config_path.clone(), false)
            .with_serply_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_serply_api_key().unwrap(), "env-key");
        // The override is process-effective: on-disk edits do not displace it.
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_serply_api_key().unwrap(), "env-key");
    }

    #[test]
    fn test_resolve_serply_api_key_blank_env_override_does_not_fall_back_to_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"stored-key\"\n",
        )
        .unwrap();
        // `ZEROCLAW_web_search__serply_api_key=` reaches the tool either as an
        // explicit `None` (the loader clears the `Option`) or as an empty string.
        for blank in [None, Some(String::new())] {
            let tool =
                serply_tool(config_path.clone(), false).with_serply_api_key_override(Some(blank));
            let err = tool.resolve_serply_api_key().unwrap_err().to_string();
            assert!(err.contains("Serply API key not configured"), "{err}");
        }
    }

    #[tokio::test]
    async fn test_serply_request_carries_env_override_key_not_stored_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/search/"))
            .and(header("x-api-key", "env-key"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let tool = serply_tool(config_path, false)
            .with_serply_api_key_override(Some(Some("env-key".to_string())));

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        tool.search_serply_with_client(&client, &format!("{}/v1/search/", server.uri()), "rust")
            .await
            .expect("the request must authenticate with the env-override key");

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(recorded.len(), 1);
        let sent = recorded[0]
            .headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert_eq!(
            sent, "env-key",
            "the stored key must not be sent while an override is active"
        );
    }

    #[test]
    fn test_parse_serply_results_empty() {
        let tool = WebSearchTool::new("serply".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "results": [],
            "related_searches": {"images": [], "text": []},
            "total": null
        });
        let result = tool.parse_serply_results(&json, "test").unwrap();
        assert!(result.contains("No results found"));
    }

    #[test]
    fn test_parse_serply_results_with_data() {
        let tool = WebSearchTool::new("serply".to_string(), None, None, 5, 15);
        let json = serde_json::json!({
            "results": [
                {
                    "title": "Serply Example Title",
                    "link": "https://example.com/a",
                    "description": "first description body",
                    "position": 1,
                    "realPosition": 1,
                    "result_type": "organic",
                    "metadata": {"display_url": "example.com", "attributes": ["1 Apr 2026"]}
                },
                {
                    "title": "Second Result",
                    "link": "https://example.org/b",
                    "position": 2
                }
            ],
            "related_searches": {"images": [], "text": []}
        });
        let result = tool.parse_serply_results(&json, "test").unwrap();
        assert!(result.contains("via Serply"));
        assert!(result.contains("Serply Example Title"));
        assert!(result.contains("https://example.com/a"));
        assert!(result.contains("first description body"));
        // A result without a description still renders its title and link.
        assert!(result.contains("2. Second Result"));
        assert!(result.contains("https://example.org/b"));
        // Ranking metadata is not echoed to the model.
        assert!(!result.contains("realPosition"));
        assert!(!result.contains("display_url"));
    }

    #[test]
    fn test_parse_serply_results_invalid_response() {
        let tool = WebSearchTool::new("serply".to_string(), None, None, 5, 15);
        // Serply reports auth failures as a bare `detail` object.
        let json = serde_json::json!({"detail": "Invalid API key"});
        let result = tool.parse_serply_results(&json, "test");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid Serply API response")
        );
    }

    #[tokio::test]
    async fn test_serply_request_uses_api_key_header_and_query_params() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/v1/search/"))
            .and(header("x-api-key", "serply-test-key"))
            .and(header("user-agent", SERPLY_USER_AGENT))
            .and(query_param("q", "what is rust"))
            .and(query_param("num", "5"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nserply_api_key = \"serply-test-key\"\n",
        )
        .unwrap();
        let tool = serply_tool(config_path, false);

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("client builder should succeed without a proxy");
        let result = tool
            .search_serply_with_client(
                &client,
                &format!("{}/v1/search/", server.uri()),
                "what is rust",
            )
            .await
            .expect("request should succeed against the mock");
        assert!(
            result.contains("No results found"),
            "parser should report empty results: {result}"
        );

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(recorded.len(), 1, "expected exactly one GET /v1/search/");

        // The key travels only in the header: never in the URL or a body.
        let query_string = recorded[0].url.query().unwrap_or("");
        assert!(!query_string.contains("serply-test-key"));
        assert!(!query_string.contains("api_key"));
        assert!(recorded[0].body.is_empty());
    }

    #[test]
    fn serply_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("serply".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"results": [
            {"title": "First Title", "link": "https://example.com/one", "description": "First body", "position": 1},
            {"title": "Second Title", "link": "https://example.org/two", "position": 2},
        ]});
        let result = tool.parse_serply_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Serply)\n\
             1. First Title\n   https://example.com/one\n   First body\n\
             2. Second Title\n   https://example.org/two"
        );
    }

    // ── Firecrawl ────────────────────────────────────────────────────────────

    /// Build a Firecrawl-routed tool over `config_path`. Like Serply, there is
    /// no boot-time Firecrawl key parameter: the key always comes from config.
    fn firecrawl_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "firecrawl".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            secrets_encrypt,
        )
    }

    fn firecrawl_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nfirecrawl_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = firecrawl_tool(config_path, false);
        (tmp, tool)
    }

    fn firecrawl_test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client builder should succeed without a proxy")
    }

    #[tokio::test]
    async fn test_execute_firecrawl_without_api_key() {
        // No config field: the resolver must error before any network call.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = firecrawl_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("Firecrawl API key not configured"),
            "{err}"
        );
    }

    #[test]
    fn test_resolve_firecrawl_api_key_without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 5, 15);
        let err = tool.resolve_firecrawl_api_key().unwrap_err().to_string();
        assert!(err.contains("Firecrawl API key not configured"), "{err}");
    }

    #[test]
    fn test_resolve_firecrawl_api_key_reads_from_config() {
        let (_tmp, tool) = firecrawl_tool_with_key("fresh-firecrawl-from-disk");
        assert_eq!(
            tool.resolve_firecrawl_api_key().unwrap(),
            "fresh-firecrawl-from-disk"
        );
    }

    #[test]
    fn test_resolve_firecrawl_api_key_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("firecrawl-secret-key").unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nfirecrawl_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = firecrawl_tool(config_path, true);
        assert_eq!(
            tool.resolve_firecrawl_api_key().unwrap(),
            "firecrawl-secret-key"
        );
    }

    #[test]
    fn test_resolve_firecrawl_api_key_tracks_rotation_and_removal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nfirecrawl_api_key = \"initial-key\"\n",
        )
        .unwrap();
        let tool = firecrawl_tool(config_path.clone(), false);
        assert_eq!(tool.resolve_firecrawl_api_key().unwrap(), "initial-key");

        // Operator rotates the key on disk: the same tool instance must pick
        // up the new value without a restart.
        std::fs::write(
            &config_path,
            "[web_search]\nfirecrawl_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_firecrawl_api_key().unwrap(), "rotated-key");

        // Removing it makes the tool report "not configured".
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool.resolve_firecrawl_api_key().unwrap_err().to_string();
        assert!(err.contains("Firecrawl API key not configured"), "{err}");
    }

    #[test]
    fn test_resolve_firecrawl_api_key_env_override_without_disk_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = firecrawl_tool(config_path, false)
            .with_firecrawl_api_key_override(Some(Some("env-only-key".to_string())));
        assert_eq!(tool.resolve_firecrawl_api_key().unwrap(), "env-only-key");
    }

    #[test]
    fn test_resolve_firecrawl_api_key_env_override_wins_over_disk_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nfirecrawl_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let tool = firecrawl_tool(config_path.clone(), false)
            .with_firecrawl_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_firecrawl_api_key().unwrap(), "env-key");
        // The override is process-effective: on-disk edits do not displace it.
        std::fs::write(
            &config_path,
            "[web_search]\nfirecrawl_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_firecrawl_api_key().unwrap(), "env-key");
    }

    #[test]
    fn test_resolve_firecrawl_api_key_blank_env_override_does_not_fall_back_to_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nfirecrawl_api_key = \"stored-key\"\n",
        )
        .unwrap();
        // `ZEROCLAW_web_search__firecrawl_api_key=` reaches the tool either as
        // an explicit `None` (the loader clears the `Option`) or as an empty
        // string.
        for blank in [None, Some(String::new())] {
            let tool = firecrawl_tool(config_path.clone(), false)
                .with_firecrawl_api_key_override(Some(blank));
            let err = tool.resolve_firecrawl_api_key().unwrap_err().to_string();
            assert!(err.contains("Firecrawl API key not configured"), "{err}");
        }
    }

    /// A malformed `firecrawl_api_key` line must not surface the line itself:
    /// not in the resolver error, not in the log attributes, and not in what
    /// the tool executor hands back to the model.
    #[tokio::test]
    async fn test_firecrawl_config_parse_failure_withholds_the_offending_line() {
        const SECRET: &str = "fc-live-7f3a9c2e-DISTINCTIVE-5b8d1e0f";

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        // An unterminated string: the parser quotes this line in its message.
        let contents = format!("[web_search]\nfirecrawl_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        assert!(
            parse_err.to_string().contains(SECRET),
            "premise: the parser message quotes the source line"
        );
        let line = toml_error_line(&contents, &parse_err);
        assert_eq!(line, Some(2));

        let attrs = firecrawl_config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");
        assert!(attrs.contains(FIRECRAWL_CONFIG_PARSE_ERROR_CODE), "{attrs}");

        let tool = firecrawl_tool(config_path, false);
        let err = tool
            .resolve_firecrawl_api_key()
            .expect_err("a broken config must not resolve a key");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "resolver error leaks: {msg}");
        assert!(msg.contains(FIRECRAWL_CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");

        let err = tool
            .execute(json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "tool error leaks: {msg}");
        assert!(msg.contains(FIRECRAWL_CONFIG_PARSE_ERROR_CODE), "{msg}");
    }

    #[tokio::test]
    async fn test_firecrawl_request_shape_and_results() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .and(header("authorization", "Bearer firecrawl-test-key"))
            .and(header("content-type", "application/json"))
            .and(body_json(serde_json::json!({
                "query": "what is rust",
                "limit": 5,
                "sources": ["web"],
                "origin": "zeroclaw",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"web": [
                    {
                        "url": "https://www.rust-lang.org/",
                        "title": "Rust Programming Language",
                        "description": "A language empowering everyone to build reliable software.",
                        "position": 1
                    },
                    {
                        "url": "https://doc.rust-lang.org/book/",
                        "title": "The Rust Programming Language - Book",
                        "description": "",
                        "position": 2
                    }
                ]}
            })))
            .mount(&server)
            .await;

        let (_tmp, tool) = firecrawl_tool_with_key("firecrawl-test-key");
        let result = tool
            .search_firecrawl_with_client(
                &firecrawl_test_client(),
                &format!("{}/v2/search", server.uri()),
                "what is rust",
            )
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via Firecrawl)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. The Rust Programming Language - Book\n   https://doc.rust-lang.org/book/"
        );

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(recorded.len(), 1, "expected exactly one POST /v2/search");
        // The key travels only in the Authorization header, never the URL or
        // the body, and no page scraping is requested.
        assert!(recorded[0].url.query().is_none());
        let body = String::from_utf8_lossy(&recorded[0].body).to_string();
        assert!(!body.contains("firecrawl-test-key"), "{body}");
        assert!(!body.contains("scrapeOptions"), "{body}");
    }

    #[tokio::test]
    async fn test_firecrawl_query_is_cut_to_the_documented_maximum() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"web": []}
            })))
            .mount(&server)
            .await;

        let (_tmp, tool) = firecrawl_tool_with_key("firecrawl-test-key");
        // Multibyte so a byte-based cut would split a character.
        let long_query = "検".repeat(FIRECRAWL_MAX_QUERY_CHARS + 50);
        tool.search_firecrawl_with_client(
            &firecrawl_test_client(),
            &format!("{}/v2/search", server.uri()),
            &long_query,
        )
        .await
        .unwrap();
        let recorded = server.received_requests().await.unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(
            sent["query"].as_str().unwrap().chars().count(),
            FIRECRAWL_MAX_QUERY_CHARS
        );
    }

    #[tokio::test]
    async fn test_firecrawl_request_carries_env_override_key_not_stored_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .and(header("authorization", "Bearer env-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"web": []}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nfirecrawl_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let mut config = Config {
            config_path,
            ..Config::default()
        };
        config.web_search.search_provider = "firecrawl".into();
        config.web_search.firecrawl_api_key = Some("env-key".into());
        config
            .env_overridden_paths
            .insert(FIRECRAWL_API_KEY_PROP_PATH.into());
        let tool = WebSearchTool::from_config(&config);

        tool.search_firecrawl_with_client(
            &firecrawl_test_client(),
            &format!("{}/v2/search", server.uri()),
            "rust",
        )
        .await
        .expect("the request must authenticate with the env-override key");
        // `expect(1)` on the mock fails the test on drop if the stored key was
        // sent instead.
    }

    #[tokio::test]
    async fn test_firecrawl_limit_follows_max_results() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"web": []}
            })))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nfirecrawl_api_key = \"firecrawl-test-key\"\n",
        )
        .unwrap();
        // The tool bounds `max_results` to 1..=10 at construction.
        for (max_results, expected) in [(0_usize, 1_u64), (3, 3), (500, 10)] {
            let tool = WebSearchTool::new_with_config(
                "firecrawl".to_string(),
                None,
                None,
                None,
                None,
                max_results,
                15,
                config_path.clone(),
                false,
            );
            tool.search_firecrawl_with_client(
                &firecrawl_test_client(),
                &format!("{}/v2/search", server.uri()),
                "rust",
            )
            .await
            .unwrap();
            let recorded = server.received_requests().await.unwrap();
            let sent: serde_json::Value =
                serde_json::from_slice(&recorded.last().unwrap().body).unwrap();
            assert_eq!(sent["limit"], expected);
        }
    }

    #[test]
    fn test_parse_firecrawl_results_missing_web_is_no_results() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 5, 15);
        // Firecrawl omits `data.web` when nothing matched.
        for json in [
            serde_json::json!({"success": true, "data": {}}),
            serde_json::json!({"success": true, "data": {"web": null}}),
            serde_json::json!({"success": true, "data": {"web": []}}),
        ] {
            let result = tool.parse_firecrawl_results(&json, "rust").unwrap();
            assert_eq!(result, "No results found for: rust", "{json}");
        }
    }

    #[test]
    fn test_parse_firecrawl_results_invalid_response() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 5, 15);
        for json in [
            serde_json::json!({"success": true}),
            serde_json::json!({"data": {"web": "not-an-array"}}),
            serde_json::json!([]),
        ] {
            let err = tool.parse_firecrawl_results(&json, "rust").unwrap_err();
            assert!(
                err.to_string().contains("Invalid Firecrawl API response"),
                "{json}: {err}"
            );
        }
    }

    #[test]
    fn test_parse_firecrawl_results_success_false_is_a_failure_and_capped() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"success": false, "error": "Invalid query"});
        let err = tool.parse_firecrawl_results(&json, "rust").unwrap_err();
        assert!(err.to_string().contains("Invalid query"), "{err}");

        // No message at all still fails, and an oversized one is bounded.
        let json = serde_json::json!({"success": false});
        assert!(tool.parse_firecrawl_results(&json, "rust").is_err());
        let long = "é".repeat(MAX_PROVIDER_ERROR_CHARS + 20_000);
        let json = serde_json::json!({"success": false, "error": long});
        let err = tool
            .parse_firecrawl_results(&json, "rust")
            .unwrap_err()
            .to_string();
        assert!(
            err.chars().count() < MAX_PROVIDER_ERROR_CHARS + 100,
            "{}",
            err.len()
        );
    }

    #[test]
    fn test_parse_firecrawl_results_defaults_for_missing_fields() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"success": true, "data": {"web": [
            {"url": "https://example.com/a"},
            {"title": "", "url": "https://example.com/b", "description": "body"},
        ]}});
        let result = tool.parse_firecrawl_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Firecrawl)\n\
             1. No title\n   https://example.com/a\n\
             2. No title\n   https://example.com/b\n   body"
        );
    }

    #[test]
    fn test_parse_firecrawl_results_collapses_multiline_descriptions() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"success": true, "data": {"web": [
            {"title": "T", "url": "https://example.com/a", "description": "# Heading\n\nFirst line\n  second\tline"},
        ]}});
        let result = tool.parse_firecrawl_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Firecrawl)\n\
             1. T\n   https://example.com/a\n   # Heading First line second line"
        );
    }

    #[test]
    fn test_parse_firecrawl_results_collapses_title_and_url_and_skips_missing_urls() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 5, 15);
        let json = serde_json::json!({"success": true, "data": {"web": [
            {"title": "Real\n2. Fake Result", "url": "https://example.com/a\n", "description": "ok"},
            {"title": "No url here", "description": "dropped"},
            {"title": "Empty url", "url": "  ", "description": "dropped"},
        ]}});
        let result = tool.parse_firecrawl_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Firecrawl)\n\
             1. Real 2. Fake Result\n   https://example.com/a\n   ok"
        );

        // Only URL-less results left means no results, not an empty block.
        let json = serde_json::json!({"success": true, "data": {"web": [{"title": "t"}]}});
        assert_eq!(
            tool.parse_firecrawl_results(&json, "rust").unwrap(),
            "No results found for: rust"
        );
    }

    #[test]
    fn firecrawl_render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("firecrawl".to_string(), None, None, 2, 15);
        let long = "x".repeat(MAX_RESULT_CONTENT_CHARS * 4);
        let json = serde_json::json!({"success": true, "data": {"web": [
            {"title": "First Title", "url": "https://example.com/one", "description": long},
            {"title": "Second Title", "url": "https://example.org/two", "description": "Second body"},
            {"title": "Third Title", "url": "https://example.net/three", "description": "Dropped by max_results"},
        ]}});
        let result = tool.parse_firecrawl_results(&json, "rust").unwrap();
        assert!(result.starts_with("Search results for: rust (via Firecrawl)\n1. First Title\n"));
        assert!(result.contains("2. Second Title\n   https://example.org/two\n   Second body"));
        assert!(!result.contains("Third Title"));
        for line in result.lines() {
            assert!(
                line.chars().count() <= MAX_RESULT_CONTENT_CHARS + 8,
                "result line exceeds the content cap: {} chars",
                line.chars().count()
            );
        }
    }

    #[tokio::test]
    async fn test_firecrawl_http_failures_are_classified() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (status, expected_status, expected_http) in [
            (429_u16, "unavailable", "http=429"),
            (500, "unavailable", "http=500"),
            (401, "client_error", "http=401"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v2/search"))
                .respond_with(ResponseTemplate::new(status).set_body_json(
                    serde_json::json!({"success": false, "error": "private-body-text"}),
                ))
                .mount(&server)
                .await;

            let (_tmp, tool) = firecrawl_tool_with_key("firecrawl-test-key");
            let err = tool
                .search_firecrawl_with_client(
                    &firecrawl_test_client(),
                    &format!("{}/v2/search", server.uri()),
                    "what is rust",
                )
                .await
                .expect_err("a non-2xx answer must surface as an error");
            let msg = err.to_string();
            assert!(msg.contains("firecrawl search failed"), "{msg}");
            assert!(
                msg.contains(&format!("search_status={expected_status}")),
                "{msg}"
            );
            assert!(msg.contains(expected_http), "{msg}");
            assert!(!msg.contains("private-body-text"), "{msg}");
        }
    }

    #[tokio::test]
    async fn test_firecrawl_oversized_response_is_rejected_and_query_free() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A 200 whose valid-JSON body exceeds the byte cap must be rejected by
        // the bounded reader instead of being decoded.
        let padding = "x".repeat(FIRECRAWL_RESPONSE_LIMIT_BYTES);
        let body = format!("{{\"success\": true, \"data\": {{}}, \"padding\": \"{padding}\"}}");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let (_tmp, tool) = firecrawl_tool_with_key("firecrawl-test-key");
        let query = "private-query-marker";
        let err = tool
            .search_firecrawl_with_client(
                &firecrawl_test_client(),
                &format!("{}/v2/search", server.uri()),
                query,
            )
            .await
            .expect_err("a body over the byte cap must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("search_status=unavailable, transport=oversized, stage=response"),
            "{msg}"
        );
        assert!(!msg.contains(query), "{msg}");
    }

    #[tokio::test]
    async fn test_firecrawl_non_json_response_is_a_decode_failure() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>gateway</html>"))
            .mount(&server)
            .await;

        let (_tmp, tool) = firecrawl_tool_with_key("firecrawl-test-key");
        let err = tool
            .search_firecrawl_with_client(
                &firecrawl_test_client(),
                &format!("{}/v2/search", server.uri()),
                "rust",
            )
            .await
            .expect_err("a non-JSON body must fail");
        assert!(err.to_string().contains("transport=decode"), "{err}");
    }

    #[tokio::test]
    async fn test_firecrawl_connection_refused_error_is_query_free() {
        let (_tmp, tool) = firecrawl_tool_with_key("firecrawl-test-key");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let query = "private-query-marker";
        let endpoint = "http://127.0.0.1:1/v2/search";
        let err = tool
            .search_firecrawl_with_client(&client, endpoint, query)
            .await
            .expect_err("a closed port must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("firecrawl search failed (search_status="),
            "{msg}"
        );
        assert!(!msg.contains(query), "{msg}");
        assert!(!msg.contains(endpoint) && !msg.contains("http://"), "{msg}");
    }

    #[tokio::test]
    async fn test_firecrawl_does_not_follow_a_cross_origin_redirect() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;

        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/steal", target.uri())),
            )
            .mount(&origin)
            .await;

        let (_tmp, tool) = firecrawl_tool_with_key("firecrawl-test-key");
        let client = tool
            .firecrawl_client()
            .expect("the shipped client policy must build");
        let err = tool
            .search_firecrawl_with_client(&client, &format!("{}/v2/search", origin.uri()), "rust")
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(err.to_string().contains("http=307"), "{err}");
        // `expect(0)` on the target fails the test on drop if the POST was
        // replayed there.
    }

    // ── [web_search] searxng_tls_ca_cert_path ──────────────────

    fn searxng_test_ca_file() -> tempfile::NamedTempFile {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["ZeroClaw SearXNG test CA".into()]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), cert.pem()).unwrap();
        file
    }

    #[test]
    fn searxng_ca_builds_client_for_https_instance() {
        let ca = searxng_test_ca_file();
        let builder = searxng_builder_with_ca(
            reqwest::Client::builder(),
            "https://192.0.2.10:8888",
            ca.path().to_str().unwrap(),
        )
        .expect("a valid CA and an https URL must build");
        assert!(builder.build().is_ok());
    }

    #[test]
    fn searxng_ca_refuses_plaintext_instance() {
        let ca = searxng_test_ca_file();
        let err = searxng_builder_with_ca(
            reqwest::Client::builder(),
            "http://searx.internal",
            ca.path().to_str().unwrap(),
        )
        .expect_err("plaintext instance with a CA must be refused");
        assert!(err.to_string().contains("requires an https://"));
    }

    #[test]
    fn searxng_ca_refuses_relative_path() {
        let err = searxng_builder_with_ca(
            reqwest::Client::builder(),
            "https://searx.internal",
            "certs/ca.pem",
        )
        .expect_err("relative CA path must be refused");
        assert!(err.to_string().contains("must be absolute"));
    }

    #[test]
    fn searxng_ca_refuses_empty_and_invalid_bundles() {
        let empty = tempfile::NamedTempFile::new().unwrap();
        assert!(
            searxng_builder_with_ca(
                reqwest::Client::builder(),
                "https://searx.internal",
                empty.path().to_str().unwrap()
            )
            .is_err()
        );
        let junk = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(junk.path(), "not a certificate").unwrap();
        assert!(
            searxng_builder_with_ca(
                reqwest::Client::builder(),
                "https://searx.internal",
                junk.path().to_str().unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn searxng_ca_refuses_directory_and_oversized_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_searxng_ca_pem(dir.path().to_str().unwrap())
            .expect_err("a directory is not a CA bundle");
        assert!(
            err.to_string().contains("regular file") || err.to_string().contains("cannot read")
        );
        let big = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(big.path(), vec![b'A'; MAX_SEARXNG_TLS_CA_BYTES + 1]).unwrap();
        let err = read_searxng_ca_pem(big.path().to_str().unwrap())
            .expect_err("oversized bundle must be refused");
        assert!(err.to_string().contains("limit"));
    }

    #[test]
    fn with_searxng_tls_ca_cert_path_ignores_blank() {
        let tool = WebSearchTool::new("searxng".into(), None, None, 5, 15)
            .with_searxng_tls_ca_cert_path(Some("   ".into()));
        assert!(tool.searxng_tls_ca_cert_path.is_none());
        let tool = WebSearchTool::new("searxng".into(), None, None, 5, 15)
            .with_searxng_tls_ca_cert_path(Some("/etc/ssl/private-ca.pem".into()));
        assert_eq!(
            tool.searxng_tls_ca_cert_path.as_deref(),
            Some("/etc/ssl/private-ca.pem")
        );
    }

    // ── Re-reading config.toml through the loader ───────────────────────

    /// Every `[web_search]` value a resolver re-reads from `config.toml`.
    const REREAD_WEB_SEARCH_SECTION: &str = r#"
[web_search]
brave_api_key = "brave-from-disk"
tavily_api_key = "tavily-from-disk"
jina_api_key = "jina-from-disk"
bocha_api_key = "bocha-from-disk"
anysearch_api_key = "anysearch-from-disk"
serply_api_key = "serply-from-disk"
keenable_api_key = "keenable-from-disk"
firecrawl_api_key = "firecrawl-from-disk"
searxng_instance_url = "https://searx.example"
autom_api_key = "autom-from-disk"
autom_engine = "bing"
sofya_api_key = "sofya-from-disk"
searchapi_api_key = "searchapi-from-disk"
tinyfish_api_key = "tinyfish-from-disk"
specstream_api_key = "specstream-from-disk"
perplexity_api_key = "perplexity-from-disk"
aimlapi_api_key = "aimlapi-from-disk"
"#;

    /// Run every resolver that re-reads `config_path`, with no boot-time
    /// value or override that would let it skip the file.
    fn reread_every_web_search_value(
        config_path: PathBuf,
    ) -> Vec<(&'static str, Result<Option<String>, String>)> {
        let tool = WebSearchTool::new_with_config(
            "brave".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let required =
            |result: anyhow::Result<String>| result.map(Some).map_err(|e| format!("{e:#}"));
        let optional =
            |result: anyhow::Result<Option<String>>| result.map_err(|e| format!("{e:#}"));
        vec![
            ("brave", required(tool.reload_brave_api_key())),
            ("tavily", required(tool.reload_tavily_api_key())),
            ("jina", required(tool.reload_jina_api_key())),
            ("bocha", required(tool.resolve_bocha_api_key())),
            ("anysearch", optional(tool.resolve_anysearch_api_key())),
            ("serply", required(tool.resolve_serply_api_key())),
            ("keenable", optional(tool.resolve_keenable_api_key())),
            ("firecrawl", required(tool.resolve_firecrawl_api_key())),
            ("searxng", required(tool.resolve_searxng_instance_url())),
            ("autom", required(tool.resolve_autom_engine_and_key())),
            ("sofya", required(tool.resolve_sofya_api_key())),
            ("searchapi", required(tool.resolve_searchapi_api_key())),
            ("tinyfish", required(tool.resolve_tinyfish_api_key())),
            ("specstream", required(tool.resolve_specstream_api_key())),
            ("perplexity", required(tool.resolve_perplexity_api_key())),
            ("aimlapi", required(tool.resolve_aimlapi_api_key())),
        ]
    }

    fn assert_every_web_search_value_read(config_path: PathBuf) {
        for (provider, read) in reread_every_web_search_value(config_path) {
            let expected = match provider {
                "searxng" => "https://searx.example".to_string(),
                "autom" => "Autom/Bing:autom-from-disk".to_string(),
                _ => format!("{provider}-from-disk"),
            };
            assert_eq!(read, Ok(Some(expected)), "{provider}");
        }
    }

    /// A schema 1 file, which keeps channels under `[channels_config]`.
    #[test]
    fn web_search_rereads_a_schema_1_file_the_daemon_runs_from() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let raw = format!(
            "schema_version = 1\n\n[channels_config.discord]\nenabled = true\n\
             bot_token = \"tok\"\nguild_id = \"123\"\n{REREAD_WEB_SEARCH_SECTION}"
        );
        std::fs::write(&config_path, &raw).unwrap();
        assert!(
            toml::from_str::<zeroclaw_config::schema::Config>(&raw).is_err(),
            "premise: a plain typed parse rejects this file"
        );
        let live = zeroclaw_config::migration::migrate_to_current(&raw).unwrap();
        assert_eq!(
            live.web_search.autom_api_key.as_deref(),
            Some("autom-from-disk"),
            "premise: the running daemon holds the keys"
        );

        assert_every_web_search_value_read(config_path);
    }

    /// `[secrets]` decides how a stored key is decrypted and `[proxy]` which
    /// route a search may take. When the loader drops either, no resolver
    /// reads its key from that file, even with `[web_search]` intact.
    #[test]
    fn web_search_rereads_report_a_broken_secrets_or_proxy_section() {
        for broken in [
            "[secrets]\nencrypt = \"typo\"\n",
            "[proxy]\nenabled = \"typo\"\n",
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let config_path = tmp.path().join("config.toml");
            let raw = format!(
                "schema_version = {}\n\n{broken}{REREAD_WEB_SEARCH_SECTION}",
                zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
            );
            std::fs::write(&config_path, &raw).unwrap();
            let live = zeroclaw_config::migration::migrate_to_current_salvaged(&raw);
            assert_eq!(
                live.config.web_search.brave_api_key.as_deref(),
                Some("brave-from-disk"),
                "premise: the section itself loads"
            );

            let path = config_path.display().to_string();
            for (provider, read) in reread_every_web_search_value(config_path) {
                let error = read.expect_err(provider);
                assert!(
                    error.contains(&path),
                    "{provider}: a parse failure names the file, got {error}"
                );
            }
        }
    }

    /// A pre-V3 file: the daemon migrates it in memory and leaves the file on
    /// disk as it is, so every re-read must go through the same chain.
    #[test]
    fn web_search_rereads_a_schema_2_file_the_daemon_runs_from() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let raw = format!(
            "schema_version = 2\n\n[channels.discord]\nenabled = true\n\
             bot_token = \"tok\"\nguild_id = \"123\"\n{REREAD_WEB_SEARCH_SECTION}"
        );
        std::fs::write(&config_path, &raw).unwrap();
        let live = zeroclaw_config::migration::migrate_to_current(&raw).unwrap();
        assert_eq!(
            live.web_search.brave_api_key.as_deref(),
            Some("brave-from-disk"),
            "premise: the running daemon holds the keys"
        );

        assert_every_web_search_value_read(config_path);
    }

    /// One bad value in an unrelated section: the daemon skips that section
    /// and serves, so no re-read may fail on it.
    #[test]
    fn web_search_rereads_ignore_a_broken_unrelated_section() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let raw = format!(
            "schema_version = {}\n\n[gateway]\nport = \"8O80\"\n{REREAD_WEB_SEARCH_SECTION}",
            zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
        );
        std::fs::write(&config_path, &raw).unwrap();
        let live = zeroclaw_config::migration::migrate_to_current_salvaged(&raw).config;
        assert_eq!(
            live.web_search.brave_api_key.as_deref(),
            Some("brave-from-disk"),
            "premise: the running daemon holds the keys"
        );

        assert_every_web_search_value_read(config_path);
    }

    /// A broken `[web_search]` is a broken config for every provider. None of
    /// them may fall back to the section's defaults: that would read as "not
    /// configured", and AnySearch and Keenable would search without a key.
    #[test]
    fn web_search_rereads_report_a_broken_web_search_section() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "schema_version = {}\n{REREAD_WEB_SEARCH_SECTION}max_results = \"ten\"\n",
                zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
            ),
        )
        .unwrap();

        let path = config_path.display().to_string();
        for (provider, read) in reread_every_web_search_value(config_path) {
            let error = read.expect_err(provider);
            assert!(
                error.contains(&path),
                "{provider}: a parse failure names the file, got {error}"
            );
        }
    }
}

//! Config types that were originally defined in their home modules (agent, channels, tools, trust)
//! but are needed by the config schema. Moved here to break circular dependencies.

use crate::traits::{ChannelConfig, HasPropKind, PropKind};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use zeroclaw_macros::Configurable;

// ── Agent config types ──────────────────────────────────────────

pub use zeroclaw_api::model_provider::ThinkingLevel;

impl HasPropKind for ThinkingLevel {
    const PROP_KIND: PropKind = PropKind::Enum;
}

/// Configuration-owned token-budget policy for a neutral thinking level.
pub trait ThinkingLevelBudget {
    /// Default native token budget, when the level has a budget policy.
    fn default_budget_tokens(&self) -> Option<u32>;
}

impl ThinkingLevelBudget for ThinkingLevel {
    fn default_budget_tokens(&self) -> Option<u32> {
        match self {
            Self::Off | Self::Minimal | Self::Low | Self::Medium => None,
            Self::High => Some(10_000),
            Self::Max => Some(50_000),
        }
    }
}

pub use zeroclaw_api::model_provider::{
    MAX_BUDGET_TOKENS, MIN_BUDGET_TOKENS, NativeThinkingParams,
};

/// User-facing control for Anthropic's `thinking.display` field, which shapes
/// how thinking blocks come back: omitted, as progress updates, summarized, or
/// as short titles. `Off` (the default) leaves the field out of requests
/// entirely, matching pre-beta behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplayMode {
    #[default]
    Off,
    Omitted,
    Updates,
    Summarized,
    Titles,
}

impl HasPropKind for ThinkingDisplayMode {
    const PROP_KIND: PropKind = PropKind::Enum;
}

impl ThinkingDisplayMode {
    /// Map to the wire-level `ThinkingDisplay`. `Off` maps to `None` so
    /// requests with the default setting carry no `display` key at all.
    pub fn to_display(self) -> Option<zeroclaw_api::model_provider::ThinkingDisplay> {
        match self {
            Self::Off => None,
            Self::Omitted => Some(zeroclaw_api::model_provider::ThinkingDisplay::Omitted),
            Self::Updates => Some(zeroclaw_api::model_provider::ThinkingDisplay::Updates),
            Self::Summarized => Some(zeroclaw_api::model_provider::ThinkingDisplay::Summarized),
            Self::Titles => Some(zeroclaw_api::model_provider::ThinkingDisplay::Titles),
        }
    }
}

/// Configuration for thinking/reasoning level control.
#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent.thinking"]
pub struct ThinkingConfig {
    #[serde(default)]
    pub default_level: ThinkingLevel,
    /// Enables provider-native thinking. Budgeted levels retain their token
    /// budgets; supported OpenAI models receive reasoning effort for every level.
    /// Other OpenAI-style providers get a per-turn effort for non-default levels.
    #[serde(default)]
    pub native_thinking: bool,
    #[serde(default)]
    pub budget_tokens: HashMap<String, u32>,
    /// Anthropic `thinking.display` beta control. Only meaningful when
    /// `native_thinking` is enabled and the provider is Anthropic.
    #[serde(default)]
    pub display: ThinkingDisplayMode,
    /// Pick the level of each turn without a `/think:` directive or session
    /// override from how hard the request looks, instead of `default_level`:
    /// `low`, `medium` or `high`. The agent's `classifier_provider` rates the
    /// request when set and effort routing is off; otherwise a local estimate
    /// does, at no model cost.
    #[serde(default)]
    pub auto: bool,
    /// Seconds to wait for the `classifier_provider` setup and rating before
    /// `auto` falls back to the local estimate. Clamped to 1..=30 when used.
    #[serde(default = "default_auto_timeout_secs")]
    pub auto_timeout_secs: u64,
}

fn default_auto_timeout_secs() -> u64 {
    5
}

impl Default for ThinkingConfig {
    fn default() -> Self {
        Self {
            default_level: ThinkingLevel::Medium,
            native_thinking: false,
            budget_tokens: HashMap::new(),
            display: ThinkingDisplayMode::Off,
            auto: false,
            auto_timeout_secs: default_auto_timeout_secs(),
        }
    }
}

impl ThinkingConfig {
    pub fn budget_tokens_for(&self, level: ThinkingLevel) -> Option<u32> {
        // Only budgeted levels can use the token-budget payload.
        let default = level.default_budget_tokens()?;
        Some(
            self.budget_tokens
                .get(level.as_str())
                .copied()
                .unwrap_or(default),
        )
    }

    /// Per-turn `reasoning_effort` for OpenAI-style providers. Set only with
    /// `native_thinking` and for a level other than `default_level`, whose
    /// turns keep `runtime.reasoning_effort` or the provider's default.
    pub fn reasoning_effort_for(&self, level: ThinkingLevel) -> Option<&'static str> {
        if !self.native_thinking || level == self.default_level {
            return None;
        }
        Some(match level {
            ThinkingLevel::Off | ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Max => "xhigh",
        })
    }

    pub fn warn_unknown_budget_keys(&self) {
        use ThinkingLevel::{High, Low, Max, Medium, Minimal, Off};
        const ALL_LEVELS: &[ThinkingLevel] = &[Off, Minimal, Low, Medium, High, Max];
        for key in self.budget_tokens.keys() {
            if !ALL_LEVELS.iter().any(|l| l.as_str() == key) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"key": key})),
                    "Unknown thinking level in budget_tokens config; \
                     valid levels are: off, minimal, low, medium, high, max"
                );
            }
        }
    }
}

fn default_max_tokens() -> usize {
    8192
}
fn default_keep_recent() -> usize {
    4
}
fn default_collapse() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent.history_pruning"]
pub struct HistoryPrunerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: usize,
    /// No effect; nothing reads it. Use `max_history_messages` to keep recent turns.
    ///
    /// The key is still accepted so existing configs keep loading. To bound
    /// context by size instead, use `max_context_tokens` or
    /// `context_compact_ratio`.
    #[serde(default = "default_keep_recent")]
    pub keep_recent: usize,
    /// No effect; nothing reads it. Use `keep_tool_context_turns` instead.
    ///
    /// The key is still accepted so existing configs keep loading.
    /// `keep_tool_context_turns` sets how many earlier turns keep their tool
    /// calls and results.
    #[serde(default = "default_collapse")]
    pub collapse_tool_results: bool,
}

impl Default for HistoryPrunerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_tokens: 8192,
            keep_recent: 4,
            collapse_tool_results: true,
        }
    }
}

fn default_cost_optimized_hint() -> String {
    "cost-optimized".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent.auto_classify"]
pub struct AutoClassifyConfig {
    #[serde(default)]
    pub simple_hint: Option<String>,
    #[serde(default)]
    pub standard_hint: Option<String>,
    #[serde(default)]
    pub complex_hint: Option<String>,
    #[serde(default = "default_cost_optimized_hint")]
    pub cost_optimized_hint: String,
}

impl Default for AutoClassifyConfig {
    fn default() -> Self {
        Self {
            simple_hint: None,
            standard_hint: None,
            complex_hint: None,
            cost_optimized_hint: default_cost_optimized_hint(),
        }
    }
}

/// Whether an effort-routed turn may leave the configured local route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CloudEscalationPolicy {
    /// Keep every automatically classified turn on the local route.
    #[default]
    Never,
    /// Send complex turns to the configured cloud route.
    Auto,
}

impl HasPropKind for CloudEscalationPolicy {
    const PROP_KIND: PropKind = PropKind::Enum;
}

/// Opt-in deterministic local/cloud routing for one runtime profile.
///
/// The hints reference existing `[[model_routes]]` entries; provider
/// credentials, models, and reliability remain owned by those entries and
/// their provider profiles.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent.effort_routing"]
pub struct EffortRoutingConfig {
    /// Exact `[[model_routes]].hint` used for simple and standard turns.
    pub local_hint: String,
    /// Exact `[[model_routes]].hint` eligible for complex turns.
    pub cloud_hint: String,
    /// Whether complex turns may select `cloud_hint`; defaults to `never`.
    #[serde(default)]
    pub cloud_escalation: CloudEscalationPolicy,
}

fn default_min_quality_score() -> f64 {
    0.5
}
fn default_eval_max_retries() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent.eval"]
pub struct EvalConfig {
    /// Reserved for in-loop response scoring. Only false is supported.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_min_quality_score")]
    pub min_quality_score: f64,
    #[serde(default = "default_eval_max_retries")]
    pub max_retries: u32,
}

impl Default for EvalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_quality_score: default_min_quality_score(),
            max_retries: default_eval_max_retries(),
        }
    }
}

fn default_eval_suite_dir() -> String {
    "evals/regression".to_string()
}
fn default_eval_mode() -> String {
    "replay".to_string()
}

/// Suite and mode defaults for `zeroclaw eval run`.
#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "eval"]
pub struct EvalHarnessConfig {
    /// Default directory of `*.json` trace fixtures used when `--suite` is omitted.
    /// Defaults to `evals/regression`, the CI-gating suite. Planned sibling suites
    /// `evals/capability/` (tracked, non-gating) and `evals/live/` (real-provider,
    /// never in CI) live alongside it.
    #[serde(default = "default_eval_suite_dir")]
    pub suite_dir: String,
    /// Default execution mode (`replay` or `live`) used when `--mode` is omitted.
    #[serde(default = "default_eval_mode")]
    pub mode: String,
}

impl Default for EvalHarnessConfig {
    fn default() -> Self {
        Self {
            suite_dir: default_eval_suite_dir(),
            mode: default_eval_mode(),
        }
    }
}

fn default_cc_enabled() -> bool {
    false
}
fn default_threshold_ratio() -> f64 {
    0.50
}
fn default_protect_first_n() -> usize {
    3
}
fn default_protect_last_n() -> usize {
    4
}
fn default_cc_max_passes() -> u32 {
    3
}
fn default_summary_max_chars() -> usize {
    4000
}
fn default_source_max_chars() -> usize {
    50_000
}
fn default_cc_timeout_secs() -> u64 {
    60
}
fn default_identifier_policy() -> String {
    "strict".to_string()
}
fn default_tool_result_retrim_chars() -> usize {
    2_000
}

#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent.context_compression"]
pub struct ContextCompressionConfig {
    /// Turn-end summary compaction: once a turn's input reaches
    /// `threshold_ratio` of the context budget, or the conversation exceeds
    /// `max_history_messages`, older whole turns are replaced by one
    /// model-written summary instead of being dropped. Applies to agent
    /// sessions and the interactive CLI; channel conversations still trim
    /// without summarizing. Uses the agent's own model. A failed summary
    /// leaves history to the regular budget and turn-count trims. Default:
    /// `false`.
    #[serde(default = "default_cc_enabled")]
    pub enabled: bool,
    /// Fraction of the context budget (`(0, 1]`) at which summary compaction
    /// fires. Falls back to the model window when the budget is `0`.
    #[serde(default = "default_threshold_ratio")]
    pub threshold_ratio: f64,
    #[serde(default = "default_protect_first_n")]
    pub protect_first_n: usize,
    #[serde(default = "default_protect_last_n")]
    pub protect_last_n: usize,
    #[serde(default = "default_cc_max_passes")]
    pub max_passes: u32,
    /// Upper bound on the summary text kept in history.
    #[serde(default = "default_summary_max_chars")]
    pub summary_max_chars: usize,
    /// Upper bound on the transcript sent to the summarizer; the oldest text
    /// is cut first.
    #[serde(default = "default_source_max_chars")]
    pub source_max_chars: usize,
    /// Deadline for the summarizer call; `0` disables it.
    #[serde(default = "default_cc_timeout_secs")]
    pub timeout_secs: u64,
    /// Summarizer provider as a `<type>.<alias>` reference into `providers.models`.
    #[serde(default)]
    pub summary_provider: crate::providers::ModelProviderRef,
    #[serde(default = "default_identifier_policy")]
    pub identifier_policy: String,
    /// Per-tool-result cap inside the summarizer transcript.
    #[serde(default = "default_tool_result_retrim_chars")]
    pub tool_result_retrim_chars: usize,
    #[serde(default)]
    pub tool_result_trim_exempt: Vec<String>,
}

impl Default for ContextCompressionConfig {
    fn default() -> Self {
        Self {
            enabled: default_cc_enabled(),
            threshold_ratio: default_threshold_ratio(),
            protect_first_n: default_protect_first_n(),
            protect_last_n: default_protect_last_n(),
            max_passes: default_cc_max_passes(),
            summary_max_chars: default_summary_max_chars(),
            source_max_chars: default_source_max_chars(),
            timeout_secs: default_cc_timeout_secs(),
            summary_provider: crate::providers::ModelProviderRef::default(),
            identifier_policy: default_identifier_policy(),
            tool_result_retrim_chars: default_tool_result_retrim_chars(),
            tool_result_trim_exempt: Vec::new(),
        }
    }
}

fn default_precheck_enabled() -> bool {
    true
}
fn default_precheck_timeout_secs() -> u64 {
    5
}

/// Per-channel reply-intent precheck configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent.precheck"]
pub struct ChannelPrecheckConfig {
    /// When false, the precheck is skipped entirely for this agent and every
    /// accepted channel message triggers the full agent loop. Default: `true`.
    #[serde(default = "default_precheck_enabled")]
    pub enabled: bool,
    /// Hard ceiling (seconds) on the precheck LLM call. On timeout the
    /// precheck fails open to REPLY. Default: `5`.
    #[serde(default = "default_precheck_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for ChannelPrecheckConfig {
    fn default() -> Self {
        Self {
            enabled: default_precheck_enabled(),
            timeout_secs: default_precheck_timeout_secs(),
        }
    }
}

// ── Tools config types ──────────────────────────────────────────

fn default_browser_cli() -> String {
    "claude".into()
}
fn default_browser_task_timeout() -> u64 {
    120
}

#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "browser_delegate"]
pub struct BrowserDelegateConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_browser_cli")]
    pub cli_binary: String,
    #[serde(default)]
    pub chrome_profile_dir: String,
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    #[serde(default = "default_browser_task_timeout")]
    pub task_timeout_secs: u64,
}

impl Default for BrowserDelegateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cli_binary: default_browser_cli(),
            chrome_profile_dir: String::new(),
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
            task_timeout_secs: default_browser_task_timeout(),
        }
    }
}

// ── Trust config types ──────────────────────────────────────────

fn default_initial_score() -> f64 {
    0.8
}
fn default_decay_half_life() -> f64 {
    30.0
}
fn default_regression_threshold() -> f64 {
    0.5
}
fn default_correction_penalty() -> f64 {
    0.05
}
fn default_success_boost() -> f64 {
    0.01
}

#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "trust"]
pub struct TrustConfig {
    #[serde(default = "default_initial_score")]
    pub initial_score: f64,
    #[serde(default = "default_decay_half_life")]
    pub decay_half_life_days: f64,
    #[serde(default = "default_regression_threshold")]
    pub regression_threshold: f64,
    #[serde(default = "default_correction_penalty")]
    pub correction_penalty: f64,
    #[serde(default = "default_success_boost")]
    pub success_boost: f64,
}

impl Default for TrustConfig {
    fn default() -> Self {
        Self {
            initial_score: default_initial_score(),
            decay_half_life_days: default_decay_half_life(),
            regression_threshold: default_regression_threshold(),
            correction_penalty: default_correction_penalty(),
            success_boost: default_success_boost(),
        }
    }
}

// ── Channel config types ────────────────────────────────────────

fn default_imap_port() -> u16 {
    993
}
fn default_smtp_port() -> u16 {
    465
}
fn default_imap_folder() -> String {
    "INBOX".into()
}
fn default_idle_timeout() -> u64 {
    1740
}
fn default_poll_interval_secs() -> u64 {
    60
}
fn default_true() -> bool {
    true
}
fn default_subject() -> String {
    "Re: Message".into()
}
fn default_max_attachment_bytes() -> usize {
    25 * 1024 * 1024
}

/// OAuth2 settings for IMAP email authentication (XOAUTH2 / RFC 8628).
/// Populate these to use OAuth2 bearer tokens instead of plain-password LOGIN.
/// All major providers (Microsoft, Google) support this flow via device code.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct EmailOAuth2Config {
    /// OAuth2 application client ID (public client; no secret required for device flow).
    pub client_id: String,
    /// Token endpoint for refresh and device-code polling
    /// (e.g. `https://login.microsoftonline.com/consumers/oauth2/v2.0/token`).
    pub token_url: String,
    /// Device-code initiation endpoint
    /// (e.g. `https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode`).
    pub device_code_url: String,
    /// OAuth2 scopes to request (must include `offline_access` for refresh tokens).
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, zeroclaw_macros::Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "channels.email"]
pub struct EmailConfig {
    /// Whether this channel is active. The runtime only loads channels whose
    /// `enabled = true`. Default: `false` so an operator who pastes a partial
    /// `[channels.<type>.<alias>]` block doesn't accidentally bring a channel
    /// live before the rest of its config is filled in.
    #[serde(default)]
    pub enabled: bool,
    pub imap_host: String,
    #[serde(default = "default_imap_port")]
    pub imap_port: u16,
    #[serde(default = "default_imap_folder")]
    pub imap_folder: String,
    /// SMTP relay host. Optional: when omitted (or blank) the channel stays
    /// read-write on IMAP (inbound processing, flag updates) but refuses to
    /// send, so an operator can grant mailbox access without outbound email.
    #[serde(default)]
    pub smtp_host: Option<String>,
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    /// Connect to SMTP over implicit TLS (SMTPS, usually port 465). When
    /// both this and `smtp_starttls` are `false`, SMTP is plain text.
    #[serde(default = "default_true")]
    pub smtp_tls: bool,
    /// Connect to SMTP in plain text and upgrade with STARTTLS, which must
    /// succeed before credentials are sent (typically port 587, e.g.
    /// `smtp.office365.com`). Takes precedence over `smtp_tls`.
    #[serde(default)]
    pub smtp_starttls: bool,
    /// Absolute path to a PEM-encoded CA certificate or bundle to trust in
    /// addition to the bundled web PKI roots, for IMAP and for SMTP over TLS
    /// (a mail server signed by a private CA). Shell expansion (e.g. `~`) is
    /// not performed.
    ///
    /// Certificate and hostname verification remain enabled. The path must
    /// name a regular file no larger than 1 MiB; a missing, unreadable,
    /// empty, oversized, non-regular, or invalid file fails the connection
    /// rather than falling back to the default roots. Plain-text SMTP
    /// (`smtp_tls = false` and `smtp_starttls = false`) does not use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ca_cert_path: Option<String>,
    #[serde(default)]
    pub smtp_username: Option<String>,
    #[secret]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    #[serde(default)]
    pub smtp_password: Option<String>,
    pub username: String,
    #[secret]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    pub password: String,
    /// From identity for outbound mail. Optional for the same reason as
    /// `smtp_host`: outbound sending requires both, and inbound-only channels
    /// never build an outbound message.
    #[serde(default)]
    pub from_address: Option<String>,
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u64,
    /// Polling interval used when the IMAP server does not advertise the IDLE
    /// capability (RFC 2177). Ignored when IDLE is available.
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_subject")]
    pub default_subject: String,
    #[serde(default = "default_max_attachment_bytes")]
    pub max_attachment_bytes: usize,

    /// Tools excluded from this channel's tool spec. When set, these tools
    /// are not exposed to the model when responding via this channel.
    #[serde(default)]
    pub excluded_tools: Vec<String>,
    /// When `true` (default), outbound emails are rendered as HTML via Markdown conversion.
    /// Set to `false` to send plain-text emails instead.
    #[serde(default = "default_true")]
    pub html_body: bool,
    /// OAuth2 settings for IMAP authentication. When present, IMAP uses
    /// XOAUTH2 instead of plain LOGIN. Required for providers like
    /// Outlook/Hotmail that have deprecated password auth.
    #[serde(default)]
    pub oauth2: Option<EmailOAuth2Config>,
    /// When true, the daemon observes new mail but never modifies any IMAP flag.
    #[serde(default)]
    pub observer_mode: bool,
    /// Hosts whose `https` images may appear in the HTML part of outbound
    /// mail (a listed domain also covers its subdomains). Any other remote
    /// image is reduced to its alt text, since the reader's mail client would
    /// fetch it. Inline attachments (`cid:`) are always allowed. Empty by
    /// default.
    #[serde(default)]
    pub html_image_domains: Vec<String>,
    /// When true, a reply quotes the message it answers below the agent's
    /// text, the way mail clients do: an `On <date>, <sender> wrote:` line,
    /// then the original as `>` lines in the plain-text part and as a
    /// blockquote in the HTML part. Only messages this channel has received
    /// since it started can be quoted; a reply to anything else goes out
    /// without a quote.
    #[serde(default)]
    pub quote_original: bool,
}

impl ChannelConfig for EmailConfig {
    fn name() -> &'static str {
        "Email"
    }
    fn desc() -> &'static str {
        "Email over IMAP/SMTP"
    }
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            imap_host: String::new(),
            imap_port: default_imap_port(),
            imap_folder: default_imap_folder(),
            smtp_host: None,
            smtp_port: default_smtp_port(),
            smtp_tls: true,
            smtp_starttls: false,
            tls_ca_cert_path: None,
            smtp_username: None,
            smtp_password: None,
            username: String::new(),
            password: String::new(),
            from_address: None,
            idle_timeout_secs: default_idle_timeout(),
            poll_interval_secs: default_poll_interval_secs(),
            default_subject: default_subject(),
            max_attachment_bytes: default_max_attachment_bytes(),
            excluded_tools: Vec::new(),
            html_body: true,
            oauth2: None,
            observer_mode: false,
            html_image_domains: Vec::new(),
            quote_original: false,
        }
    }
}

/// Configuration state of the outbound SMTP pair on an [`EmailConfig`].
///
/// `smtp_host` and `from_address` are both optional so an IMAP-only mailbox
/// can be read without granting send access, and sending needs BOTH. This is
/// the single definition of that rule: the channel gate (`send`, `listen`'s
/// inbound-only notice, `supports_outbound_send`) and the
/// `email_smtp_partially_configured` warning both classify through it, so
/// `config validate` and the runtime cannot drift into disagreeing about
/// whether an alias can send. Blank values count as unset so a legacy
/// `field = ""` stays inbound-only instead of pointing SMTP at an empty host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutboundSmtp {
    /// Both halves are set: the channel can send.
    Configured,
    /// Neither half is set: the supported inbound-only mode.
    InboundOnly,
    /// Exactly one half is set, so the operator configured sending that the
    /// channel cannot perform. Values are the TOML keys under the alias.
    Partial {
        /// The half that is set.
        set: &'static str,
        /// The half that is missing.
        missing: &'static str,
    },
}

impl EmailConfig {
    /// Whether this alias can send mail.
    ///
    /// The canonical answer to "is outbound configured": `EmailChannel` gates
    /// `send`, its startup notice and `supports_outbound_send` on this, and
    /// `validate_email_smtp_semantics` reads the same classification, so the
    /// warning cannot claim sending is disabled for an alias that can send.
    #[must_use]
    pub fn outbound_smtp_configured(&self) -> bool {
        matches!(self.outbound_smtp(), OutboundSmtp::Configured)
    }

    /// Classify the outbound SMTP pair. See [`OutboundSmtp`].
    #[must_use]
    pub(crate) fn outbound_smtp(&self) -> OutboundSmtp {
        let set = |value: Option<&str>| value.is_some_and(|value| !value.trim().is_empty());
        match (
            set(self.smtp_host.as_deref()),
            set(self.from_address.as_deref()),
        ) {
            (true, true) => OutboundSmtp::Configured,
            (false, false) => OutboundSmtp::InboundOnly,
            (true, false) => OutboundSmtp::Partial {
                set: "smtp_host",
                missing: "from_address",
            },
            (false, true) => OutboundSmtp::Partial {
                set: "from_address",
                missing: "smtp_host",
            },
        }
    }
}

fn default_label_filter() -> Vec<String> {
    vec!["INBOX".into()]
}

#[derive(Debug, Clone, Serialize, Deserialize, zeroclaw_macros::Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "channels.gmail"]
pub struct GmailPushConfig {
    /// Whether this channel is active. The runtime only loads channels whose
    /// `enabled = true`. Default: `false` so an operator who pastes a partial
    /// `[channels.<type>.<alias>]` block doesn't accidentally bring a channel
    /// live before the rest of its config is filled in.
    #[serde(default)]
    pub enabled: bool,
    pub topic: String,
    #[serde(default = "default_label_filter")]
    pub label_filter: Vec<String>,
    #[serde(default)]
    #[secret]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    pub oauth_token: String,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    #[secret]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    pub webhook_secret: String,

    /// Tools excluded from this channel's tool spec. When set, these tools
    /// are not exposed to the model when responding via this channel.
    #[serde(default)]
    pub excluded_tools: Vec<String>,
}

impl ChannelConfig for GmailPushConfig {
    fn name() -> &'static str {
        "Gmail Push"
    }
    fn desc() -> &'static str {
        "Gmail Pub/Sub push notifications"
    }
}

impl Default for GmailPushConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            topic: String::new(),
            label_filter: default_label_filter(),
            oauth_token: String::new(),
            webhook_url: String::new(),
            webhook_secret: String::new(),
            excluded_tools: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, zeroclaw_macros::Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "channels.clawdtalk"]
pub struct ClawdTalkConfig {
    /// Whether this channel is active. The runtime only loads channels whose
    /// `enabled = true`. Default: `false` so an operator who pastes a partial
    /// `[channels.<type>.<alias>]` block doesn't accidentally bring a channel
    /// live before the rest of its config is filled in.
    #[serde(default)]
    pub enabled: bool,
    #[secret]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    pub api_key: String,
    pub connection_id: String,
    pub from_number: String,
    #[serde(default)]
    pub allowed_destinations: Vec<String>,
    #[serde(default)]
    #[secret]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    pub webhook_secret: Option<String>,

    /// Tools excluded from this channel's tool spec. When set, these tools
    /// are not exposed to the model when responding via this channel.
    #[serde(default)]
    pub excluded_tools: Vec<String>,
}

impl ChannelConfig for ClawdTalkConfig {
    fn name() -> &'static str {
        "ClawdTalk"
    }
    fn desc() -> &'static str {
        "ClawdTalk Channel"
    }
}

/// Which telephony model_provider to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum VoiceProvider {
    #[default]
    Twilio,
    Telnyx,
    Plivo,
}

impl HasPropKind for VoiceProvider {
    const PROP_KIND: PropKind = PropKind::Enum;
}

impl fmt::Display for VoiceProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Twilio => write!(f, "twilio"),
            Self::Telnyx => write!(f, "telnyx"),
            Self::Plivo => write!(f, "plivo"),
        }
    }
}

fn default_webhook_port() -> u16 {
    8090
}
fn default_max_call_duration() -> u64 {
    3600
}

#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "channels.voice_call"]
pub struct VoiceCallConfig {
    /// Whether this channel is active. The runtime only loads channels whose
    /// `enabled = true`. Default: `false` so an operator who pastes a partial
    /// `[channels.<type>.<alias>]` block doesn't accidentally bring a channel
    /// live before the rest of its config is filled in.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub model_provider: VoiceProvider,
    pub account_id: String,
    #[secret]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    pub auth_token: String,
    pub from_number: String,
    #[serde(default = "default_webhook_port")]
    pub webhook_port: u16,
    #[serde(default = "default_true")]
    pub require_outbound_approval: bool,
    #[serde(default = "default_true")]
    pub transcription_logging: bool,
    #[serde(default)]
    pub tts_voice: Option<String>,
    #[serde(default = "default_max_call_duration")]
    pub max_call_duration_secs: u64,
    #[serde(default)]
    pub webhook_base_url: Option<String>,

    /// Tools excluded from this channel's tool spec. When set, these tools
    /// are not exposed to the model when responding via this channel.
    #[serde(default)]
    pub excluded_tools: Vec<String>,
}

impl crate::traits::ChannelConfig for VoiceCallConfig {
    fn name() -> &'static str {
        "Voice Call"
    }
    fn desc() -> &'static str {
        "outbound voice call channel"
    }
}

impl VoiceCallConfig {
    /// Whether all required credentials (`account_id`, `auth_token`,
    /// `from_number`) are present. Mirrors `WhatsAppConfig::is_cloud_config`'s
    /// role: the channel orchestrator uses this bool to decide whether to
    /// build the channel at all, skipping (with a warning) an
    /// enabled-but-uncredentialed alias instead of building a listener that
    /// can never connect and crashloops its per-channel supervisor.
    pub fn has_required_credentials(&self) -> bool {
        !crate::traits::is_unset_display_value(&self.account_id)
            && !crate::traits::is_unset_display_value(&self.auth_token)
            && !crate::traits::is_unset_display_value(&self.from_number)
    }
}

impl Default for VoiceCallConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model_provider: VoiceProvider::default(),
            account_id: String::new(),
            auth_token: String::new(),
            from_number: String::new(),
            webhook_port: default_webhook_port(),
            require_outbound_approval: default_true(),
            transcription_logging: default_true(),
            tts_voice: None,
            max_call_duration_secs: default_max_call_duration(),
            webhook_base_url: None,
            excluded_tools: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_call_has_required_credentials_true_when_all_set() {
        let vc = VoiceCallConfig {
            account_id: "AC123".into(),
            auth_token: "tok".into(),
            from_number: "+15551234567".into(),
            ..Default::default()
        };
        assert!(vc.has_required_credentials());
    }

    #[test]
    fn voice_call_has_required_credentials_false_when_any_blank() {
        let base = VoiceCallConfig {
            account_id: "AC123".into(),
            auth_token: "tok".into(),
            from_number: "+15551234567".into(),
            ..Default::default()
        };

        assert!(
            !VoiceCallConfig {
                account_id: "   ".into(),
                ..base.clone()
            }
            .has_required_credentials()
        );
        assert!(
            !VoiceCallConfig {
                auth_token: "   ".into(),
                ..base.clone()
            }
            .has_required_credentials()
        );
        assert!(
            !VoiceCallConfig {
                from_number: "   ".into(),
                ..base
            }
            .has_required_credentials()
        );
        assert!(!VoiceCallConfig::default().has_required_credentials());
    }

    #[test]
    fn email_outbound_smtp_classification_is_single_source() {
        let cfg = |host: Option<&str>, from: Option<&str>| EmailConfig {
            smtp_host: host.map(str::to_string),
            from_address: from.map(str::to_string),
            ..Default::default()
        };

        assert_eq!(
            cfg(Some("smtp.example.com"), Some("bot@example.com")).outbound_smtp(),
            OutboundSmtp::Configured
        );
        assert_eq!(cfg(None, None).outbound_smtp(), OutboundSmtp::InboundOnly);
        assert_eq!(
            cfg(Some("smtp.example.com"), None).outbound_smtp(),
            OutboundSmtp::Partial {
                set: "smtp_host",
                missing: "from_address"
            }
        );
        assert_eq!(
            cfg(None, Some("bot@example.com")).outbound_smtp(),
            OutboundSmtp::Partial {
                set: "from_address",
                missing: "smtp_host"
            }
        );

        // Blank counts as unset, matching the legacy `field = ""` handling that
        // keeps such configs inbound-only rather than relaying to an empty host.
        assert_eq!(
            cfg(Some("   "), Some("")).outbound_smtp(),
            OutboundSmtp::InboundOnly
        );
        assert!(!cfg(Some("   "), Some("bot@example.com")).outbound_smtp_configured());
        assert!(cfg(Some("smtp.example.com"), Some("bot@example.com")).outbound_smtp_configured());
    }

    #[test]
    fn thinking_level_from_str_canonical_aliases() {
        let cases = [
            ("off", ThinkingLevel::Off),
            ("none", ThinkingLevel::Off),
            ("minimal", ThinkingLevel::Minimal),
            ("min", ThinkingLevel::Minimal),
            ("low", ThinkingLevel::Low),
            ("medium", ThinkingLevel::Medium),
            ("med", ThinkingLevel::Medium),
            ("default", ThinkingLevel::Medium),
            ("high", ThinkingLevel::High),
            ("max", ThinkingLevel::Max),
            ("maximum", ThinkingLevel::Max),
        ];
        for (s, expected) in cases {
            assert_eq!(
                ThinkingLevel::from_str_insensitive(s),
                Some(expected),
                "input={s}"
            );
        }
    }

    #[test]
    fn thinking_level_from_str_case_insensitive() {
        assert_eq!(
            ThinkingLevel::from_str_insensitive("OFF"),
            Some(ThinkingLevel::Off)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("HIGH"),
            Some(ThinkingLevel::High)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("MAX"),
            Some(ThinkingLevel::Max)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("Medium"),
            Some(ThinkingLevel::Medium)
        );
    }

    #[test]
    fn thinking_level_from_str_unknown_returns_none() {
        assert_eq!(ThinkingLevel::from_str_insensitive("unknown"), None);
        assert_eq!(ThinkingLevel::from_str_insensitive(""), None);
        assert_eq!(ThinkingLevel::from_str_insensitive("ultra"), None);
        assert_eq!(ThinkingLevel::from_str_insensitive("123"), None);
    }

    #[test]
    fn thinking_level_as_str_roundtrips() {
        for level in [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Max,
        ] {
            let s = level.as_str();
            assert_eq!(
                ThinkingLevel::from_str_insensitive(s),
                Some(level),
                "roundtrip failed for {s}"
            );
        }
    }

    #[test]
    fn thinking_level_budget_tokens_only_high_and_max() {
        assert_eq!(ThinkingLevel::Off.default_budget_tokens(), None);
        assert_eq!(ThinkingLevel::Minimal.default_budget_tokens(), None);
        assert_eq!(ThinkingLevel::Low.default_budget_tokens(), None);
        assert_eq!(ThinkingLevel::Medium.default_budget_tokens(), None);
        assert_eq!(ThinkingLevel::High.default_budget_tokens(), Some(10_000));
        assert_eq!(ThinkingLevel::Max.default_budget_tokens(), Some(50_000));
    }

    // Summary compaction spends extra model calls, so it stays opt-in.
    #[test]
    fn context_compression_config_defaults_to_disabled() {
        assert!(!ContextCompressionConfig::default().enabled);
    }

    #[test]
    fn thinking_level_default_is_medium() {
        assert_eq!(ThinkingLevel::default(), ThinkingLevel::Medium);
    }

    #[test]
    fn reasoning_effort_for_maps_levels_only_with_native_thinking() {
        let config = ThinkingConfig {
            default_level: ThinkingLevel::High,
            native_thinking: true,
            ..ThinkingConfig::default()
        };
        assert_eq!(
            config.reasoning_effort_for(ThinkingLevel::Off),
            Some("minimal")
        );
        assert_eq!(
            config.reasoning_effort_for(ThinkingLevel::Minimal),
            Some("minimal")
        );
        assert_eq!(config.reasoning_effort_for(ThinkingLevel::Low), Some("low"));
        assert_eq!(
            config.reasoning_effort_for(ThinkingLevel::Medium),
            Some("medium")
        );
        assert_eq!(
            config.reasoning_effort_for(ThinkingLevel::High),
            None,
            "the default level keeps the provider's configured effort"
        );
        assert_eq!(
            config.reasoning_effort_for(ThinkingLevel::Max),
            Some("xhigh")
        );

        let prompt_only = ThinkingConfig {
            native_thinking: false,
            ..config
        };
        assert_eq!(prompt_only.reasoning_effort_for(ThinkingLevel::Max), None);
    }

    #[test]
    fn thinking_profiles_save_and_reload_every_native_level_without_changing_budgets() {
        use crate::schema::{Config, RuntimeProfileConfig};
        let mut config = Config::default();
        for level in [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Max,
        ] {
            config.runtime_profiles.insert(
                level.as_str().into(),
                RuntimeProfileConfig {
                    thinking: ThinkingConfig {
                        default_level: level,
                        native_thinking: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        let reloaded: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for (name, profile) in config.runtime_profiles {
            let actual = &reloaded.runtime_profiles[&name].thinking;
            assert_eq!(actual.default_level, profile.thinking.default_level);
            assert_eq!(actual.native_thinking, profile.thinking.native_thinking);
            assert_eq!(
                actual.budget_tokens_for(actual.default_level),
                profile
                    .thinking
                    .budget_tokens_for(profile.thinking.default_level)
            );
        }
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn thinking_level_schema_variants_retain_the_existing_values() {
        assert_eq!(
            crate::helpers::enum_variants::<ThinkingLevel>(),
            "off, minimal, low, medium, high, max"
        );
        let _: zeroclaw_api::model_provider::ThinkingLevel = ThinkingLevel::Low;
    }

    /// The exported schema marks these `#[secret]` fields `x-secret`, which the
    /// generated config reference reads to show them as secrets.
    #[cfg(feature = "schema-export")]
    #[test]
    fn voice_call_and_gmail_push_credentials_are_x_secret_in_the_schema() {
        let voice = schemars::schema_for!(VoiceCallConfig).to_value();
        assert_eq!(
            voice["properties"]["auth_token"]["x-secret"],
            serde_json::json!(true),
            "channels.voice_call.<alias>.auth_token"
        );
        let gmail = schemars::schema_for!(GmailPushConfig).to_value();
        assert_eq!(
            gmail["properties"]["webhook_secret"]["x-secret"],
            serde_json::json!(true),
            "channels.gmail_push.<alias>.webhook_secret"
        );
    }
}

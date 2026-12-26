//! ZeroClaw API layer — trait definitions and shared types.

#![cfg_attr(not(test), deny(clippy::string_slice))]

pub mod agent;
pub mod asr;
pub mod attribution;
pub mod capability;
pub mod channel;
pub mod conversation_binding;
pub mod decision;
pub mod elicitation;
pub mod embedding;
pub mod goal;
pub mod grants;
pub mod hook;
pub mod ingress;
pub mod jsonrpc;
pub mod lifecycle;
pub mod link_provenance;
pub mod local_file_diff;
pub mod media;
pub mod memory_traits;
pub mod model_provider;
pub mod observability_traits;
pub mod peripherals_traits;
pub mod permission;
pub mod plan;
pub mod platform;
pub mod plugin;
pub mod plugin_egress;
pub mod plugin_key;
pub mod principal;
pub mod runtime_status;
pub mod runtime_traits;
pub mod schema;
pub mod session_events;
pub mod session_keys;
pub mod task;
pub mod tool;
pub mod tool_carrier;
pub mod tts;
pub mod turn_stop;
pub mod webhook;

use std::sync::Arc;

/// Admitted model policy for extracting protocol data embedded in text.
///
/// `reasoning = None` preserves the historical terminal-response policy. It
/// is distinct from `Some(false)`: the latter is an explicit model override
/// that keeps inline reasoning in the returned text. Configuration fields
/// remain ordinary booleans; this distinction exists only after resolution so
/// omitted configuration cannot accidentally change terminal classification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextExtraction {
    pub reasoning: Option<bool>,
    pub tool_calls: bool,
}

/// Resolver over the admitted configuration generation. No provider keeps a
/// second copy of model parsing policy.
pub type TextExtractionResolver = Arc<dyn Fn(&str) -> TextExtraction + Send + Sync>;
/// Reserved names for tools that manage durable session-prompt attachments.
/// Every policy and presentation boundary must use this single vocabulary.
pub const SESSION_PROMPT_TOOL_NAMES: [&str; 3] = [
    "session_prompt_list",
    "session_prompt_set",
    "session_prompt_delete",
];

/// Content-mutating subset of [`SESSION_PROMPT_TOOL_NAMES`]. Approval and
/// redaction boundaries use this vocabulary to keep list operations read-only.
pub const SESSION_PROMPT_MUTATION_TOOL_NAMES: [&str; 2] =
    ["session_prompt_set", "session_prompt_delete"];

/// Whether an approval request is the dedicated one-time confirmation for a
/// session-prompt mutation. The producer sets this marker explicitly; the
/// approval adapters must not infer policy from unrelated payload fields.
pub fn is_strict_session_prompt_approval(request: &crate::channel::ChannelApprovalRequest) -> bool {
    request.strict_session_prompt_approval
}

tokio::task_local! {
    /// Current thread/sender ID for per-sender rate limiting.
    /// Set by the agent loop, read by SecurityPolicy.
    pub static TOOL_LOOP_THREAD_ID: Option<String>;

    /// Override for tool choice mode, set by the agent loop.
    /// Read by model_providers that support native tool calling.
    pub static TOOL_CHOICE_OVERRIDE: Option<String>;

    /// Canonical storage key for the currently active session. It may include
    /// a storage-domain prefix not present in the caller-visible session ID.
    /// Scoped by gateway and channel turns, read by session-scoped tools.
    pub static TOOL_LOOP_SESSION_KEY: Option<String>;

    /// Caller-visible session ID for child-process environment forwarding,
    /// external conversation attribution, and provider session affinity.
    /// This remains distinct from `TOOL_LOOP_SESSION_KEY` when a storage
    /// backend namespaces its keys.
    pub static TOOL_LOOP_SESSION_ID: Option<String>;

    /// Capability marker for primary durable chat turns. It is deliberately
    /// absent from ACP, one-shot, delegate, cron, and auxiliary executions so
    /// session prompt tools cannot create unsupported attachment records.
    pub static TOOL_LOOP_SESSION_PROMPTS_ALLOWED: bool;

    /// The conversation the current turn is serving, when its surface
    /// supports conversation binding. Scoped beside `TOOL_LOOP_SESSION_KEY`
    /// by that surface; read by tools that record a binding.
    pub static TOOL_LOOP_ACTIVE_CONVERSATION:
        Option<crate::conversation_binding::ActiveConversation>;

    /// Native extended thinking parameters, set by the outer orchestration
    /// functions and read by `run_tool_call_loop` when building `ChatRequest`.
    pub static NATIVE_THINKING_OVERRIDE: Option<crate::model_provider::NativeThinkingParams>;

    /// Per-call response parsing policy. The runtime admits this from the
    /// selected Config generation; provider/reliability code reads it while
    /// classifying a response and never stores a config snapshot.
    pub static TEXT_EXTRACTION_RESOLVER:
        Option<TextExtractionResolver>;
    /// Selected native reasoning level for the current turn, scoped by its
    /// orchestration owner and copied into each provider `ChatRequest`.
    /// Independent of the legacy token-budget override above.
    pub static NATIVE_THINKING_LEVEL: Option<crate::model_provider::ThinkingLevel>;

    /// Native level for a single-call delegate's legacy `chat_with_system`
    /// request. Only that delegate call scopes it; OpenAI leaves read it there
    /// instead of the turn carrier so auxiliary one-shot calls stay isolated.
    pub static ONE_SHOT_NATIVE_THINKING_LEVEL: Option<crate::model_provider::ThinkingLevel>;
    /// The conversation's link provenance store, scoped by the turn loop.
    /// Tools that return outside content record links into it; fetch tools
    /// check their target against it. See [`link_provenance`].
    pub static TOOL_LOOP_LINK_PROVENANCE:
        Option<std::sync::Arc<crate::link_provenance::LinkProvenance>>;

    /// Reasoning effort (`minimal` through `xhigh`) for the current turn,
    /// derived from its thinking level and scoped beside
    /// `NATIVE_THINKING_OVERRIDE`. OpenAI-style providers send it in place of
    /// their configured `reasoning_effort`, under the same model eligibility
    /// rules.
    pub static REASONING_EFFORT_OVERRIDE: Option<&'static str>;
}

pub async fn scope_text_extraction<F>(
    resolver: Option<TextExtractionResolver>,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    TEXT_EXTRACTION_RESOLVER.scope(resolver, future).await
}

pub fn text_extraction_for(model: &str) -> TextExtraction {
    TEXT_EXTRACTION_RESOLVER
        .try_with(|resolver| {
            resolver
                .as_ref()
                .map(|resolve| resolve(model))
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

/// The current turn's [`REASONING_EFFORT_OVERRIDE`]; `None` outside a scope.
/// Read it before spawning: task-locals do not cross `spawn!`.
pub fn reasoning_effort_override() -> Option<&'static str> {
    REASONING_EFFORT_OVERRIDE
        .try_with(|effort| *effort)
        .ok()
        .flatten()
}

/// Read the native level bound to this turn, or `None` outside a turn scope.
pub fn current_native_thinking_level() -> Option<model_provider::ThinkingLevel> {
    NATIVE_THINKING_LEVEL
        .try_with(|level| *level)
        .ok()
        .flatten()
}

/// Read the native level bound to a single-call delegate request.
pub fn current_one_shot_native_thinking_level() -> Option<model_provider::ThinkingLevel> {
    ONE_SHOT_NATIVE_THINKING_LEVEL
        .try_with(|level| *level)
        .ok()
        .flatten()
}

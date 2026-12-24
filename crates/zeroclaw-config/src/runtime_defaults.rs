//! Built-in runtime defaults: the value an agent gets for a runtime setting
//! its runtime profile leaves unset, or sets to the `0` "inherit" sentinel
//! where the field documents one.
//!
//! This module is the single definition of those values. `ResolvedRuntime`'s
//! `Default`, the `Config::effective_*` resolvers, and the runtime's own
//! fallbacks (the tool-loop iteration guard, delegation, the channel history
//! fallback, memory recall) reference these constants instead of repeating the
//! numbers, so changing a default is a one-line change here.
//!
//! The context-window stand-in for a model whose window is unknown lives
//! next to its documentation as
//! [`UNCONFIGURED_CONTEXT_WINDOW_FALLBACK`](crate::schema::UNCONFIGURED_CONTEXT_WINDOW_FALLBACK).

/// Tool-call iterations per user message (`max_tool_iterations`; `0` inherits
/// this value).
pub const MAX_TOOL_ITERATIONS: usize = 10;

/// History retained per session (`max_history_messages`). Agent sessions
/// count complete turns; channel caches count message rows.
pub const MAX_HISTORY_MESSAGES: usize = 50;

/// Delegation recursion depth (`max_delegation_depth`; `0` inherits this
/// value).
pub const MAX_DELEGATION_DEPTH: u32 = 3;

/// Whether a delegated run uses the agentic tool loop (`agentic`).
pub const AGENTIC: bool = false;

/// Compact prompt assembly (`compact_context`).
pub const COMPACT_CONTEXT: bool = true;

/// Parallel tool execution per iteration (`parallel_tools`).
pub const PARALLEL_TOOLS: bool = false;

/// Memory entries recalled per turn (`memory_recall_limit`; `0` means no
/// limit).
pub const MEMORY_RECALL_LIMIT: usize = 5;

/// Characters kept from one tool result (`max_tool_result_chars`).
pub const MAX_TOOL_RESULT_CHARS: usize = 50_000;

/// Completed turns whose tool calls and results stay in the next request
/// (`keep_tool_context_turns`).
pub const KEEP_TOOL_CONTEXT_TURNS: usize = 2;

/// System prompt character cap (`max_system_prompt_chars`; `0` means no cap).
pub const MAX_SYSTEM_PROMPT_CHARS: usize = 0;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        AliasedAgentConfig, Config, ResolvedRuntime, RuntimeProfileConfig,
        UNCONFIGURED_CONTEXT_WINDOW_FALLBACK,
    };

    fn assert_runtime_defaults(resolved: &ResolvedRuntime, case: &str) {
        assert_eq!(resolved.max_tool_iterations, MAX_TOOL_ITERATIONS, "{case}");
        assert_eq!(
            resolved.max_history_messages, MAX_HISTORY_MESSAGES,
            "{case}"
        );
        assert_eq!(resolved.compact_context, COMPACT_CONTEXT, "{case}");
        assert_eq!(resolved.parallel_tools, PARALLEL_TOOLS, "{case}");
        assert_eq!(
            resolved.max_tool_result_chars, MAX_TOOL_RESULT_CHARS,
            "{case}"
        );
        assert_eq!(
            resolved.keep_tool_context_turns, KEEP_TOOL_CONTEXT_TURNS,
            "{case}"
        );
        assert_eq!(
            resolved.max_system_prompt_chars, MAX_SYSTEM_PROMPT_CHARS,
            "{case}"
        );
        assert_eq!(
            resolved.model_context_window, UNCONFIGURED_CONTEXT_WINDOW_FALLBACK,
            "{case}"
        );
    }

    /// The built-in fallback, an agent with no runtime profile, and an agent
    /// whose profile leaves every tunable unset all resolve to the values
    /// defined in this module.
    #[test]
    fn unset_runtime_settings_resolve_to_runtime_defaults() {
        assert_runtime_defaults(&ResolvedRuntime::default(), "ResolvedRuntime::default");

        let mut config = Config::default();
        config.agents.insert(
            "plain".to_string(),
            AliasedAgentConfig {
                enabled: true,
                ..AliasedAgentConfig::default()
            },
        );
        config
            .runtime_profiles
            .insert("empty".to_string(), RuntimeProfileConfig::default());
        config.agents.insert(
            "profiled".to_string(),
            AliasedAgentConfig {
                enabled: true,
                runtime_profile: "empty".into(),
                ..AliasedAgentConfig::default()
            },
        );

        for alias in ["plain", "profiled"] {
            let agent = config
                .resolved_agent_config(alias)
                .expect("agent was inserted above");
            assert_runtime_defaults(&agent.resolved, alias);
            assert_eq!(
                config.effective_memory_recall_limit(alias),
                MEMORY_RECALL_LIMIT,
                "{alias}"
            );
        }
        assert_eq!(RuntimeProfileConfig::default().agentic, AGENTIC);
    }

    /// Pins today's values. A change here is a change of default and needs
    /// its own decision, changelog entry and migration note.
    #[test]
    fn runtime_default_values_are_pinned() {
        assert_eq!(MAX_TOOL_ITERATIONS, 10);
        assert_eq!(MAX_HISTORY_MESSAGES, 50);
        assert_eq!(MAX_DELEGATION_DEPTH, 3);
        const { assert!(!AGENTIC) };
        const { assert!(COMPACT_CONTEXT) };
        const { assert!(!PARALLEL_TOOLS) };
        assert_eq!(MEMORY_RECALL_LIMIT, 5);
        assert_eq!(MAX_TOOL_RESULT_CHARS, 50_000);
        assert_eq!(KEEP_TOOL_CONTEXT_TURNS, 2);
        assert_eq!(MAX_SYSTEM_PROMPT_CHARS, 0);
    }
}

//! Per-caller loop behaviour knobsconsolidation).

use std::collections::HashSet;
use std::sync::Arc;

use zeroclaw_config::scattered_types::ContextCompressionConfig;
use zeroclaw_config::schema::{StreamReasoningMode, ToolStatusMode};

/// How to handle max-tool-iteration exhaustion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaxIterationBehavior {
    /// Ask the LLM for a tools-free final summary (channel/CLI behaviour).
    #[default]
    GracefulSummary,
    /// Bail with "exceeded maximum tool iterations" (embedder control signal).
    ErrorAtCap,
}

/// Explicit knobs for per-caller loop behaviour.
#[derive(Debug, Clone)]
pub struct LoopKnobs {
    pub dedup_enabled: bool,
    pub max_iteration_behavior: MaxIterationBehavior,
    pub detect_protocol_without_tools: bool,
    /// Controls whether provider reasoning deltas are reflected into the
    /// draft/status surface. Raw reasoning is opt-in; the default only emits a
    /// liveness tick so existing channel progress remains privacy-preserving.
    pub draft_reasoning: StreamReasoningMode,
    /// Tool-round progress status behavior on streaming channel drafts.
    pub tool_status_mode: ToolStatusMode,
    /// Physical provider references admitted for this automatically routed
    /// turn. Side routes such as a dedicated vision provider must satisfy the
    /// same boundary as the primary/fallback chain.
    pub provider_attempt_allowlist: Option<Arc<HashSet<String>>>,
    /// The caller judges steering itself (memory write, sender authority,
    /// tool ceiling) and lends the receiver only so the loop can see that a
    /// message is waiting. After each tool round the loop then stops with
    /// `SteeringPending` instead of draining, so the message reaches
    /// the model at the next step rather than after the final answer.
    pub yield_to_steering: bool,
    /// Turn-end summary compaction. Only callers that keep the loop's
    /// rewritten history for their next turn may set it: a caller that
    /// rebuilds history from its own store would pay for a summary every turn.
    pub summary_compaction: Option<SummaryCompaction>,
}

impl Default for LoopKnobs {
    fn default() -> Self {
        Self {
            dedup_enabled: true,
            max_iteration_behavior: MaxIterationBehavior::GracefulSummary,
            detect_protocol_without_tools: true,
            draft_reasoning: StreamReasoningMode::Status,
            tool_status_mode: ToolStatusMode::default(),
            provider_attempt_allowlist: None,
            yield_to_steering: false,
            summary_compaction: None,
        }
    }
}

/// The `context_compression` settings shared by manual and automatic summaries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SummaryCompaction {
    pub threshold_ratio: f64,
    pub protect_first_n: usize,
    pub summary_max_chars: usize,
    pub source_max_chars: usize,
    pub timeout_secs: u64,
    pub tool_result_chars: usize,
    /// Whole-turn cap from `max_history_messages`. Compaction also fires when
    /// the conversation exceeds this cap, even if tokens are still below
    /// `threshold_ratio`.
    pub max_history_turns: usize,
}

impl SummaryCompaction {
    /// `None` unless `context_compression.enabled` is set.
    #[must_use]
    pub fn from_config(
        config: &ContextCompressionConfig,
        max_history_turns: usize,
    ) -> Option<Self> {
        config
            .enabled
            .then(|| Self::for_summary(config, max_history_turns))
    }

    /// Explicit requests use the same limits without enabling automatic calls.
    pub(crate) fn for_summary(config: &ContextCompressionConfig, max_history_turns: usize) -> Self {
        Self {
            protect_first_n: config.protect_first_n,
            threshold_ratio: config.threshold_ratio,
            summary_max_chars: config.summary_max_chars,
            source_max_chars: config.source_max_chars,
            timeout_secs: config.timeout_secs,
            tool_result_chars: config.tool_result_retrim_chars,
            max_history_turns,
        }
    }

    /// True when the conversation already holds more complete turns than the
    /// configured cap, so the later count trim would drop the oldest turns.
    #[must_use]
    pub(crate) fn exceeds_turn_limit(self, turn_count: usize) -> bool {
        turn_count > 1 && turn_count > self.max_history_turns
    }

    /// Total turns kept when compaction fires because of the turn cap.
    /// Eighty percent of the cap, matching the token-trigger tail, so the
    /// next few turns do not compact again immediately. A cap of `0` still
    /// keeps the newest complete turn.
    #[must_use]
    pub(crate) fn turn_limit_keep(self) -> usize {
        (self.max_history_turns.max(1) * 4 / 5).max(1)
    }
}

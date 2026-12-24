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
    /// What to emit as the tool-round progress status on streaming channel
    /// drafts. Defaults to a user-friendly liveness line; detailed exposes the
    /// internal tool-call count only when explicitly configured.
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
            tool_status_mode: ToolStatusMode::Thinking,
            provider_attempt_allowlist: None,
            yield_to_steering: false,
            summary_compaction: None,
        }
    }
}

/// The `context_compression` settings turn-end summary compaction reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SummaryCompaction {
    pub threshold_ratio: f64,
    pub summary_max_chars: usize,
    pub source_max_chars: usize,
    pub timeout_secs: u64,
    pub tool_result_chars: usize,
}

impl SummaryCompaction {
    /// `None` unless `context_compression.enabled` is set.
    #[must_use]
    pub fn from_config(config: &ContextCompressionConfig) -> Option<Self> {
        config.enabled.then_some(Self {
            threshold_ratio: config.threshold_ratio,
            summary_max_chars: config.summary_max_chars,
            source_max_chars: config.source_max_chars,
            timeout_secs: config.timeout_secs,
            tool_result_chars: config.tool_result_retrim_chars,
        })
    }
}

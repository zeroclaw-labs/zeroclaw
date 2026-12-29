use crate::model_provider::ConversationMessage;
use crate::plan::PlanEntry;
use std::fmt;

/// Structured metadata for a tool that produced a file artifact (e.g.
/// `deliver_file`). Carried on [`TurnEvent::ToolResult`] so a channel attaches
/// the file from typed fields instead of parsing a text trailer out of the
/// free-form `output` string. Trailer parsing let a crafted filename forge the
/// delivered path (arbitrary-file-read / confused-deputy class).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolArtifact {
    /// Absolute path of the delivered file on the agent host.
    pub path: String,
    /// Stable citation URI the client can reference (e.g. `attachment://…`).
    pub uri: String,
    /// Original filename.
    pub filename: String,
    /// Human-readable chat label; defaults to the filename.
    pub title: String,
    /// MIME type.
    pub mime: String,
    /// Size in bytes.
    pub size: u64,
}

impl ToolArtifact {
    /// Build from a tool's structured `output_data` when it declares a delivered
    /// file (`delivered: true` with a non-empty `path`). Returns `None` for any
    /// other structured output, keeping this a channel-neutral convention rather
    /// than a hook tied to one tool name.
    pub fn from_delivered_data(data: &serde_json::Value) -> Option<Self> {
        if data.get("delivered").and_then(serde_json::Value::as_bool) != Some(true) {
            return None;
        }
        let field = |key: &str| {
            data.get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let path = field("path");
        if path.is_empty() {
            return None;
        }
        Some(Self {
            uri: field("uri"),
            filename: field("filename"),
            title: field("title"),
            mime: field("mimeType"),
            size: data
                .get("bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            path,
        })
    }
}

/// Provenance of a token count carried on a history-trim event. Lets clients
/// distinguish provider-reported usage from a local estimate and from a mix of
/// the two (the reported-budget trim path scales an estimate to a
/// provider-reported figure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub enum TokenCountSource {
    /// Count comes from provider-reported usage.
    Provider,
    /// Count is locally estimated.
    #[serde(rename = "estimate")]
    Estimated,
    /// Count is calibrated from provider-reported usage and a local estimate.
    Calibrated,
}

impl TokenCountSource {
    /// Wire value used by the WS, SSE, RPC, and ACP surfaces.
    pub fn as_str(&self) -> &'static str {
        match self {
            TokenCountSource::Provider => "provider",
            TokenCountSource::Estimated => "estimate",
            TokenCountSource::Calibrated => "calibrated",
        }
    }
}

/// The cost-limit period a [`TurnEvent::BudgetWarning`] refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub enum BudgetWarningPeriod {
    Day,
    Month,
}

#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum TurnEvent {
    /// A text chunk from the LLM response (may arrive many times).
    Chunk {
        delta: String,
    },
    /// A native Chat reply fragment. The occurrence is provisional until this
    /// exact segment is accepted as a canonical row and persisted.
    NativeReplyChunk {
        delta: String,
        reply_occurrence: String,
    },
    /// A reasoning/thinking chunk from a thinking model (may arrive many times).
    Thinking {
        delta: String,
    },
    /// The agent is invoking a tool.
    ToolCall {
        /// Stable correlation ID shared with the matching [`TurnEvent::ToolResult`].
        id: String,
        name: String,
        args: serde_json::Value,
    },
    /// A tool has returned a result.
    ToolResult {
        /// Stable correlation ID shared with the originating [`TurnEvent::ToolCall`].
        id: String,
        name: String,
        output: String,
        /// Typed metadata for a file-producing tool (e.g. `deliver_file`), so
        /// channels attach the file structurally instead of parsing `output`.
        /// `None` for ordinary tools.
        artifact: Option<ToolArtifact>,
    },
    /// Temporary file contents for an admitted local client. Never project this
    /// event into ordinary tool output, logs, or persisted conversation history.
    LocalFileDiff {
        /// Correlation ID of the successful file-write result.
        id: String,
        diff: crate::local_file_diff::LocalFileDiff,
    },
    Plan {
        entries: Vec<PlanEntry>,
    },
    ApprovalRequest {
        /// Correlation ID. The matching response frame must echo it.
        request_id: String,
        tool_name: String,
        /// Human-readable, secret-redacted summary of the tool arguments.
        /// Synthesised by `crate::approval::summarize_args`; never the raw
        /// `args` value.
        arguments_summary: String,
        /// The call's structured arguments with secret-looking keys redacted,
        /// so the approver can see every value before answering. Only the
        /// gateway WebSocket approval channel fills it today. The same viewer
        /// gets a `ToolCall` event with the args only if the call is approved
        /// and runs; for a denied or timed-out call this is the only full
        /// view. `None` when the arguments are too large or the surface does
        /// not send them. Values can hold untrusted text the model copied in,
        /// so a client renders them as text, never as markup.
        arguments: Option<serde_json::Value>,
        /// How long the channel will wait before auto-denying.
        timeout_secs: u64,
    },
    /// Older whole turns were dropped to fit either the context token budget or
    /// the configured turn limit. Surfaces a user-visible "context was cut
    /// here" marker so trimming is never silent. Emitted whenever a trim occurs.
    HistoryTrimmed {
        dropped_messages: usize,
        dropped_turns: usize,
        kept_turns: usize,
        reason: String,
        /// Configured context token budget in effect at trim time. `None` for
        /// message-limit trims, which carry no token accounting.
        token_budget: Option<u64>,
        /// Token count before trimming.
        tokens_before: Option<u64>,
        /// Token count after trimming.
        tokens_after: Option<u64>,
        /// Provenance of `tokens_before`.
        tokens_before_source: Option<TokenCountSource>,
        /// Provenance of `tokens_after`.
        tokens_after_source: Option<TokenCountSource>,
        /// The retained provider-facing request cannot be brought under the
        /// configured budget because only the protected newest turn (plus
        /// tool schemas) remains. History MAY have been trimmed on the way to
        /// that floor, so this flag — not `dropped_messages == 0` — is the
        /// authoritative "unsatisfiable" signal. `None`/absent for ordinary
        /// trims.
        unsatisfiable_floor: Option<bool>,
        /// Native RPC-only provider context captured by the owning turn before
        /// the trim is announced. Wire and observer adapters deliberately
        /// ignore this field; it is never serialized as a turn event.
        retained_context: Option<RetainedContextSnapshot>,
    },
    /// Recorded spend has reached `cost.warn_at_percent` of a shared daily or
    /// monthly limit. Non-blocking: the turn continues. Emitted at most once
    /// per turn, before the first provider call that sees the warning.
    BudgetWarning {
        /// Spend recorded in `period` before this turn's next call.
        current_usd: f64,
        /// Configured limit for `period`.
        limit_usd: f64,
        /// Which limit is near.
        period: BudgetWarningPeriod,
    },
    /// Per-attempt token usage and cost. A turn may emit several events for a
    /// call when the provider reports server-side fallback attempts. Missing
    /// token counts are unavailable, not zero. A zero event cost can mean
    /// either known zero or unpriced usage; the event alone cannot distinguish
    /// them. A missing event cost is unavailable.
    /// The `provider_ref` and `model` identify the attempt for cost
    /// attribution; context limits remain those of the dispatched route.
    ///
    /// For vision routing and reliable fallback, these carry the actual served
    /// provider and model. For dynamic routing models (e.g. `openrouter/auto`)
    /// where the provider selects the concrete model and the `ModelProvider`
    /// trait cannot expose the response-reported model, `model` carries the
    /// requested routing model (e.g. `openrouter/auto`) rather than the
    /// upstream-selected concrete model. An unidentified attempt can instead
    /// use the display label `(unattributed)`, which is not proof of identity:
    /// a real model could have the same name.
    Usage {
        input_tokens: Option<u64>,
        /// Tokens served from the provider's prompt cache (e.g. Anthropic
        /// `cache_read_input_tokens`, OpenAI `cached_tokens`). Subset of
        /// `input_tokens` — adding would double-count.
        cached_input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost_usd: Option<f64>,
        /// Proactive trim threshold resolved for the dispatched route. It may
        /// differ from the reported serving model's limit after server-side
        /// fallback. Zero means proactive trimming is disabled.
        context_token_budget: Option<u64>,
        /// Configured full context capacity for that same dispatched route.
        /// `None` means the runtime used the compatibility fallback because no
        /// authoritative capacity was configured.
        model_context_window: Option<u64>,
        /// The `<type>.<alias>` config reference of the provider that served
        /// this call. Used for accurate context window resolution and cost
        /// attribution when vision routing or provider switches are active.
        provider_ref: String,
        /// The model attributed to this attempt. It may be `(unattributed)`
        /// when the provider did not establish one. Vision or reliable
        /// fallback may select a model different from the turn-start model.
        model: String,
        /// Model selected on `provider_ref` for follow-up requests, only when
        /// the accepted reply did not establish a serving model. In that case
        /// `model` is a display label. Never use this field for accounting.
        accepted_route_model: Option<String>,
        /// Whether this usage event corresponds to the semantically accepted
        /// response (`true`) or a rejected attempt (`false`). Rejected
        /// attempts are billing-only telemetry; they do not update the accepted
        /// context snapshot (ACP session token count, context-meter ceiling).
        accepted: bool,
        /// Locally estimated prompt size, published **only** when the provider
        /// omitted `input_tokens`. Local OpenAI-compatible servers (llama.cpp
        /// and similar) routinely omit `usage`, which leaves a context meter
        /// with a budget but no numerator.
        ///
        /// This is **not** measured usage and carries a different contract
        /// from every other field on this event:
        ///
        /// - It must never be billed, summed into provider usage totals, or
        ///   persisted as a provider token count.
        ///   Accounting and persistence consumers read `input_tokens`, which
        ///   stays `None` exactly when the provider reported nothing.
        /// - A consumer rendering a context meter may use it as a display
        ///   numerator, and must label it as an estimate
        ///   (`TokenCountSource::Estimated`) rather than provider-reported.
        /// - It is an approximation in both directions, not a bound. The
        ///   history heuristic does not price separately supplied native tool
        ///   schemas, so a tool-heavy request reads low; its byte-count and
        ///   fixed-per-image costs can also read high against a provider's
        ///   real tokenizer. That is acceptable for a labelled display value
        ///   and is not acceptable for accounting — another reason it is kept
        ///   off `input_tokens`.
        /// - When the provider reported `cached_input_tokens` without a total,
        ///   that subset is a known minimum for the prompt and the estimate is
        ///   floored at it, so the meter cannot read near-zero for a prompt
        ///   already known to be large.
        ///
        /// `None` means either the provider reported a real count (use
        /// `input_tokens`) or no estimate could be formed.
        estimated_input_tokens: Option<u64>,
    },
    /// A tool call made by a foreground delegate sub-agent, forwarded to the
    /// parent turn so a client can show what a running child is doing.
    ///
    /// Live only: it is never written to history or the turn checkpoint, and
    /// it carries summaries, not the child's full arguments or output.
    DelegateActivity(DelegateActivity),
}

/// One child tool call start or finish, attributed to the parent's delegate
/// call. See [`TurnEvent::DelegateActivity`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct DelegateActivity {
    /// The parent turn's `delegate` tool call this activity belongs to.
    pub parent_tool_call_id: String,
    /// The delegate agent that made the call.
    pub agent: String,
    /// Nesting below the parent's delegate call: 0 for its direct child,
    /// 1 for a child of that child, and so on.
    pub depth: u32,
    /// The child's own tool call id, shared by its start and finish.
    pub tool_call_id: String,
    pub tool_name: String,
    #[serde(flatten)]
    pub phase: DelegateActivityPhase,
}

/// Whether a [`DelegateActivity`] reports a call starting or finishing.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum DelegateActivityPhase {
    Started {
        /// Secret-redacted, bounded summary of the call's arguments.
        arguments_summary: String,
    },
    Finished {
        success: bool,
        /// Bounded, credential-scrubbed preview of the call's output.
        output_preview: String,
    },
}

/// Provider-facing context captured at a trim boundary. This remains attached
/// to the internal turn event so the serial RPC consumer can persist it before
/// forwarding the public trim notice without borrowing the live agent again.
#[derive(Clone)]
pub struct RetainedContextSnapshot {
    pub retained_messages: Vec<ConversationMessage>,
    pub breadcrumb: bool,
}

impl fmt::Debug for RetainedContextSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RetainedContextSnapshot")
            .field("retained_messages", &self.retained_messages.len())
            .field("breadcrumb", &self.breadcrumb)
            .finish()
    }
}

#[cfg(test)]
mod plan_event_tests {
    use super::*;
    use crate::plan::{PlanEntry, PlanPriority, PlanStatus};

    #[test]
    fn plan_turn_event_carries_entries() {
        let ev = TurnEvent::Plan {
            entries: vec![PlanEntry {
                content: "Step one".to_string(),
                status: PlanStatus::Pending,
                priority: PlanPriority::Medium,
                active_form: None,
            }],
        };
        match ev {
            TurnEvent::Plan { entries } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].content, "Step one");
            }
            _ => panic!("expected TurnEvent::Plan"),
        }
    }
}

#[cfg(test)]
mod tool_artifact_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projects_delivered_data_into_typed_fields() {
        let data = json!({
            "delivered": true,
            "uri": "attachment://deliver/report.pdf",
            "path": "/ws/uploads/ab.pdf",
            "filename": "report.pdf",
            "title": "Quarterly report",
            "mimeType": "application/pdf",
            "bytes": 1234,
        });
        let a = ToolArtifact::from_delivered_data(&data).expect("delivered data yields artifact");
        assert_eq!(a.path, "/ws/uploads/ab.pdf");
        assert_eq!(a.uri, "attachment://deliver/report.pdf");
        assert_eq!(a.filename, "report.pdf");
        assert_eq!(a.title, "Quarterly report");
        assert_eq!(a.mime, "application/pdf");
        assert_eq!(a.size, 1234);
    }

    #[test]
    fn non_delivered_data_is_ignored() {
        // Ordinary structured tool output must not be mistaken for a file artifact.
        assert!(ToolArtifact::from_delivered_data(&json!({"result": 42})).is_none());
        assert!(
            ToolArtifact::from_delivered_data(&json!({"delivered": false, "path": "/x"})).is_none()
        );
    }

    #[test]
    fn delivered_without_path_is_ignored() {
        assert!(ToolArtifact::from_delivered_data(&json!({"delivered": true})).is_none());
        assert!(
            ToolArtifact::from_delivered_data(&json!({"delivered": true, "path": ""})).is_none()
        );
    }
}

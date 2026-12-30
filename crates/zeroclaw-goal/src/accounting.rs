//! Goal-owned contracts for fencing and settling provider operations.

use std::sync::Arc;

use async_trait::async_trait;
use zeroclaw_api::model_provider::TokenUsage;

use crate::control::GoalExecutionScope;
use crate::task::GoalDispatchStart;

/// A Goal operation was refused because its exact execution scope is no longer
/// running. The committed lifecycle transition, not this refusal, decides the
/// execution outcome. Budget refusals do not themselves commit a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GoalOperationFenced {
    message: &'static str,
}

impl GoalOperationFenced {
    /// The canonical session no longer has a current Goal task.
    pub const NO_CURRENT_TASK: Self = Self {
        message: "Goal session no longer has a current task",
    };

    /// The current task differs from the task bound to the execution scope.
    pub const STALE_TASK: Self = Self {
        message: "Goal task identity is stale",
    };

    /// The bound Goal has left its running state.
    pub const NOT_RUNNING: Self = Self {
        message: "Goal task is not running",
    };

    /// The bound Goal has moved to a different execution epoch.
    pub const STALE_EPOCH: Self = Self {
        message: "Goal execution epoch is stale",
    };

    /// Durable pending-operation admission rejected the exact execution fence.
    pub const ADMISSION_FENCE_LOST: Self = Self {
        message: "Goal operation admission lost its execution fence",
    };

    /// Durable tool-batch admission rejected the exact execution fence before
    /// any tool in the batch started.
    pub const TOOL_BATCH_FENCE_LOST: Self = Self {
        message: "Goal tool batch lost its execution fence",
    };

    /// The parent paired a synchronous delegate reply or progress report
    /// after an operator pause. The controller still owns durable settlement.
    pub const DELEGATE_PAUSED: Self = Self {
        message: "Goal foreground delegation stopped at the operator pause",
    };

    /// A completed parent checkpoint must be the sole outcome, never a
    /// subordinate cause of a child, pairing, or cleanup failure.
    #[must_use]
    pub fn is_delegate_pause(error: &anyhow::Error) -> bool {
        error.chain().len() == 1 && error.downcast_ref::<Self>() == Some(&Self::DELEGATE_PAUSED)
    }

    /// Defer a model-admission refusal or a paired delegate pause to the
    /// execution owner. The type does not prove a clean pause: the owner
    /// must verify the durable fence and settlement first.
    #[must_use]
    pub fn defer_model_admission_error(error: &anyhow::Error) -> bool {
        Self::is_delegate_pause(error)
            || matches!(
                Self::sole_refusal(error),
                Some(
                    &Self::NO_CURRENT_TASK
                        | &Self::STALE_TASK
                        | &Self::NOT_RUNNING
                        | &Self::STALE_EPOCH
                        | &Self::ADMISSION_FENCE_LOST
                )
            )
    }

    /// Recognize the refusal before dispatch, directly or as the sole cause
    /// of a foreground child error. Additional context may describe a real
    /// timeout, settlement failure, or integrity error; don't relabel it.
    #[must_use]
    pub fn is_unstarted_tool_batch_refusal(error: &anyhow::Error) -> bool {
        Self::sole_refusal(error) == Some(&Self::TOOL_BATCH_FENCE_LOST)
    }

    fn sole_refusal(error: &anyhow::Error) -> Option<&Self> {
        let simple = match error.chain().len() {
            1 => true,
            2 => error.is::<zeroclaw_api::tool::GoalChildOperationError>(),
            _ => false,
        };
        if simple {
            error.root_cause().downcast_ref::<Self>()
        } else {
            None
        }
    }
}

impl std::fmt::Display for GoalOperationFenced {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for GoalOperationFenced {}

/// Read-only task-attributed totals from the canonical usage ledger.
///
/// `cost_usd` is absent only when the ledger's accumulated currency value
/// cannot be represented as a finite number. `pricing_available` remains
/// independent from `ledger_complete`: valid ledger rows can still lack a
/// usable price.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GoalUsageTotals {
    pub total_tokens: u64,
    pub cost_usd: Option<f64>,
    pub pricing_available: bool,
    pub ledger_complete: bool,
}

/// Runtime adapter for reading known task totals without giving Goal a
/// dependency on the concrete ledger implementation.
#[async_trait]
pub trait GoalUsageTotalsReader: Send + Sync {
    async fn read_for_task(&self, task_id: &str) -> anyhow::Result<GoalUsageTotals>;
}

/// The Goal's own budget refused an operation without changing its lifecycle.
#[derive(Debug)]
pub struct GoalBudgetExhausted {
    source: zeroclaw_api::turn_stop::TurnStop,
}

impl Default for GoalBudgetExhausted {
    fn default() -> Self {
        Self {
            source: zeroclaw_api::turn_stop::TurnStop::fatal(
                zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted,
                "Goal usage has reached its effective budget",
            ),
        }
    }
}

impl std::fmt::Display for GoalBudgetExhausted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Goal budget is exhausted")
    }
}

impl std::error::Error for GoalBudgetExhausted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Evidence that a spend gate refused a Goal operation before
/// dispatch. A clean tool phase means no tool batch has started in this turn.
#[derive(Debug)]
pub struct GoalOrdinarySpendRefusal {
    source: anyhow::Error,
    clean_tool_phase: bool,
}

impl GoalOrdinarySpendRefusal {
    /// Retain the original refusal and whether no tool batch has started.
    #[must_use]
    pub fn new(source: anyhow::Error, clean_tool_phase: bool) -> Self {
        Self {
            source,
            clean_tool_phase,
        }
    }

    /// Whether no tool batch had started before this refusal.
    #[must_use]
    pub fn clean_tool_phase(&self) -> bool {
        self.clean_tool_phase
    }
}

impl std::fmt::Display for GoalOrdinarySpendRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The stop detail supplies the pause blocker. A distinct wrapper
        // message keeps the original detail from appearing twice in the chain.
        formatter.write_str(if self.clean_tool_phase {
            "Goal ordinary spend admission refused with a checked clean tool phase"
        } else {
            "Goal ordinary spend admission refused without a clean tool phase"
        })
    }
}

impl std::error::Error for GoalOrdinarySpendRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Goal accounting made incomplete by an observed condition, closing admission
/// to every further Goal-owned model call. Delivered errors retain their original
/// detail; failures retained by an accounting owner are scrubbed before reuse.
/// Display shows only this diagnostic. An attached cause is available as the source.
#[derive(Clone, Debug)]
pub struct GoalAccountingFailure {
    message: String,
    state: crate::task::GoalAccountingState,
    pending: bool,
    source: Option<Arc<anyhow::Error>>,
}

/// Whether an unsettled operation had entered provider dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalUnsettledOperation {
    NeverDispatched,
    Dispatched,
}

impl GoalAccountingFailure {
    /// Report accounting errors after known usage and its classification are durable.
    #[must_use]
    pub fn settled(state: crate::task::GoalAccountingState, causes: &[String]) -> Self {
        use crate::task::GoalAccountingState;

        let label = match state {
            GoalAccountingState::Complete => "complete",
            GoalAccountingState::Missing => "missing",
            GoalAccountingState::Invalid => "invalid",
            GoalAccountingState::OutcomeUnknown => "outcome-unknown",
        };
        Self {
            message: format!(
                "Goal accounting is {label} after a durable usage settlement; no further Goal model call will be admitted: {}",
                causes.join("; ")
            ),
            state,
            pending: false,
            source: None,
        }
    }

    /// Name the durable conditions that prevent another Goal-owned model call.
    #[must_use]
    pub fn incomplete(state: crate::task::GoalAccountingState, pending: bool) -> Self {
        use crate::task::GoalAccountingState;

        let mut conditions = Vec::new();
        match state {
            GoalAccountingState::Complete => {}
            GoalAccountingState::Missing => {
                conditions.push("usage was not reported for an earlier Goal model call");
            }
            GoalAccountingState::Invalid => {
                conditions.push(
                    "usage for an earlier Goal model call was invalid or could not be priced",
                );
            }
            GoalAccountingState::OutcomeUnknown => {
                conditions.push("the outcome of an earlier Goal model call is unknown");
            }
        }
        if pending {
            conditions.push("an earlier Goal model call has not settled");
        }
        let message = if conditions.is_empty() {
            "Goal accounting is incomplete; no further Goal model call will be admitted".to_owned()
        } else {
            format!(
                "Goal accounting is incomplete: {}; no further Goal model call will be admitted",
                conditions.join("; ")
            )
        };
        Self {
            message,
            state,
            pending,
            source: None,
        }
    }

    /// Accounting classification carried by this failure.
    #[must_use]
    pub fn accounting_state(&self) -> crate::task::GoalAccountingState {
        self.state
    }

    /// Whether an earlier operation remains pending.
    #[must_use]
    pub fn has_pending_operation(&self) -> bool {
        self.pending
    }

    /// Preserve known metadata across a foreign error wrapper, retaining the operation error.
    #[must_use]
    pub fn with_operation_source(
        state: crate::task::GoalAccountingState,
        pending: bool,
        source: anyhow::Error,
    ) -> Self {
        Self::incomplete(state, pending).with_source(source)
    }

    /// Add settlement diagnostics without replacing the original operation error.
    #[must_use]
    pub fn preserving_primary_error(
        primary: anyhow::Error,
        settlement_error: anyhow::Error,
    ) -> anyhow::Error {
        let marker = settlement_error.downcast_ref::<Self>().or_else(|| {
            settlement_error
                .chain()
                .find_map(|cause| cause.downcast_ref::<Self>())
        });
        let diagnostic = format!("{settlement_error:#}");
        if let Some(marker) = marker {
            let mut context = Self::incomplete(marker.state, marker.pending);
            context.message = diagnostic;
            primary.context(context)
        } else {
            primary.context(diagnostic)
        }
    }

    /// Report a failed durable operation without conflating an unstarted call
    /// with an unknown provider outcome.
    #[must_use]
    pub fn unsettled(operation: GoalUnsettledOperation, detail: &str) -> Self {
        let condition = match operation {
            GoalUnsettledOperation::NeverDispatched => {
                "an admitted Goal model call that was never dispatched could not be confirmed as released, so it may remain pending"
            }
            GoalUnsettledOperation::Dispatched => {
                "usage settlement for an earlier Goal model call did not become durable, so the call may remain pending"
            }
        };
        Self {
            message: format!(
                "Goal accounting is incomplete: {condition}; no further Goal model call will be admitted: {detail}"
            ),
            state: match operation {
                GoalUnsettledOperation::NeverDispatched => {
                    crate::task::GoalAccountingState::Complete
                }
                GoalUnsettledOperation::Dispatched => {
                    crate::task::GoalAccountingState::OutcomeUnknown
                }
            },
            pending: true,
            source: None,
        }
    }

    /// Report an admission whose durable result was not delivered to its caller.
    #[must_use]
    pub fn admission_unconfirmed(detail: &str) -> Self {
        Self {
            message: format!(
                "Goal accounting is incomplete: the admission of a Goal model call that was never dispatched did not finish, so the call may remain pending; no further Goal model call will be admitted: {detail}"
            ),
            state: crate::task::GoalAccountingState::Complete,
            pending: true,
            source: None,
        }
    }

    /// Return a copy whose diagnostic has passed through the caller's scrubber.
    /// Drop the original source so retained errors cannot expose it.
    #[must_use]
    pub fn redacted(&self, scrub: impl FnOnce(&str) -> String) -> Self {
        Self {
            state: self.state,
            pending: self.pending,
            source: None,
            message: scrub(&self.message),
        }
    }

    /// Attach the underlying cause. It is not scrubbed. [`Self::redacted`] drops it.
    #[must_use]
    pub fn with_source(mut self, source: anyhow::Error) -> Self {
        self.source = Some(Arc::new(source));
        self
    }
}

impl std::fmt::Display for GoalAccountingFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for GoalAccountingFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let source: &anyhow::Error = self.source.as_deref()?;
        Some(source.as_ref())
    }
}

/// Configured route at the start of one logical Goal-owned provider operation.
#[derive(Clone, Debug)]
pub struct GoalOperationRequest {
    pub model_provider: String,
    pub model: String,
}

impl GoalOperationRequest {
    pub fn new(model_provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            model_provider: model_provider.into(),
            model: model.into(),
        }
    }
}

/// How an observed attempt's known token counts may be priced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalUsagePricing {
    /// Apply the ordinary rate sheet to known counts; this does not imply
    /// that the attempt's usage is complete.
    RateSheet,
    /// The provider establishes that the attempt was not billed.
    NotBilled,
    /// Usage is known but the provider charge cannot be determined.
    ChargeUnknown,
    /// Attribution or token partitioning cannot be trusted for pricing.
    Untrusted,
}

/// One observed usage event attributed to the actual provider route.
#[derive(Clone, Debug)]
pub struct GoalUsageEvent {
    pub provider_ref: String,
    pub model: String,
    pub usage: TokenUsage,
    /// Pricing disposition, independent of usage-accounting completeness.
    pub pricing: GoalUsagePricing,
}

/// Diagnostic for an incomplete physical attempt, independent of any usage row.
#[derive(Clone, Debug)]
pub struct GoalAccountingIssue {
    pub provider_ref: String,
    pub model: String,
    pub accounting_state: crate::task::GoalAccountingState,
    /// Diagnostic only; callers must not parse this to determine policy.
    pub reason: String,
}

/// Full accounting projection for one admitted logical Goal operation.
#[derive(Clone, Debug)]
pub struct GoalOperationSettlement {
    pub accounting_state: crate::task::GoalAccountingState,
    /// Known usage is retained even when the overall operation is incomplete.
    pub events: Vec<GoalUsageEvent>,
    /// Ordered incomplete-attempt diagnostics; empty for a clean operation.
    pub issues: Vec<GoalAccountingIssue>,
}

impl GoalOperationSettlement {
    /// Combine issue states and reject malformed or unpriceable usage without
    /// discarding the original diagnostics or known usage rows.
    pub fn normalize(&mut self) {
        use crate::task::GoalAccountingState;

        let invalid_event = self.events.iter().any(|event| {
            if event.pricing == GoalUsagePricing::Untrusted
                || event.provider_ref.trim().is_empty()
                || event.model.trim().is_empty()
            {
                return true;
            }
            let Some(input) = event.usage.input_tokens else {
                return true;
            };
            let Some(output) = event.usage.output_tokens else {
                return true;
            };
            let Some(total) = input.checked_add(output) else {
                return true;
            };
            total == 0
                || event.usage.cached_input_tokens.unwrap_or(0) > input
                || event.usage.cache_creation_input_tokens.unwrap_or(0)
                    > input.saturating_sub(event.usage.cached_input_tokens.unwrap_or(0))
        });

        for issue in &self.issues {
            self.accounting_state = combine_accounting_state(
                self.accounting_state,
                if issue.accounting_state == GoalAccountingState::Complete {
                    GoalAccountingState::Invalid
                } else {
                    issue.accounting_state
                },
            );
            if issue.provider_ref.trim().is_empty() || issue.model.trim().is_empty() {
                self.accounting_state =
                    combine_accounting_state(self.accounting_state, GoalAccountingState::Invalid);
            }
        }
        if invalid_event {
            self.accounting_state =
                combine_accounting_state(self.accounting_state, GoalAccountingState::Invalid);
        }
    }
}

pub fn combine_accounting_state(
    current: crate::task::GoalAccountingState,
    next: crate::task::GoalAccountingState,
) -> crate::task::GoalAccountingState {
    use crate::task::GoalAccountingState::{Complete, Invalid, Missing, OutcomeUnknown};

    match (current, next) {
        (OutcomeUnknown, _) | (_, OutcomeUnknown) => OutcomeUnknown,
        (Invalid, _) | (_, Invalid) => Invalid,
        (Missing, _) | (_, Missing) => Missing,
        (Complete, Complete) => Complete,
    }
}

/// Runtime-provided pricing adapter for the canonical cost representation.
/// The Goal component does not embed pricing tables or duplicate the runtime
/// pricing resolver.
pub trait GoalUsagePricer: Send + Sync {
    fn price(
        &self,
        provider_ref: &str,
        model: &str,
        usage: &TokenUsage,
    ) -> anyhow::Result<GoalUsagePrice>;
}

/// Pricing-only result returned by the runtime's existing provider-cost
/// resolver. Token dimensions and model attribution remain sourced from the
/// reported provider usage; runtime combines both into its canonical ledger
/// record.
#[derive(Clone, Debug, PartialEq)]
pub struct GoalUsagePrice {
    pub cost_usd: f64,
    pub unpriced_tokens: u64,
    pub pricing_available: bool,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

/// Keeps the admission's liveness witness for the caller's operation scope.
/// Dropping it before settlement lets the accounting owner settle abandoned work.
#[must_use = "the admission guard must live until settlement or release"]
pub struct GoalOperationGuard {
    _witness: Box<dyn Send>,
}

impl GoalOperationGuard {
    /// Wrap an accounting owner's operation-lifetime witness.
    pub fn new(witness: impl Send + 'static) -> Self {
        Self {
            _witness: Box::new(witness),
        }
    }
}

/// A one-shot source of the best available settlement when a caller is dropped.
pub type GoalAbandonmentSettlement = Box<dyn FnOnce() -> GoalOperationSettlement + Send>;

/// A single admitted Goal-owned model operation settles after its physical
/// attempts have reported or been classified as outcome-unknown.
#[async_trait]
pub trait GoalOperationAccounting: Send + Sync {
    /// Admit work only with complete durable accounting. Incomplete accounting
    /// returns a [`GoalAccountingFailure`], independently of the Goal budget.
    /// Once the durable admission starts, dropping the future does not cancel it.
    /// An undelivered applied admission is released, a definite refusal is left
    /// unchanged, and an uncertain failure is retained with scrubbed detail.
    /// May refuse an exhausted Goal budget without committing a pause.
    async fn admit(&self, request: GoalOperationRequest) -> anyhow::Result<()>;
    /// Obtain the witness immediately after admission, before yielding. Hold it
    /// through settlement or release, including if the caller is cancelled.
    fn admission_guard(&self) -> anyhow::Result<GoalOperationGuard>;
    /// Mark the first poll of the admitted provider dispatch.
    fn mark_dispatch_entered(&self) {}
    /// Replace the current admission's source for abandonment settlement.
    fn set_abandonment_settlement(&self, _source: GoalAbandonmentSettlement) {}
    /// Wait for outstanding local accounting work, including any retained
    /// failure, to become observable.
    async fn quiesce(&self) {}
    /// Return an undelivered owner-side failure, with sensitive detail scrubbed.
    fn unsettled_failure(&self) -> Option<GoalAccountingFailure> {
        None
    }
    /// After awaited pre-dispatch work, check the admitted operation while
    /// acquiring the registry's session gate. This read-only check takes no
    /// additional operation permit. On error the caller must not dispatch and
    /// must release the unstarted admission. The guard orders dispatch entry,
    /// not physical transmission, against fences using the same registry
    /// instance. Budget exhaustion refuses without changing lifecycle state.
    /// Retries and fallback within an entered operation are not gated.
    async fn begin_dispatch(&self) -> anyhow::Result<GoalDispatchStart>;
    /// Persist known usage and its accounting classification before reopening
    /// admission. `Ok` means settlement is durable and no accounting error was
    /// observed by the accountant; the reported settlement may itself still be
    /// incomplete. A runtime-settled [`GoalAccountingFailure`] acknowledges a
    /// durable settlement and closed admission; other typed failures may instead
    /// report unconfirmed custody and leave a pending marker.
    /// Once its durable section starts, dropping this future does not cancel it;
    /// an undelivered failure is retained with scrubbed detail.
    async fn settle(&self, settlement: GoalOperationSettlement) -> anyhow::Result<()>;
    /// Release an admitted operation only when its provider-dispatch future
    /// has never been polled. No physical attempt or usage can exist in that
    /// case. A failed release must leave durable pending evidence intact. Once
    /// its durable section starts, dropping this future does not cancel it; an
    /// undelivered failure is retained with scrubbed detail.
    async fn release_unstarted(&self) -> anyhow::Result<()>;
    async fn pricing_complete(&self) -> anyhow::Result<bool>;
}

/// Produces an operation accountant bound to the same durable Goal scope.
/// Runtime owns the concrete ledger adapter and injects its shared pricing
/// implementation when constructing this factory.
pub trait GoalOperationAccountingFactory: Send + Sync {
    fn for_scope(&self, scope: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting>;
}

tokio::task_local! {
    /// Provider-call admission and settlement scope for one Goal epoch.
    /// Foreground child futures run inline within this scope; re-scoping them
    /// would detach their usage from the parent's durable task and operation fence.
    pub static GOAL_OPERATION_ACCOUNTING: Option<Arc<dyn GoalOperationAccounting>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_admission_deferral_does_not_hide_other_errors() {
        use zeroclaw_api::tool::GoalChildOperationError;

        let refusal = || anyhow::Error::new(GoalOperationFenced::ADMISSION_FENCE_LOST);
        let defer = GoalOperationFenced::defer_model_admission_error;
        assert!(defer(&refusal()));
        assert!(defer(&refusal().context(GoalChildOperationError)));
        assert!(defer(&GoalOperationFenced::NOT_RUNNING.into()));
        assert!(!defer(&anyhow::Error::msg(refusal().to_string())));
        assert!(!defer(
            &refusal().context("release of the pending operation failed")
        ));
        assert!(!defer(
            &refusal()
                .context(GoalChildOperationError)
                .context("tool result could not be saved")
        ));
        assert!(!defer(&GoalOperationFenced::TOOL_BATCH_FENCE_LOST.into()));
        assert!(!defer(
            &GoalOrdinarySpendRefusal::new(anyhow::Error::msg("budget exhausted"), true).into()
        ));
        let pause = || anyhow::Error::new(GoalOperationFenced::DELEGATE_PAUSED);
        assert!(defer(&pause()));
        assert!(!defer(&pause().context(GoalChildOperationError)));
        assert!(!defer(&pause().context("cleanup failed")));
        assert!(!defer(&anyhow::Error::msg(pause().to_string())));
    }

    #[test]
    fn tool_batch_interruption_requires_a_typed_refusal_without_other_failures() {
        use crate::task::GoalAccountingState;
        use zeroclaw_api::tool::GoalChildOperationError;

        let refusal = || anyhow::Error::new(GoalOperationFenced::TOOL_BATCH_FENCE_LOST);
        let interrupted = GoalOperationFenced::is_unstarted_tool_batch_refusal;
        assert!(interrupted(&refusal()));
        assert!(interrupted(&refusal().context(GoalChildOperationError)));
        assert!(!interrupted(&anyhow::Error::msg(refusal().to_string())));
        assert!(!interrupted(&anyhow::Error::new(
            GoalOperationFenced::STALE_EPOCH
        )));
        assert!(!interrupted(
            &refusal().context("tool result history failed")
        ));
        assert!(!interrupted(
            &refusal()
                .context(GoalChildOperationError)
                .context("turn timed out")
        ));
        assert!(!interrupted(&anyhow::Error::new(
            GoalAccountingFailure::with_operation_source(
                GoalAccountingState::OutcomeUnknown,
                true,
                refusal().context(GoalChildOperationError),
            ),
        )));
    }

    #[derive(Debug)]
    struct ForeignSpendWrapper(anyhow::Error);

    impl std::fmt::Display for ForeignSpendWrapper {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("foreign spend wrapper")
        }
    }

    impl std::error::Error for ForeignSpendWrapper {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    #[test]
    fn ordinary_spend_refusal_keeps_checked_phase_and_each_diagnostic_once() {
        for clean in [false, true] {
            let source = anyhow::Error::new(Primary).context("ordinary admission detail");
            let refusal = GoalOrdinarySpendRefusal::new(source, clean);
            assert_eq!(refusal.clean_tool_phase(), clean);
            let expected = if clean {
                "Goal ordinary spend admission refused with a checked clean tool phase"
            } else {
                "Goal ordinary spend admission refused without a clean tool phase"
            };
            assert_eq!(refusal.to_string(), expected);
            assert_eq!(
                std::error::Error::source(&refusal).unwrap().to_string(),
                "ordinary admission detail"
            );
            let error = anyhow::Error::new(refusal);
            assert_eq!(
                format!("{error:#}"),
                format!("{expected}: ordinary admission detail: primary provider failure")
            );
            assert!(error.chain().any(|cause| cause.is::<Primary>()));
            assert!(
                !error
                    .chain()
                    .any(|cause| cause.is::<GoalAccountingFailure>())
            );
        }
    }

    #[test]
    fn ordinary_spend_refusal_preserves_native_stop_through_foreign_sources() {
        use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, tag, turn_stop};

        let original = tag(
            anyhow::Error::new(Primary).context("original admission context"),
            TurnStop::fatal(TurnStopCode::BudgetExhausted, "ordinary budget exhausted"),
        );
        let original_diagnostic = format!("{original:#}");
        let refusal =
            GoalOrdinarySpendRefusal::new(anyhow::Error::new(ForeignSpendWrapper(original)), true);
        let error = anyhow::Error::new(ForeignSpendWrapper(anyhow::Error::new(refusal)))
            .context("outer admission context");

        assert_eq!(
            turn_stop(&error).unwrap().code,
            TurnStopCode::BudgetExhausted
        );
        assert_eq!(
            turn_stop(&error).unwrap().detail,
            "ordinary budget exhausted"
        );
        assert!(error.chain().any(|cause| cause.is::<Primary>()));
        let markers = error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<GoalOrdinarySpendRefusal>())
            .collect::<Vec<_>>();
        assert_eq!(markers.len(), 1);
        assert!(markers[0].clean_tool_phase());
        let text = format!("{error:#}");
        assert!(text.ends_with(&original_diagnostic), "{text}");
        assert_eq!(text.matches("outer admission context").count(), 1, "{text}");
        // The existing native tag displays its cause and exposes that same
        // cause as its source. Preserve that diagnostic without copying it.
        for detail in ["original admission context", "primary provider failure"] {
            assert_eq!(
                text.matches(detail).count(),
                original_diagnostic.matches(detail).count(),
                "{text}"
            );
        }
    }

    #[test]
    fn ordinary_spend_refusal_outer_clean_phase_preserves_inner_negative_proof() {
        use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, turn_stop};

        let original = anyhow::Error::new(TurnStop::fatal(
            TurnStopCode::BudgetExhausted,
            "ordinary budget exhausted",
        ));
        let inner = GoalOrdinarySpendRefusal::new(original, false);
        let outer = GoalOrdinarySpendRefusal::new(
            anyhow::Error::new(ForeignSpendWrapper(anyhow::Error::new(inner)))
                .context("enclosing operation"),
            true,
        );
        let error = anyhow::Error::new(outer);

        assert!(
            error
                .downcast_ref::<GoalOrdinarySpendRefusal>()
                .unwrap()
                .clean_tool_phase()
        );
        let phases = error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<GoalOrdinarySpendRefusal>())
            .map(GoalOrdinarySpendRefusal::clean_tool_phase)
            .collect::<Vec<_>>();
        assert_eq!(phases, [true, false]);
        assert_eq!(
            turn_stop(&error).unwrap().code,
            TurnStopCode::BudgetExhausted
        );
    }

    #[test]
    fn accounting_failure_source_survives_wrapping_but_not_redaction() {
        use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, tag};

        let failure =
            GoalAccountingFailure::incomplete(crate::task::GoalAccountingState::Complete, false)
                .with_source(std::io::Error::other("ledger secret").into());
        assert_eq!(
            failure.to_string(),
            "Goal accounting is incomplete; no further Goal model call will be admitted"
        );

        let redacted = failure.redacted(str::to_owned);
        assert!(std::error::Error::source(&redacted).is_none());
        assert!(!redacted.to_string().contains("ledger secret"));
        assert!(!format!("{redacted:?}").contains("ledger secret"));

        let tagged = tag(
            anyhow::Error::new(failure.clone()),
            TurnStop::close_out(TurnStopCode::MaxIterations, "fixture limit"),
        );
        let refused = anyhow::Error::new(GoalOrdinarySpendRefusal::new(
            anyhow::Error::new(failure),
            false,
        ));
        for error in [tagged, refused] {
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<GoalAccountingFailure>())
            );
            assert!(error.chain().any(|cause| cause.is::<std::io::Error>()));
        }
    }

    #[test]
    fn accounting_failure_display_is_its_complete_diagnostic() {
        // A bare durable accounting failure renders each original cause exactly once.
        let failure = GoalAccountingFailure::settled(
            crate::task::GoalAccountingState::OutcomeUnknown,
            &["cause one".to_owned(), "cause two".to_owned()],
        );
        let expected = "Goal accounting is outcome-unknown after a durable usage settlement; no further Goal model call will be admitted: cause one; cause two";
        assert_eq!(failure.to_string(), expected);
        assert_eq!(
            failure.accounting_state(),
            crate::task::GoalAccountingState::OutcomeUnknown
        );
        assert!(!failure.has_pending_operation());
        assert!(std::error::Error::source(&failure).is_none());
        let error = anyhow::Error::new(failure);
        assert_eq!(error.to_string(), expected);
        assert_eq!(format!("{error:#}"), expected);
    }

    #[test]
    fn unsettled_failures_distinguish_dispatch_and_retain_scrubbed_detail() {
        let unstarted = GoalAccountingFailure::unsettled(
            GoalUnsettledOperation::NeverDispatched,
            "registry secret",
        );
        assert!(unstarted.to_string().contains("never dispatched"));
        assert!(unstarted.to_string().contains("may remain pending"));
        assert!(!unstarted.to_string().contains("so it remains pending"));
        assert!(!unstarted.to_string().contains("outcome of an earlier"));
        let redacted = unstarted.redacted(|message| message.replace("secret", "[redacted]"));
        assert!(redacted.to_string().contains("registry [redacted]"));

        let dispatched = GoalAccountingFailure::unsettled(
            GoalUnsettledOperation::Dispatched,
            "ledger unavailable",
        );
        assert!(dispatched.to_string().contains("usage settlement"));
        assert!(dispatched.to_string().contains("ledger unavailable"));
        let combined = GoalAccountingFailure::preserving_primary_error(
            anyhow::Error::msg("provider failed"),
            dispatched.into(),
        );
        assert_eq!(
            format!("{combined:#}").matches("provider failed").count(),
            1
        );
    }

    #[test]
    fn unconfirmed_admission_does_not_claim_a_marker_exists() {
        let message = GoalAccountingFailure::admission_unconfirmed("fixture error").to_string();
        assert!(message.starts_with("Goal accounting is incomplete:"));
        assert!(message.ends_with("no further Goal model call will be admitted: fixture error"));
        assert!(message.contains("never dispatched"));
        assert!(message.contains("may remain pending"));
        assert!(!message.contains("could not be released"));
        assert!(!message.contains("outcome of an earlier"));
        assert!(!message.contains("has not settled"));
        assert_eq!(message.matches("fixture error").count(), 1);
    }

    #[test]
    fn incomplete_accounting_failure_names_each_durable_condition() {
        // Every durable condition is named in order, independently of any budget.
        use crate::task::GoalAccountingState::{Complete, Invalid, Missing, OutcomeUnknown};

        for (state, pending, expected) in [
            (
                Missing,
                false,
                "Goal accounting is incomplete: usage was not reported for an earlier Goal model call; no further Goal model call will be admitted",
            ),
            (
                Invalid,
                false,
                "Goal accounting is incomplete: usage for an earlier Goal model call was invalid or could not be priced; no further Goal model call will be admitted",
            ),
            (
                OutcomeUnknown,
                false,
                "Goal accounting is incomplete: the outcome of an earlier Goal model call is unknown; no further Goal model call will be admitted",
            ),
            (
                Invalid,
                true,
                "Goal accounting is incomplete: usage for an earlier Goal model call was invalid or could not be priced; an earlier Goal model call has not settled; no further Goal model call will be admitted",
            ),
            (
                Complete,
                false,
                "Goal accounting is incomplete; no further Goal model call will be admitted",
            ),
        ] {
            let failure = GoalAccountingFailure::incomplete(state, pending);
            assert_eq!(failure.to_string(), expected);
            assert_eq!(failure.accounting_state(), state);
            assert_eq!(failure.has_pending_operation(), pending);
            assert!(std::error::Error::source(&failure).is_none());
        }
    }

    #[derive(Debug)]
    struct Primary;
    impl std::fmt::Display for Primary {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("primary provider failure")
        }
    }
    impl std::error::Error for Primary {}

    #[derive(Debug)]
    struct ForeignWrapper(GoalAccountingFailure);
    impl std::fmt::Display for ForeignWrapper {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("foreign settlement wrapper")
        }
    }
    impl std::error::Error for ForeignWrapper {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn retained_failure_scrubs_the_entire_source_and_preserves_pending_state() {
        use crate::task::GoalAccountingState::{Complete, OutcomeUnknown};

        for (failure, expected) in [
            (
                GoalAccountingFailure::unsettled(
                    GoalUnsettledOperation::NeverDispatched,
                    "release",
                ),
                Complete,
            ),
            (
                GoalAccountingFailure::admission_unconfirmed("admission"),
                Complete,
            ),
            (
                GoalAccountingFailure::unsettled(GoalUnsettledOperation::Dispatched, "settlement"),
                OutcomeUnknown,
            ),
        ] {
            assert_eq!(failure.accounting_state(), expected);
            assert!(failure.has_pending_operation());
        }

        let failure = GoalAccountingFailure::with_operation_source(
            OutcomeUnknown,
            true,
            anyhow::Error::msg("fixture-sensitive-inner").context("operation failed"),
        );
        let cloned = failure.clone();
        assert!(std::error::Error::source(&cloned).is_some());
        let retained =
            cloned.redacted(|detail| detail.replace("fixture-sensitive-inner", "[redacted]"));
        assert_eq!(retained.accounting_state(), OutcomeUnknown);
        assert!(retained.has_pending_operation());
        assert!(std::error::Error::source(&retained).is_none());
        assert!(!retained.to_string().contains("operation failed"));
        assert!(!format!("{retained:?}").contains("fixture-sensitive-inner"));
    }

    #[test]
    fn primary_error_and_full_secondary_chain_survive_combination() {
        use crate::task::GoalAccountingState::OutcomeUnknown;
        let secondary = anyhow::Error::new(ForeignWrapper(GoalAccountingFailure::incomplete(
            OutcomeUnknown,
            true,
        )))
        .context("outer settlement detail");
        let combined =
            GoalAccountingFailure::preserving_primary_error(anyhow::Error::new(Primary), secondary);
        assert!(combined.downcast_ref::<Primary>().is_some());
        let marker = combined.downcast_ref::<GoalAccountingFailure>().unwrap();
        assert_eq!(marker.accounting_state(), OutcomeUnknown);
        assert!(marker.has_pending_operation());
        let text = format!("{combined:#}");
        for detail in [
            "outer settlement detail",
            "foreign settlement wrapper",
            "outcome of an earlier Goal model call is unknown",
            "primary provider failure",
        ] {
            assert_eq!(text.matches(detail).count(), 1, "{text}");
        }

        let plain = GoalAccountingFailure::preserving_primary_error(
            anyhow::Error::new(Primary),
            anyhow::Error::msg("ledger failure").context("storage wrapper"),
        );
        assert!(plain.downcast_ref::<GoalAccountingFailure>().is_none());
        assert!(plain.downcast_ref::<Primary>().is_some());
        assert_eq!(
            format!("{plain:#}"),
            "storage wrapper: ledger failure: primary provider failure"
        );

        let wrapper = GoalAccountingFailure::with_operation_source(OutcomeUnknown, true, combined);
        assert_eq!(wrapper.accounting_state(), OutcomeUnknown);
        assert!(wrapper.has_pending_operation());
        let mut source = std::error::Error::source(&wrapper);
        let mut saw_primary = false;
        while let Some(cause) = source {
            saw_primary |= cause.downcast_ref::<Primary>().is_some();
            source = cause.source();
        }
        assert!(saw_primary);
    }

    #[test]
    fn normalization_combines_ordered_issues_and_rejects_inconsistent_inputs() {
        use crate::task::GoalAccountingState::{Complete, Invalid, Missing, OutcomeUnknown};
        let issue = |state, provider: &str, model: &str, reason: &str| GoalAccountingIssue {
            provider_ref: provider.to_owned(),
            model: model.to_owned(),
            accounting_state: state,
            reason: reason.to_owned(),
        };
        let mut settlement = GoalOperationSettlement {
            accounting_state: Complete,
            events: vec![GoalUsageEvent {
                provider_ref: "b".into(),
                model: "model-b".into(),
                usage: TokenUsage {
                    input_tokens: Some(7),
                    output_tokens: Some(3),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                },
                pricing: GoalUsagePricing::RateSheet,
            }],
            issues: vec![
                issue(Missing, "a", "model-a", "missing"),
                issue(Invalid, "c", "model-c", "MissingOutput"),
                issue(OutcomeUnknown, "d", "model-d", "unknown"),
            ],
        };
        settlement.normalize();
        assert_eq!(settlement.accounting_state, OutcomeUnknown);
        assert_eq!(settlement.events.len(), 1);
        assert_eq!(
            settlement
                .issues
                .iter()
                .map(|i| i.reason.as_str())
                .collect::<Vec<_>>(),
            ["missing", "MissingOutput", "unknown"]
        );
        for invalid in [
            issue(Complete, "a", "m", "contradiction"),
            issue(Missing, " ", "m", "blank route"),
            issue(Missing, "a", " ", "blank model"),
        ] {
            let mut direct = GoalOperationSettlement {
                accounting_state: Complete,
                events: vec![],
                issues: vec![invalid],
            };
            direct.normalize();
            assert_eq!(direct.accounting_state, Invalid);
            assert_eq!(direct.issues.len(), 1);
        }
        let mut direct = GoalOperationSettlement {
            accounting_state: Complete,
            events: vec![],
            issues: vec![issue(Missing, "a", "m", "missing")],
        };
        direct.normalize();
        assert_eq!(direct.accounting_state, Missing);
        settlement.events[0].usage.input_tokens = None;
        settlement.accounting_state = Complete;
        settlement.issues.clear();
        settlement.normalize();
        assert_eq!(settlement.accounting_state, Invalid);
        assert_eq!(settlement.events.len(), 1);
    }

    #[test]
    fn operation_fence_errors_preserve_the_five_refusal_texts_without_a_source() {
        let cases = [
            (
                GoalOperationFenced::NO_CURRENT_TASK,
                "Goal session no longer has a current task",
            ),
            (
                GoalOperationFenced::STALE_TASK,
                "Goal task identity is stale",
            ),
            (GoalOperationFenced::NOT_RUNNING, "Goal task is not running"),
            (
                GoalOperationFenced::STALE_EPOCH,
                "Goal execution epoch is stale",
            ),
            (
                GoalOperationFenced::ADMISSION_FENCE_LOST,
                "Goal operation admission lost its execution fence",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
            assert!(std::error::Error::source(&error).is_none());
            let erased = anyhow::Error::new(error);
            assert!(erased.downcast_ref::<GoalOperationFenced>().is_some());
        }
    }

    #[test]
    fn a_complete_operation_cannot_contain_an_unpriceable_cache_partition() {
        let mut settlement = GoalOperationSettlement {
            accounting_state: crate::task::GoalAccountingState::Complete,
            events: vec![GoalUsageEvent {
                provider_ref: "provider.primary".to_owned(),
                model: "model-a".to_owned(),
                usage: TokenUsage {
                    input_tokens: Some(41),
                    output_tokens: Some(2),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: Some(0),
                    ..Default::default()
                },
                pricing: GoalUsagePricing::Untrusted,
            }],
            issues: vec![],
        };

        settlement.normalize();

        assert_eq!(
            settlement.accounting_state,
            crate::task::GoalAccountingState::Invalid
        );
    }
}

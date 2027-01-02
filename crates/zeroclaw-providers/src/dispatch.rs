//! `ProviderDispatch` — single source of truth for `attribution_span!`
//! on the [`ModelProvider`] surface.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use futures_util::stream::{self, StreamExt as _};
use zeroclaw_api::model_provider::{
    ChatMessage, ChatRequest, ChatResponse, ModelInfo, ModelProvider, StreamEvent, StreamOptions,
    StreamResult,
};

pub(crate) mod accounting;

/// Mark a Goal-owned tool call as requiring accounted model usage.
pub async fn scope_goal_tool_usage<F: Future>(future: F) -> F::Output {
    accounting::scope_goal_tool_usage(future).await
}

/// Whether the current tool call belongs to a Goal requiring accounted usage.
#[must_use]
pub fn goal_tool_usage_required() -> bool {
    accounting::goal_tool_usage_required()
}

/// Whether a provider error identifies a refused unaccounted Goal tool call.
#[must_use]
pub fn is_unaccounted_goal_tool_call(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<accounting::UnaccountedGoalToolCall>())
}

/// Refuse Goal tool model work unless an outer accounting collector is active.
pub fn require_goal_tool_collector() -> anyhow::Result<()> {
    accounting::require_goal_tool_collector().map_err(Into::into)
}

tokio::task_local! {
    static PROFILE_EFFORT_ENABLED: bool;
    static CRON_TURN: Option<String>;
}

/// Scope only a provider call (including stream consumption), never tool
/// execution. A cron invocation can be nested in a manual caller's session;
/// cache affinity must not borrow that session or grant access to it.
pub fn scope_cron_turn<F: Future>(turn: Option<&str>, call: F) -> impl Future<Output = F::Output> {
    CRON_TURN.scope(turn.map(str::to_owned), call)
}

pub(crate) fn cron_turn() -> Option<String> {
    CRON_TURN.try_with(Clone::clone).ok().flatten()
}

/// Allow a logical provider call to use the request's opted-in level as
/// provider-native effort. Scope the call and stream consumption, outside tool execution.
pub fn scope_profile_effort<F: Future>(enabled: bool, call: F) -> impl Future<Output = F::Output> {
    PROFILE_EFFORT_ENABLED.scope(enabled, call)
}

pub(crate) fn profile_effort_enabled() -> bool {
    PROFILE_EFFORT_ENABLED
        .try_with(|enabled| *enabled)
        .unwrap_or(false)
}

/// Display label for usage whose serving model could not be established.
///
/// The label alone does not determine priceability: a real model may have the
/// same name. Use the attempt's `is_model_attributed()` method instead.
pub const UNATTRIBUTED_MODEL: &str = "(unattributed)";

/// Why a provider supplied usage observation cannot be billed as complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidUsageReason {
    MissingInput,
    MissingOutput,
    CachedInputExceedsInput,
    TotalOverflow,
}

/// Completeness of one physical provider attempt's usage observation.
#[derive(Debug, Clone)]
pub enum AttemptUsageOutcome {
    Complete(crate::traits::TokenUsage),
    Missing,
    Invalid {
        observed: crate::traits::TokenUsage,
        reason: InvalidUsageReason,
    },
    OutcomeUnknown {
        observed: Option<crate::traits::TokenUsage>,
    },
}

/// Derived completeness of all reported model attempts in one call report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallAccountingState {
    Complete,
    Missing,
    Invalid,
    OutcomeUnknown,
}

impl AttemptUsageOutcome {
    fn observed_usage(&self) -> Option<crate::traits::TokenUsage> {
        match self {
            Self::Complete(usage) => Some(usage.clone()),
            Self::OutcomeUnknown { observed } => observed.clone(),
            Self::Missing | Self::Invalid { .. } => None,
        }
    }
}

/// Whether the provider bills a reported attempt, independently of its usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptChargeability {
    /// Apply the ordinary rate sheet to this attempt.
    Billable,
    /// Provider evidence establishes that the attempt is not billed.
    NotBilled,
    /// The available provider evidence does not establish chargeability.
    Unknown,
}

/// Return the measured input only when its cache partitions fit within it.
pub(crate) fn cache_partition_input(usage: &crate::traits::TokenUsage) -> Option<u64> {
    let input = usage.input_tokens?;
    input
        .checked_sub(usage.cached_input_tokens.unwrap_or(0))?
        .checked_sub(usage.cache_creation_input_tokens.unwrap_or(0))?;
    Some(input)
}

/// One provider/model attempt, in dispatch order. A provider may report more
/// than one attempt within a single physical request.
#[derive(Debug, Clone)]
pub struct AccountedAttempt {
    provider_ref: String,
    model: String,
    model_attributed: bool,
    outcome: AttemptUsageOutcome,
    chargeability: AttemptChargeability,
    decoded_terminal: bool,
}

impl AccountedAttempt {
    pub(crate) fn new(
        provider_ref: String,
        model: String,
        model_attributed: bool,
        outcome: AttemptUsageOutcome,
        chargeability: AttemptChargeability,
        decoded_terminal: bool,
    ) -> Self {
        Self {
            provider_ref,
            model,
            model_attributed,
            outcome,
            chargeability,
            decoded_terminal,
        }
    }

    #[must_use]
    pub fn provider_ref(&self) -> &str {
        &self.provider_ref
    }

    /// Serving model, or [`UNATTRIBUTED_MODEL`] when it was not established.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether `model()` identifies the model that performed this attempt.
    #[must_use]
    pub fn is_model_attributed(&self) -> bool {
        self.model_attributed
    }

    #[must_use]
    pub fn outcome(&self) -> &AttemptUsageOutcome {
        &self.outcome
    }

    /// Provider billing classification, independent of usage completeness.
    #[must_use]
    pub fn chargeability(&self) -> AttemptChargeability {
        self.chargeability
    }

    /// Select the coherent decoded terminal observation for an accepted
    /// response when it safely preserves the raw response's known usage.
    /// Other attempts, including native stream snapshots, keep the raw view.
    /// This does not change the attempt's completeness or chargeability.
    #[must_use]
    pub fn accepted_usage<'a>(
        attempt: Option<&'a Self>,
        raw: Option<&'a crate::traits::TokenUsage>,
    ) -> Option<&'a crate::traits::TokenUsage> {
        let Some(attempt) = attempt.filter(|attempt| attempt.decoded_terminal) else {
            return raw;
        };
        let observed = match &attempt.outcome {
            AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(usage),
            } => usage,
            AttemptUsageOutcome::Invalid {
                observed,
                reason: InvalidUsageReason::MissingInput | InvalidUsageReason::MissingOutput,
            } => observed,
            _ => return raw,
        };
        let input = observed.input_tokens;
        let output = observed.output_tokens;
        if input.is_none() && output.is_none() {
            return raw;
        }
        if let (Some(input), Some(output)) = (input, output)
            && input.checked_add(output).is_none()
        {
            return raw;
        }
        let cached = observed.cached_input_tokens.unwrap_or(0);
        let written = observed.cache_creation_input_tokens.unwrap_or(0);
        if (input.is_some() || cached != 0 || written != 0)
            && cache_partition_input(observed).is_none()
        {
            return raw;
        }
        if let Some(raw) = raw {
            let overflow = raw
                .input_tokens
                .zip(raw.output_tokens)
                .is_some_and(|(input, output)| input.checked_add(output).is_none());
            let preserves = |old: Option<u64>, new: Option<u64>| {
                old.is_none_or(|old| new.is_some_and(|new| new >= old))
            };
            if !overflow
                && (!preserves(raw.input_tokens, input)
                    || !preserves(raw.output_tokens, output)
                    || !preserves(raw.cached_input_tokens, observed.cached_input_tokens)
                    || !preserves(
                        raw.cache_creation_input_tokens,
                        observed.cache_creation_input_tokens,
                    ))
            {
                return Some(raw);
            }
        }
        Some(observed)
    }
}

/// Immutable billing identity for one rejected attempt.
///
/// This is deliberately a data projection of a provider-internal attempt. It
/// carries only the served route and token usage needed by runtime accounting.
#[derive(Debug, Clone)]
pub struct RejectedAttempt {
    provider_ref: String,
    model: String,
    model_attributed: bool,
    usage: crate::traits::TokenUsage,
    chargeability: AttemptChargeability,
}

impl RejectedAttempt {
    pub(crate) fn new(
        provider_ref: String,
        model: String,
        model_attributed: bool,
        usage: crate::traits::TokenUsage,
        chargeability: AttemptChargeability,
    ) -> Self {
        Self {
            provider_ref,
            model,
            model_attributed,
            usage,
            chargeability,
        }
    }

    #[must_use]
    /// Configured provider reference used for rejected-cost attribution.
    pub fn provider_ref(&self) -> &str {
        &self.provider_ref
    }

    #[must_use]
    /// Served model, or [`UNATTRIBUTED_MODEL`] if it was not established.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether `model()` identifies the model that performed this attempt.
    #[must_use]
    pub fn is_model_attributed(&self) -> bool {
        self.model_attributed
    }

    #[must_use]
    /// Final cumulative usage snapshot for this rejected model attempt.
    pub fn usage(&self) -> &crate::traits::TokenUsage {
        &self.usage
    }

    /// Provider billing classification, independent of usage completeness.
    #[must_use]
    pub fn chargeability(&self) -> AttemptChargeability {
        self.chargeability
    }

    #[must_use]
    /// Return an updated immutable projection for the same physical attempt.
    ///
    /// This replaces a cumulative snapshot; callers must not add the two
    /// snapshots together.
    pub fn with_usage(mut self, usage: crate::traits::TokenUsage) -> Self {
        self.usage = usage;
        self
    }
}

/// Immutable selected dispatch route of a transport-successful completion.
/// A provider's server-side fallback can report a different serving model in
/// the accounted attempts without changing this route's selected model.
#[derive(Debug, Clone)]
pub struct AcceptedRoute {
    provider_ref: String,
    model: String,
    fallback: Option<crate::reliable::ProviderFallbackAttribution>,
}

impl AcceptedRoute {
    pub(crate) fn new(
        provider_ref: String,
        model: String,
        fallback: Option<crate::reliable::ProviderFallbackAttribution>,
    ) -> Self {
        Self {
            provider_ref,
            model,
            fallback,
        }
    }

    #[must_use]
    /// Configured provider reference that served the accepted candidate.
    pub fn provider_ref(&self) -> &str {
        &self.provider_ref
    }

    #[must_use]
    /// Model selected for the accepted dispatch route. It need not be the
    /// model reported by a provider's server-side fallback.
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    /// Presentation-only fallback data, if this accepted route recovered.
    pub fn fallback(&self) -> Option<&crate::reliable::ProviderFallbackInfo> {
        self.fallback
            .as_ref()
            .map(|attribution| &attribution.fallback)
    }

    pub(crate) fn into_fallback_attribution(
        self,
    ) -> Option<crate::reliable::ProviderFallbackAttribution> {
        self.fallback
    }

    pub(crate) fn with_identity(mut self, provider_ref: String, model: String) -> Self {
        self.provider_ref = provider_ref;
        self.model = model;
        self
    }
}

/// Final immutable accounting projection for one dispatch-scoped call.
#[derive(Debug, Default)]
pub struct AccountedCallReport {
    attempts: Vec<AccountedAttempt>,
    rejected_attempts: Vec<RejectedAttempt>,
    accepted_route: Option<AcceptedRoute>,
}

impl AccountedCallReport {
    pub(crate) fn new(accepted_route: Option<AcceptedRoute>) -> Self {
        Self {
            attempts: Vec::new(),
            rejected_attempts: Vec::new(),
            accepted_route,
        }
    }

    pub(crate) fn with_attempts(
        mut self,
        attempts: Vec<AccountedAttempt>,
        successful_route: Option<(String, String)>,
    ) -> Self {
        self.accepted_route = successful_route.map(|(provider_ref, model)| {
            if let Some(route) = self.accepted_route.take() {
                route.with_identity(provider_ref, model)
            } else {
                AcceptedRoute::new(provider_ref, model, None)
            }
        });
        // This is a compatibility view retained for the landed accounting seam.
        // The ordered physical-attempt report above is canonical; on a
        // transport-successful call its final leaf is the accepted response,
        // while terminal failures have no accepted route and expose every
        // completed billable leaf here.
        let rejected_len = attempts
            .len()
            .saturating_sub(usize::from(self.accepted_route.is_some()));
        self.rejected_attempts = attempts[..rejected_len]
            .iter()
            .filter_map(|attempt| match attempt.outcome() {
                AttemptUsageOutcome::Complete(usage)
                | AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(usage),
                } => Some(RejectedAttempt::new(
                    attempt.provider_ref().to_string(),
                    attempt.model().to_string(),
                    attempt.is_model_attributed(),
                    usage.clone(),
                    attempt.chargeability(),
                )),
                _ => None,
            })
            .collect();
        self.attempts = attempts;
        self
    }

    /// Reported provider/model attempts, in dispatch order.
    #[must_use]
    pub fn attempts(&self) -> &[AccountedAttempt] {
        &self.attempts
    }

    /// Conservative aggregate completeness derived from physical leaves.
    #[must_use]
    pub fn accounting_state(&self) -> CallAccountingState {
        self.attempts
            .iter()
            .fold(CallAccountingState::Complete, |state, attempt| {
                let next = match attempt.outcome() {
                    AttemptUsageOutcome::OutcomeUnknown { .. } => {
                        CallAccountingState::OutcomeUnknown
                    }
                    AttemptUsageOutcome::Invalid { .. } => CallAccountingState::Invalid,
                    AttemptUsageOutcome::Missing => CallAccountingState::Missing,
                    AttemptUsageOutcome::Complete(_) => CallAccountingState::Complete,
                };
                match (state, next) {
                    (CallAccountingState::OutcomeUnknown, _)
                    | (_, CallAccountingState::OutcomeUnknown) => {
                        CallAccountingState::OutcomeUnknown
                    }
                    (CallAccountingState::Invalid, _) | (_, CallAccountingState::Invalid) => {
                        CallAccountingState::Invalid
                    }
                    (CallAccountingState::Missing, _) | (_, CallAccountingState::Missing) => {
                        CallAccountingState::Missing
                    }
                    _ => CallAccountingState::Complete,
                }
            })
    }

    #[must_use]
    /// Rejected attempts, in dispatch order, with reported usage. An attempt
    /// can report tokens even when the provider confirms it was not billed.
    pub fn rejected_attempts(&self) -> &[RejectedAttempt] {
        &self.rejected_attempts
    }

    /// Accepted transport route, which remains provisional until runtime
    /// semantic acceptance commits its presentation fallback.
    #[must_use]
    pub fn accepted_route(&self) -> Option<&AcceptedRoute> {
        self.accepted_route.as_ref()
    }

    /// Consume this scope's compatibility projection at the runtime semantic boundary.
    #[must_use]
    pub fn into_parts(self) -> (Vec<RejectedAttempt>, Option<AcceptedRoute>) {
        (self.rejected_attempts, self.accepted_route)
    }

    #[must_use]
    pub fn into_attempts_and_parts(
        self,
    ) -> (
        Vec<AccountedAttempt>,
        Vec<RejectedAttempt>,
        Option<AcceptedRoute>,
    ) {
        (self.attempts, self.rejected_attempts, self.accepted_route)
    }

    #[must_use]
    pub(crate) fn rejected_attempt_usage(&self) -> Option<crate::traits::TokenUsage> {
        let mut total = None;
        for attempt in &self.rejected_attempts {
            crate::reliable::accumulate_usage(&mut total, Some(&attempt.usage));
        }
        total
    }
}

/// A successful response plus reported usage from attempts rejected before
/// that response was accepted. Reported tokens do not by themselves imply
/// that an attempt was billed.
///
/// `response.usage` always describes the accepted attempt. The sidecar is for
/// cost accounting only; it must not be used as context-window usage or
/// successful-response telemetry.
pub struct AccountedChatResponse {
    pub response: ChatResponse,
    /// Aggregate compatibility projection. Runtime accounting uses the opaque
    /// [`AccountedChatScope`] for exact per-attempt routes.
    pub rejected_attempt_usage: Option<crate::traits::TokenUsage>,
}

#[cfg(test)]
pub(crate) struct AccountedChatOutcome {
    pub(crate) result: anyhow::Result<AccountedChatResponse>,
    pub(crate) accounting: AccountedCallReport,
}

/// Opaque, task-local accounting lifetime for the providers/runtime dispatch seam.
///
/// It intentionally owns no route history. Callers run one provider operation
/// inside it and consume its one final accounting projection, including when
/// cancellation drops that operation before it returns a result.
#[doc(hidden)]
pub struct AccountedChatScope {
    collector: accounting::CallAccountingCollector,
    inner: crate::reliable::ReliableCallAccountingScope,
}

impl AccountedChatScope {
    /// Start the only lifecycle scope allowed by the providers/runtime
    /// accounting contract. `Default` is intentionally not implemented: it
    /// would add an unaudited second public construction capability.
    #[expect(
        clippy::new_without_default,
        reason = "a Default impl would add a second, unaudited public constructor"
    )]
    #[must_use]
    pub fn new() -> Self {
        Self {
            collector: accounting::CallAccountingCollector::default(),
            inner: crate::reliable::ReliableCallAccountingScope::default(),
        }
    }

    /// Run one provider future inside this scope's task-local collector.
    ///
    /// The scope owns reports independently of whether `future` completes,
    /// times out, or is cancelled; call [`Self::take`] afterwards exactly once.
    pub async fn scope<F: std::future::Future>(&self, future: F) -> F::Output {
        self.collector.scope(self.inner.scope(future)).await
    }

    /// Mark the completed logical operation as accepted after its caller has
    /// applied semantic validation. Physical leaf finalization remains owned
    /// by dispatch adapters.
    pub fn mark_logical_success(&self) {
        self.collector.mark_logical_success();
    }

    #[must_use]
    /// Consume the current report and reset this scope for no further reports.
    pub fn take(&self) -> AccountedCallReport {
        let (attempts, successful_route) = self.collector.close();
        self.inner.take().with_attempts(attempts, successful_route)
    }

    /// On abrupt abandonment before normal handoff, drain only attempts
    /// already known to have failed with native Anthropic incomplete output.
    #[must_use]
    pub fn take_abandoned_anthropic_incomplete(&self) -> Vec<AccountedAttempt> {
        self.collector.close_native_incomplete()
    }

    /// Preserve a semantic-empty stream cause across the exact-entry recovery walk.
    pub fn mark_stream_recovery_semantic_empty(&self) {
        crate::reliable::mark_stream_recovery_semantic_empty();
    }

    /// Preserve a stream failure's safe classification if recovery exhausts
    /// later candidates without replaying the failed stream entry.
    pub fn record_stream_recovery_failure(&self, error: &anyhow::Error) {
        crate::reliable::record_stream_recovery_failure(error);
    }

    /// Bind a pre-output native limit recovery to the exact selected Reliable entry.
    /// An accounting scope by itself does not prove a Reliable entry was selected.
    pub fn prepare_anthropic_incomplete_recovery(
        &self,
        error: &zeroclaw_api::model_provider::AnthropicIncompleteError,
    ) -> bool {
        self.collector.prepare_cap(error)
    }

    /// Clear a provisional route before an in-scope recovery replaces it.
    ///
    /// This has no presentation effect until [`commit_accepted_provider_route`]
    /// runs after runtime semantic acceptance.
    pub fn clear_provisional_provider_route(&self) {
        crate::reliable::clear_provisional_provider_route()
    }

    /// Preserve a stream consumer's observed lower-bound usage on its already
    /// started physical leaf. Never creates an attempt.
    pub fn record_stream_interruption_usage(&self, usage: crate::traits::TokenUsage) {
        accounting::record_stream_interruption_usage(usage);
    }

    /// Record usage for a terminal stream response rejected by runtime semantic
    /// validation. It preserves the physical leaf and valid lower-bound usage
    /// without treating incomplete counters as reported zero.
    pub fn record_stream_semantic_rejection_usage(&self, usage: crate::traits::TokenUsage) {
        accounting::record_stream_semantic_rejection_usage(usage);
    }
}

/// Commit a semantically accepted route for the existing fallback presenter.
///
/// Passing `None` clears a prior candidate. Call this only after the runtime
/// accepts the response; it mutates task-local presentation state, not billing.
pub fn commit_accepted_provider_route(route: Option<AcceptedRoute>) {
    crate::reliable::commit_accepted_provider_route(
        route.and_then(AcceptedRoute::into_fallback_attribution),
    )
}

/// Mark the currently executing dispatch provider as a routing/decorator
/// composite.  Provider implementations call this immediately before they
/// dispatch an inner provider.
pub(crate) fn mark_current_dispatch_composite() {
    accounting::mark_current_composite();
}

/// Mark a decorator/composite only when its returned stream is actually
/// polled. Construction is not a physical provider attempt.
pub(crate) fn stream_as_dispatch_composite<T>(
    stream: stream::BoxStream<'static, T>,
) -> stream::BoxStream<'static, T>
where
    T: Send + 'static,
{
    let mut stream = stream;
    let mut marked = false;
    stream::poll_fn(move |cx| {
        if !marked {
            marked = true;
            mark_current_dispatch_composite();
        }
        stream.as_mut().poll_next(cx)
    })
    .boxed()
}

pub(crate) fn current_dispatch_billable_usage() -> Option<crate::traits::TokenUsage> {
    accounting::current_billable_usage()
}

/// Apply the configured physical route selected by a composite to its next
/// dispatched child.  The override exists only during polling and is never
/// persisted as wrapper state.
#[doc(hidden)]
pub fn with_exact_dispatch_route<F>(
    provider_ref: String,
    model: String,
    future: F,
) -> impl Future<Output = F::Output>
where
    F: Future,
{
    accounting::exact_route_future(provider_ref, model, future)
}

pub(crate) fn stream_with_exact_dispatch_route<T>(
    provider_ref: String,
    model: String,
    stream: stream::BoxStream<'static, T>,
) -> stream::BoxStream<'static, T>
where
    T: Send + 'static,
{
    accounting::exact_route_stream(provider_ref, model, stream)
}

/// Wraps a model provider so every call opens the correct
/// `attribution_span!` automatically. See the module docs for the
/// rationale and the CI gate that enforces routing through this type.
///
/// [`ProviderDispatch::new`] owns the provider through an `Arc` and
/// [`ProviderDispatch::from_ref`] borrows it; both forms share one
/// implementation of every method.
pub struct ProviderDispatch<P = Arc<dyn ModelProvider>> {
    inner: P,
}

/// The borrowed dispatcher returned by [`ProviderDispatch::from_ref`].
pub type ProviderDispatchRef<'a> = ProviderDispatch<&'a dyn ModelProvider>;

mod target {
    use std::sync::Arc;
    use zeroclaw_api::model_provider::ModelProvider;

    /// The receiver each dispatcher form makes its provider calls through.
    ///
    /// The owned form calls through the `Arc<T>` blanket impl, which defers each
    /// async call to the provider until the dispatcher first polls it, inside the
    /// dispatcher's spans. The borrowed form calls the provider directly.
    /// Sealed: implemented only for the two dispatcher forms.
    pub trait DispatchTarget {
        fn call_target(&self) -> &dyn ModelProvider;
    }

    impl DispatchTarget for Arc<dyn ModelProvider> {
        fn call_target(&self) -> &dyn ModelProvider {
            self
        }
    }

    impl DispatchTarget for &dyn ModelProvider {
        fn call_target(&self) -> &dyn ModelProvider {
            *self
        }
    }
}

fn provider_reference(provider: &dyn ModelProvider) -> String {
    zeroclaw_api::attribution::Attributable::alias(provider).to_string()
}

/// Short-lived identity for the borrowed receivers of a single logical call.
/// Wrapper ownership is separately checked with stable instance tokens.
fn receiver_identity(provider: &dyn ModelProvider) -> usize {
    std::ptr::from_ref(provider).cast::<()>() as usize
}

fn accounted_chat_call<'a, F>(
    provider: &'a dyn ModelProvider,
    model: &'a str,
    structured: bool,
    future: F,
) -> impl Future<Output = anyhow::Result<ChatResponse>> + 'a
where
    F: Future<Output = anyhow::Result<ChatResponse>> + 'a,
{
    let provider_ref = provider_reference(provider);
    let receiver = receiver_identity(provider);
    let requested = model;
    let model = model.to_string();
    let mut future = Box::pin(future);
    let mut attempt = accounting::AttemptState::unstarted(provider_ref, model);
    let mut recovery = None;
    let mut started = false;
    futures_util::future::poll_fn(move |cx| {
        if let Err(error) = accounting::require_goal_tool_collector() {
            return Poll::Ready(Err(error.into()));
        }
        if structured && !started {
            started = true;
            match accounting::cap_recovery_for_chat(receiver, requested) {
                Ok(position) => recovery = position,
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
        attempt.start();
        let mut poll =
            || accounting::poll_cap_chat(recovery.as_ref(), || Pin::as_mut(&mut future).poll(cx));
        let result = match attempt.lease() {
            Some(lease) => lease.poll_scope(poll),
            None => poll(),
        };
        if let Poll::Ready(result) = &result
            && let Some(lease) = attempt.lease()
        {
            match result {
                Ok(response) => lease.finish_response(response),
                Err(error) => finish_provider_error(lease, error),
            }
        }
        result
    })
}

fn accounted_string_call<'a, F>(
    provider: &'a dyn ModelProvider,
    model: &'a str,
    future: F,
) -> impl Future<Output = anyhow::Result<String>> + 'a
where
    F: Future<Output = anyhow::Result<String>> + 'a,
{
    let provider_ref = provider_reference(provider);
    let model = model.to_string();
    let mut future = Box::pin(future);
    let mut attempt = accounting::AttemptState::unstarted(provider_ref, model);
    futures_util::future::poll_fn(move |cx| {
        if let Err(error) = accounting::require_goal_tool_collector() {
            return Poll::Ready(Err(error.into()));
        }
        attempt.start();
        let mut poll = || Pin::as_mut(&mut future).poll(cx);
        let result = match attempt.lease() {
            Some(lease) => lease.poll_scope(poll),
            None => poll(),
        };
        if let Poll::Ready(result) = &result
            && let Some(lease) = attempt.lease()
        {
            match result {
                Ok(_) => lease.finish_missing_response(),
                Err(error) => finish_provider_error(lease, error),
            }
        }
        result
    })
}

fn finish_provider_error(lease: &accounting::AttemptLease, error: &anyhow::Error) {
    if let Some(incomplete) = crate::anthropic_incomplete_from_error(error) {
        lease.record_native_incomplete(incomplete.output_limit_usage().cloned());
    } else {
        lease.finish_error_with_usage(crate::reliable::terminal_error_usage(error));
    }
}

/// Refuse a Goal tool stream before the provider constructs it.
///
/// This is an ordinary stream error because `StreamError::Terminal` is reserved
/// for completed non-streaming calls. A caller that falls back reaches the
/// non-streaming guard, which returns the typed refusal without dispatching.
fn refused_goal_tool_stream<T: Send + 'static>()
-> Option<stream::BoxStream<'static, StreamResult<T>>> {
    let error = accounting::require_goal_tool_collector().err()?;
    let refusal = zeroclaw_api::model_provider::StreamError::ModelProvider(error.to_string());
    Some(stream::once(std::future::ready(Err(refusal))).boxed())
}

impl ProviderDispatch {
    /// Wrap an `Arc<dyn ModelProvider>` so its method calls open
    /// `attribution_span!(&*inner)` automatically.
    #[must_use]
    pub fn new(inner: Arc<dyn ModelProvider>) -> Self {
        Self { inner }
    }

    /// Wrap a borrowed `&dyn ModelProvider`. Returns a
    /// [`ProviderDispatchRef`] for ergonomic chaining at call sites
    /// that don't hold an `Arc`.
    #[must_use]
    pub fn from_ref(inner: &dyn ModelProvider) -> ProviderDispatchRef<'_> {
        ProviderDispatchRef { inner }
    }
}

// Calls the `Arc<T>` blanket impl forwards go through `call_target()`, so each
// form reaches the provider the way it always has (see `DispatchTarget`).
// `simple_chat` and `list_models*` use `self.inner.method()`: `P` is only known
// to deref to `dyn ModelProvider`, so those reach the provider's own overrides,
// which the blanket impl does not forward.
impl<'p, P> ProviderDispatch<P>
where
    P: std::ops::Deref<Target = dyn ModelProvider + 'p> + target::DispatchTarget,
{
    /// Open `attribution_span!(&*self.inner)` + `scope!(model: model)`
    /// around the inner provider's `chat` call.
    pub async fn chat(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        self.chat_with_tool_round_policy(
            request,
            model,
            temperature,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
        )
        .await
    }

    pub async fn chat_with_tool_round_policy(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> anyhow::Result<ChatResponse> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_chat_call(&*self.inner, model, true, async move {
            zeroclaw_log::scope!(
                model: model,
                => self
                    .inner
                    .call_target()
                    .chat_with_tool_round_policy(request, model, temperature, policy)
            )
            .await
        })
        .instrument(span)
        .await
    }

    pub async fn chat_with_attempt_budget(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: &zeroclaw_api::model_provider::GenerationAttemptBudget,
    ) -> anyhow::Result<ChatResponse> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_chat_call(&*self.inner, model, true, async move {
            let result = zeroclaw_log::scope!(
                model: model,
                => self
                    .inner
                    .call_target()
                    .chat_with_attempt_budget(request, model, temperature, policy, budget)
            )
            .await;
            if let Err(error) = &result
                && error.chain().any(|source| {
                    source.is::<zeroclaw_api::model_provider::BoundedChatUnsupported>()
                })
            {
                accounting::suppress_current_attempt();
            }
            result
        })
        .instrument(span)
        .await
    }

    /// Like [`Self::chat`], while retaining rejected Reliable-attempt usage in
    /// a separate accounting sidecar.
    pub async fn chat_accounted(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<AccountedChatResponse> {
        // This private collector is not settled into a surrounding Goal.
        accounting::refuse_goal_tool_private_collector()?;
        let scope = AccountedChatScope::new();
        let result = scope.scope(self.chat(request, model, temperature)).await;
        if result.is_ok() {
            scope.mark_logical_success();
        }
        let accounting = scope.take();
        let rejected_attempt_usage = accounting.rejected_attempt_usage();
        result.map(|response| AccountedChatResponse {
            response,
            rejected_attempt_usage,
        })
    }

    #[cfg(test)]
    pub(crate) async fn chat_accounted_outcome(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> AccountedChatOutcome {
        let scope = AccountedChatScope::new();
        let result = scope.scope(self.chat(request, model, temperature)).await;
        if result.is_ok() {
            scope.mark_logical_success();
        }
        let accounting = scope.take();
        let rejected_attempt_usage = accounting.rejected_attempt_usage();
        AccountedChatOutcome {
            result: result.map(|response| AccountedChatResponse {
                response,
                rejected_attempt_usage,
            }),
            accounting,
        }
    }

    /// Recover a pre-output streamed refusal without replaying the candidate
    /// that already refused and reported usage.
    pub async fn chat_after_stream_refusal(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        refusal: crate::AnthropicRefusalError,
    ) -> anyhow::Result<ChatResponse> {
        self.chat_after_stream_refusal_with_tool_round_policy(
            request,
            model,
            temperature,
            refusal,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
        )
        .await
    }

    pub async fn chat_after_stream_refusal_with_tool_round_policy(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        refusal: crate::AnthropicRefusalError,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> anyhow::Result<ChatResponse> {
        crate::reliable::scope_stream_refusal_recovery(
            refusal,
            self.chat_with_tool_round_policy(request, model, temperature, policy),
        )
        .await
    }

    pub fn stream_chat(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        self.stream_chat_with_tool_round_policy(
            request,
            model,
            temperature,
            options,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
        )
    }

    pub fn stream_chat_with_tool_round_policy(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        if let Some(refused) = refused_goal_tool_stream() {
            return refused;
        }
        let attribution = zeroclaw_log::attribution_span!(&*self.inner);
        // Enter attribution synchronously so model_scope uses it as parent.
        // Enter model_scope while constructing the inner stream as well as while
        // polling it: providers may eagerly spawn parser tasks here, and those
        // tasks must inherit the effective model attribution.
        let _attribution_enter = attribution.enter();
        let model_scope = zeroclaw_log::info_span!(
            target: "zeroclaw_log_internal_scope",
            "zeroclaw_scope",
            model = %model,
        );
        let provider_ref = provider_reference(&*self.inner);
        let receiver = receiver_identity(&*self.inner);
        let model_name = model.to_string();
        let inner_stream = {
            let _model_enter = model_scope.enter();
            self.inner.call_target().stream_chat_with_tool_round_policy(
                request,
                model,
                temperature,
                options,
                policy,
            )
        };
        drop(_attribution_enter);
        let mut inner_stream = inner_stream;
        let mut attempt = accounting::AttemptState::unstarted(provider_ref, model_name);
        stream::poll_fn(move |cx| {
            attempt.start_structured(receiver);
            let _enter = model_scope.enter();
            let mut poll = || inner_stream.as_mut().poll_next(cx);
            let result = match attempt.lease() {
                Some(lease) => lease.poll_structured(poll),
                None => poll(),
            };
            if let Some(lease) = attempt.lease() {
                match &result {
                    Poll::Ready(Some(Ok(StreamEvent::Usage(usage)))) => {
                        lease.observe_stream_usage(usage.clone());
                    }
                    Poll::Ready(Some(Ok(StreamEvent::Final))) => lease.finish_stream(),
                    Poll::Ready(Some(Err(crate::traits::StreamError::AnthropicIncomplete(
                        error,
                    )))) => {
                        lease.record_native_incomplete(error.output_limit_usage().cloned());
                    }
                    Poll::Ready(Some(Err(_))) | Poll::Ready(None) => lease.set_unknown(),
                    Poll::Pending | Poll::Ready(Some(Ok(_))) => {}
                }
            }
            result
        })
        .boxed()
    }

    /// Dispatch a legacy chunk stream through the same first-poll accounting
    /// boundary as structured streams.
    pub fn stream_chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<crate::traits::StreamChunk>> {
        if let Some(refused) = refused_goal_tool_stream() {
            return refused;
        }
        let provider_ref = provider_reference(&*self.inner);
        let model_name = model.to_string();
        let mut inner_stream = self.inner.call_target().stream_chat_with_system(
            system_prompt,
            message,
            model,
            temperature,
            options,
        );
        let mut attempt = accounting::AttemptState::unstarted(provider_ref, model_name);
        stream::poll_fn(move |cx| {
            attempt.start();
            let mut poll = || inner_stream.as_mut().poll_next(cx);
            let result = match attempt.lease() {
                Some(lease) => lease.poll_scope(poll),
                None => poll(),
            };
            if let Some(lease) = attempt.lease() {
                match &result {
                    Poll::Ready(Some(Ok(chunk))) if chunk.is_final => lease.finish_stream(),
                    Poll::Ready(Some(Err(_))) | Poll::Ready(None) => lease.set_unknown(),
                    Poll::Pending | Poll::Ready(Some(Ok(_))) => {}
                }
            }
            result
        })
        .boxed()
    }

    pub fn stream_chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<crate::traits::StreamChunk>> {
        if let Some(refused) = refused_goal_tool_stream() {
            return refused;
        }
        let provider_ref = provider_reference(&*self.inner);
        let model_name = model.to_string();
        let mut inner_stream = self.inner.call_target().stream_chat_with_history(
            messages,
            model,
            temperature,
            options,
        );
        let mut attempt = accounting::AttemptState::unstarted(provider_ref, model_name);
        stream::poll_fn(move |cx| {
            attempt.start();
            let mut poll = || inner_stream.as_mut().poll_next(cx);
            let result = match attempt.lease() {
                Some(lease) => lease.poll_scope(poll),
                None => poll(),
            };
            if let Some(lease) = attempt.lease() {
                match &result {
                    Poll::Ready(Some(Ok(chunk))) if chunk.is_final => lease.finish_stream(),
                    Poll::Ready(Some(Err(_))) | Poll::Ready(None) => lease.set_unknown(),
                    Poll::Pending | Poll::Ready(Some(Ok(_))) => {}
                }
            }
            result
        })
        .boxed()
    }

    /// Wrap the inner provider's `simple_chat`. Dispatched through
    /// `self.inner` so a concrete `simple_chat` override on the inner
    /// provider is honored (rather than the trait default that
    /// delegates to `chat_with_system`).
    pub async fn simple_chat(
        &self,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_string_call(&*self.inner, model, async move {
            zeroclaw_log::scope!(
                model: model,
                => self.inner.simple_chat(message, model, temperature)
            )
            .await
        })
        .instrument(span)
        .await
    }

    /// Wrap the inner provider's `chat_with_system`.
    pub async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_string_call(&*self.inner, model, async move {
            zeroclaw_log::scope!(
                model: model,
                => self
                    .inner
                    .call_target()
                    .chat_with_system(system_prompt, message, model, temperature)
            )
            .await
        })
        .instrument(span)
        .await
    }

    /// Wrap the inner provider's `chat_with_history`.
    pub async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_string_call(&*self.inner, model, async move {
            zeroclaw_log::scope!(
                model: model,
                => self.inner.call_target().chat_with_history(messages, model, temperature)
            )
            .await
        })
        .instrument(span)
        .await
    }

    /// Wrap the inner provider's `chat_with_tools`.
    pub async fn chat_with_tools(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_chat_call(&*self.inner, model, false, async move {
            zeroclaw_log::scope!(
                model: model,
                => self.inner.call_target().chat_with_tools(messages, tools, model, temperature)
            )
            .await
        })
        .instrument(span)
        .await
    }

    /// Like [`Self::chat_with_tools`], while retaining rejected
    /// Reliable-attempt usage in a separate accounting sidecar.
    pub async fn chat_with_tools_accounted(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<AccountedChatResponse> {
        // Do not shadow an outer Goal collector with an unsettled private one.
        accounting::refuse_goal_tool_private_collector()?;
        let scope = AccountedChatScope::new();
        let result = scope
            .scope(self.chat_with_tools(messages, tools, model, temperature))
            .await;
        if result.is_ok() {
            scope.mark_logical_success();
        }
        let accounting = scope.take();
        let rejected_attempt_usage = accounting.rejected_attempt_usage();
        result.map(|response| AccountedChatResponse {
            response,
            rejected_attempt_usage,
        })
    }

    /// Wrap the inner provider's `list_models`. No `model` parameter,
    /// so attribution only.
    pub async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        self.inner.list_models().instrument(span).await
    }

    /// Wrap the inner provider's `list_models_with_pricing`.
    pub async fn list_models_with_pricing(&self) -> anyhow::Result<Vec<ModelInfo>> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        self.inner.list_models_with_pricing().instrument(span).await
    }

    /// Wrap the inner provider's `warmup`. No `model` parameter, so
    /// attribution only.
    pub async fn warmup(&self) -> anyhow::Result<()> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        self.inner.call_target().warmup().instrument(span).await
    }
}

impl<'a> ProviderDispatchRef<'a> {
    #[must_use]
    pub fn inner(&self) -> &'a dyn ModelProvider {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::sync::Arc;
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::{
        ChatRequest, ChatResponse, ModelProvider, StreamChunk, StreamEvent, StreamOptions,
        StreamResult, ToolRoundPolicy,
    };

    #[test]
    fn accepted_usage_requires_terminal_provenance_and_coherent_observation() {
        let usage = |input, output, cached, written| crate::traits::TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cached,
            cache_creation_input_tokens: written,
            ..Default::default()
        };
        let raw = usage(Some(50), None, None, None);
        let observed = usage(Some(50), Some(5), None, None);
        let make_attempt = |outcome, decoded_terminal| {
            AccountedAttempt::new(
                "provider".into(),
                "model".into(),
                true,
                outcome,
                AttemptChargeability::Billable,
                decoded_terminal,
            )
        };
        let attempt = |observed, decoded_terminal| {
            make_attempt(
                AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(observed),
                },
                decoded_terminal,
            )
        };
        let marked = attempt(observed.clone(), true);
        assert_eq!(
            AccountedAttempt::accepted_usage(Some(&marked), Some(&raw))
                .unwrap()
                .output_tokens,
            Some(5)
        );
        let unmarked = attempt(observed, false);
        assert!(std::ptr::eq(
            AccountedAttempt::accepted_usage(Some(&unmarked), Some(&raw)).unwrap(),
            &raw
        ));
        for invalid in [
            usage(Some(49), Some(5), None, None),
            usage(Some(50), Some(5), Some(40), Some(11)),
            usage(Some(u64::MAX), Some(5), None, None),
        ] {
            let marked = attempt(invalid, true);
            assert!(std::ptr::eq(
                AccountedAttempt::accepted_usage(Some(&marked), Some(&raw)).unwrap(),
                &raw
            ));
        }
        let zero = usage(Some(50), Some(0), None, None);
        let marked = attempt(zero.clone(), true);
        assert_eq!(
            AccountedAttempt::accepted_usage(Some(&marked), Some(&zero))
                .unwrap()
                .output_tokens,
            Some(0)
        );

        let cache_only_top = usage(Some(4), Some(5), Some(4), None);
        let fuller = attempt(usage(Some(54), Some(5), Some(4), None), true);
        assert_eq!(
            AccountedAttempt::accepted_usage(Some(&fuller), Some(&cache_only_top))
                .unwrap()
                .input_tokens,
            Some(54)
        );
        let partial = make_attempt(
            AttemptUsageOutcome::Invalid {
                observed: usage(Some(42), None, None, None),
                reason: InvalidUsageReason::MissingOutput,
            },
            true,
        );
        let top_partial = usage(Some(10), None, None, None);
        let selected =
            AccountedAttempt::accepted_usage(Some(&partial), Some(&top_partial)).unwrap();
        assert_eq!(
            (selected.input_tokens, selected.output_tokens),
            (Some(42), None)
        );
        let cache_without_total = make_attempt(
            AttemptUsageOutcome::Invalid {
                observed: usage(None, Some(5), Some(4), None),
                reason: InvalidUsageReason::MissingInput,
            },
            true,
        );
        assert!(AccountedAttempt::accepted_usage(Some(&cache_without_total), None).is_none());
        let complete = make_attempt(
            AttemptUsageOutcome::Complete(usage(Some(50), Some(5), None, None)),
            true,
        );
        assert!(std::ptr::eq(
            AccountedAttempt::accepted_usage(Some(&complete), Some(&raw)).unwrap(),
            &raw
        ));
    }

    struct FakeAnthropic {
        alias: String,
    }

    impl Attributable for FakeAnthropic {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Anthropic))
        }
        fn alias(&self) -> &str {
            &self.alias
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for FakeAnthropic {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            zeroclaw_log::record!(
                INFO,
                zeroclaw_log::Event::new(module_path!(), zeroclaw_log::Action::Note),
                "fake-anthropic chat called"
            );
            Ok(ChatResponse {
                text: Some(String::new()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    struct UsageFake {
        usage: Option<crate::traits::TokenUsage>,
    }

    impl Attributable for UsageFake {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "configured.usage"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for UsageFake {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: self.usage.clone(),
                reasoning_content: None,
            })
        }
    }

    struct FailingOrPendingFake {
        pending: bool,
    }

    impl Attributable for FailingOrPendingFake {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "configured.failing"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for FailingOrPendingFake {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            if self.pending {
                futures_util::future::pending::<()>().await;
                unreachable!("the pending provider future cannot complete")
            }
            anyhow::bail!("expected direct failure")
        }
    }

    #[tokio::test]
    async fn direct_error_and_after_poll_future_drop_are_unknown_attempts() {
        let messages = vec![ChatMessage::user("hello")];
        for pending in [false, true] {
            let provider = FailingOrPendingFake { pending };
            let scope = AccountedChatScope::new();
            scope
                .scope(async {
                    let dispatch = ProviderDispatch::from_ref(&provider);
                    let call = dispatch.chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "served-model",
                        None,
                    );
                    if pending {
                        assert!(
                            tokio::time::timeout(std::time::Duration::from_millis(1), call)
                                .await
                                .is_err()
                        );
                    } else {
                        assert!(call.await.is_err());
                    }
                })
                .await;
            let report = scope.take();
            assert_eq!(report.attempts().len(), 1);
            assert!(matches!(
                report.attempts()[0].outcome(),
                AttemptUsageOutcome::OutcomeUnknown { observed: None }
            ));
        }
    }

    #[tokio::test]
    async fn legacy_system_chat_is_a_missing_usage_physical_attempt() {
        let provider = UsageFake { usage: None };
        let scope = AccountedChatScope::new();
        let result = scope
            .scope(async {
                ProviderDispatch::from_ref(&provider)
                    .chat_with_system(None, "hello", "served-model", None)
                    .await
            })
            .await;
        assert_eq!(result.expect("legacy call succeeds"), "ok");

        let report = scope.take();
        assert_eq!(report.attempts().len(), 1);
        assert_eq!(report.attempts()[0].provider_ref(), "configured.usage");
        assert_eq!(report.attempts()[0].model(), "served-model");
        assert!(matches!(
            report.attempts()[0].outcome(),
            AttemptUsageOutcome::Missing
        ));
    }

    #[tokio::test]
    async fn direct_dispatch_classifies_complete_zero_invalid_and_missing_usage() {
        let cases = [
            (
                Some(crate::traits::TokenUsage {
                    input_tokens: Some(3),
                    output_tokens: Some(2),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                "complete",
            ),
            (
                Some(crate::traits::TokenUsage {
                    input_tokens: Some(0),
                    output_tokens: Some(0),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                "zero",
            ),
            (
                Some(crate::traits::TokenUsage {
                    input_tokens: None,
                    output_tokens: Some(2),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                "invalid",
            ),
            (None, "missing"),
        ];
        let messages = vec![ChatMessage::user("hello")];
        for (usage, expected) in cases {
            let provider = UsageFake { usage };
            let outcome = ProviderDispatch::from_ref(&provider)
                .chat_accounted_outcome(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "model",
                    None,
                )
                .await;
            assert!(outcome.result.is_ok());
            assert_eq!(outcome.accounting.attempts().len(), 1);
            let outcome = outcome.accounting.attempts()[0].outcome();
            match expected {
                "complete" | "zero" => assert!(matches!(outcome, AttemptUsageOutcome::Complete(_))),
                "invalid" => assert!(matches!(outcome, AttemptUsageOutcome::Invalid { .. })),
                "missing" => assert!(matches!(outcome, AttemptUsageOutcome::Missing)),
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn accounted_dispatch_creates_one_missing_leaf_on_first_poll() {
        let fake: Arc<dyn ModelProvider> = Arc::new(FakeAnthropic {
            alias: "configured.fake".to_string(),
        });
        let dispatch = ProviderDispatch::new(fake);
        let scope = AccountedChatScope::new();
        let request = ChatRequest {
            messages: &[ChatMessage::user("hello")],
            tools: None,
            thinking_level: None,
            thinking: None,
        };

        let result = scope.scope(dispatch.chat(request, "model", None)).await;
        assert!(result.is_ok());
        let report = scope.take();
        assert_eq!(report.attempts().len(), 1);
        let attempt = &report.attempts()[0];
        assert_eq!(attempt.provider_ref(), "configured.fake");
        assert_eq!(attempt.model(), "model");
        assert!(matches!(attempt.outcome(), AttemptUsageOutcome::Missing));
    }

    #[tokio::test]
    async fn unpolled_direct_stream_creates_no_attempt() {
        let fake: Arc<dyn ModelProvider> = Arc::new(FakeAnthropic {
            alias: "configured.fake".to_string(),
        });
        let dispatch = ProviderDispatch::new(fake);
        let scope = AccountedChatScope::new();
        let messages = vec![ChatMessage::user("hello")];

        scope
            .scope(async {
                let stream = dispatch.stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "model",
                    None,
                    StreamOptions::new(true),
                );
                drop(stream);
            })
            .await;

        assert!(scope.take().attempts().is_empty());
    }

    #[tokio::test]
    async fn pre_poll_cancellation_creates_no_direct_attempt() {
        let fake: Arc<dyn ModelProvider> = Arc::new(FakeAnthropic {
            alias: "configured.fake".to_string(),
        });
        let dispatch = ProviderDispatch::new(fake);
        let scope = AccountedChatScope::new();
        let cancellation = tokio_util::sync::CancellationToken::new();
        cancellation.cancel();
        let messages = vec![ChatMessage::user("hello")];

        scope
            .scope(async {
                let call = dispatch.chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "model",
                    None,
                );
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {}
                    _ = call => panic!("the cancelled branch must win before the provider is polled"),
                }
            })
            .await;

        assert!(scope.take().attempts().is_empty());
    }

    #[tokio::test]
    async fn dispatch_chat_attaches_inner_provider_attribution() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let fake: Arc<dyn ModelProvider> = Arc::new(FakeAnthropic {
            alias: "test-alias".into(),
        });
        let dispatch = ProviderDispatch::new(fake);
        let request = ChatRequest {
            messages: &[],
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let _ = dispatch.chat(request, "claude-sonnet-4-6", None).await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut found = false;
        while !found && std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .map(|s| s.contains("fake-anthropic chat called"))
                        .unwrap_or(false)
                    {
                        let zc = value.get("zeroclaw").expect("zeroclaw block present");
                        assert_eq!(
                            zc.get("model_provider").and_then(|v| v.as_str()),
                            Some("anthropic.test-alias"),
                            "expected composite model_provider; got: {zc:?}"
                        );
                        assert_eq!(
                            zc.get("model_provider_type").and_then(|v| v.as_str()),
                            Some("anthropic"),
                        );
                        assert_eq!(
                            zc.get("model_provider_alias").and_then(|v| v.as_str()),
                            Some("test-alias"),
                        );
                        assert_eq!(
                            zc.get("model").and_then(|v| v.as_str()),
                            Some("claude-sonnet-4-6"),
                        );
                        found = true;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_elapsed) => {}
            }
        }
        assert!(found, "did not capture the fake-anthropic event");
        zeroclaw_log::clear_broadcast_hook();
    }

    struct StreamingFake {
        alias: String,
        expected_policy: ToolRoundPolicy,
    }

    impl Attributable for StreamingFake {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Anthropic))
        }
        fn alias(&self) -> &str {
            &self.alias
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for StreamingFake {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("not used in stream test")
        }

        fn stream_chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
            options: StreamOptions,
            policy: ToolRoundPolicy,
        ) -> futures_util::stream::BoxStream<'static, StreamResult<StreamEvent>> {
            assert_eq!(policy, self.expected_policy);
            self.stream_chat(request, model, temperature, options)
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> futures_util::stream::BoxStream<'static, StreamResult<StreamEvent>> {
            zeroclaw_log::record!(
                INFO,
                zeroclaw_log::Event::new(module_path!(), zeroclaw_log::Action::Note),
                "streaming-fake stream created"
            );
            futures_util::stream::unfold(0u8, |state| async move {
                match state {
                    0 => {
                        zeroclaw_log::record!(
                            INFO,
                            zeroclaw_log::Event::new(module_path!(), zeroclaw_log::Action::Note,),
                            "streaming-fake chunk"
                        );
                        Some((Ok(StreamEvent::TextDelta(StreamChunk::delta("hi"))), 1u8))
                    }
                    1 => Some((Ok(StreamEvent::Final), 2u8)),
                    _ => None,
                }
            })
            .boxed()
        }
    }

    #[derive(Clone, Copy)]
    enum AccountingStreamMode {
        Final,
        Error,
        Eof,
        Pending,
    }

    struct AccountingStreamFake {
        mode: AccountingStreamMode,
    }

    impl Attributable for AccountingStreamFake {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "configured.stream"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for AccountingStreamFake {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> futures_util::stream::BoxStream<'static, StreamResult<StreamEvent>> {
            match self.mode {
                AccountingStreamMode::Final => stream::iter(vec![Ok(StreamEvent::Final)]).boxed(),
                AccountingStreamMode::Error => {
                    stream::iter(vec![Err(crate::traits::StreamError::ModelProvider(
                        "expected stream failure".to_string(),
                    ))])
                    .boxed()
                }
                AccountingStreamMode::Eof => stream::empty().boxed(),
                AccountingStreamMode::Pending => stream::pending().boxed(),
            }
        }
    }

    #[tokio::test]
    async fn direct_stream_final_error_and_eof_have_distinct_closed_outcomes() {
        let messages = vec![ChatMessage::user("hello")];
        for (mode, expected_final) in [
            (AccountingStreamMode::Final, true),
            (AccountingStreamMode::Error, false),
            (AccountingStreamMode::Eof, false),
        ] {
            let scope = AccountedChatScope::new();
            let provider = AccountingStreamFake { mode };
            scope
                .scope(async {
                    let mut stream = ProviderDispatch::from_ref(&provider).stream_chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "served-model",
                        None,
                        StreamOptions::new(true),
                    );
                    while stream.next().await.is_some() {}
                })
                .await;

            let report = scope.take();
            assert_eq!(report.attempts().len(), 1);
            let leaf = &report.attempts()[0];
            assert_eq!(
                (leaf.provider_ref(), leaf.model()),
                ("configured.stream", "served-model")
            );
            if expected_final {
                assert!(matches!(leaf.outcome(), AttemptUsageOutcome::Missing));
                assert!(report.accepted_route().is_some());
            } else {
                assert!(matches!(
                    leaf.outcome(),
                    AttemptUsageOutcome::OutcomeUnknown { observed: None }
                ));
                assert!(report.accepted_route().is_none());
            }
        }
    }

    #[tokio::test]
    async fn after_first_poll_stream_drop_is_reported_as_unknown() {
        let scope = AccountedChatScope::new();
        let provider = AccountingStreamFake {
            mode: AccountingStreamMode::Pending,
        };
        let messages = vec![ChatMessage::user("hello")];
        scope
            .scope(async {
                let mut stream = ProviderDispatch::from_ref(&provider).stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "served-model",
                    None,
                    StreamOptions::new(true),
                );
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(1), stream.next())
                        .await
                        .is_err()
                );
                drop(stream);
            })
            .await;

        let report = scope.take();
        assert_eq!(report.attempts().len(), 1);
        assert!(matches!(
            report.attempts()[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
    }

    #[tokio::test]
    async fn dispatch_stream_creation_and_chunk_records_carry_attribution() {
        for policy in [ToolRoundPolicy::Batch, ToolRoundPolicy::Single] {
            assert_stream_creation_and_chunk_records_carry_attribution(false, policy).await;
        }
    }

    #[tokio::test]
    async fn dispatch_ref_stream_creation_and_chunk_records_carry_attribution() {
        for policy in [ToolRoundPolicy::Batch, ToolRoundPolicy::Single] {
            assert_stream_creation_and_chunk_records_carry_attribution(true, policy).await;
        }
    }

    async fn assert_stream_creation_and_chunk_records_carry_attribution(
        borrowed: bool,
        policy: ToolRoundPolicy,
    ) {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let fake: Arc<dyn ModelProvider> = Arc::new(StreamingFake {
            alias: "stream-alias".into(),
            expected_policy: policy,
        });
        let request = ChatRequest {
            messages: &[],
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let mut stream = if borrowed {
            ProviderDispatch::from_ref(fake.as_ref()).stream_chat_with_tool_round_policy(
                request,
                "claude-sonnet-4-6",
                None,
                StreamOptions::default(),
                policy,
            )
        } else {
            ProviderDispatch::new(fake).stream_chat_with_tool_round_policy(
                request,
                "claude-sonnet-4-6",
                None,
                StreamOptions::default(),
                policy,
            )
        };
        while stream.next().await.is_some() {}

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut found_creation = false;
        let mut found_chunk = false;
        while !(found_creation && found_chunk) && std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    let message = value.get("message").and_then(|value| value.as_str());
                    if matches!(
                        message,
                        Some("streaming-fake stream created" | "streaming-fake chunk")
                    ) {
                        let zc = value.get("zeroclaw").expect("zeroclaw block present");
                        assert_eq!(
                            zc.get("model_provider_alias").and_then(|v| v.as_str()),
                            Some("stream-alias"),
                            "stream record not attributed; zc: {zc:?}",
                        );
                        assert_eq!(
                            zc.get("model_provider_type").and_then(|v| v.as_str()),
                            Some("anthropic"),
                        );
                        assert_eq!(
                            zc.get("model").and_then(|v| v.as_str()),
                            Some("claude-sonnet-4-6"),
                        );
                        found_creation |= message == Some("streaming-fake stream created");
                        found_chunk |= message == Some("streaming-fake chunk");
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_elapsed) => {}
            }
        }
        assert!(
            found_creation,
            "stream creation record was not attributed with provider/model"
        );
        assert!(found_chunk, "stream chunk record was not attributed");
        zeroclaw_log::clear_broadcast_hook();
    }

    #[tokio::test]
    async fn dispatch_ref_chat_attaches_inner_provider_attribution() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        // Hold the fake by ownership but pass &dyn to the borrowed
        // dispatcher — exercises the call shape that the runtime's
        // turn helpers use.
        let fake = FakeAnthropic {
            alias: "ref-alias".into(),
        };
        let dispatch = ProviderDispatch::from_ref(&fake as &dyn ModelProvider);
        let request = ChatRequest {
            messages: &[],
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let _ = dispatch.chat(request, "claude-sonnet-4-6", None).await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut found = false;
        while !found && std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .map(|s| s.contains("fake-anthropic chat called"))
                        .unwrap_or(false)
                    {
                        let zc = value.get("zeroclaw").expect("zeroclaw block present");
                        assert_eq!(
                            zc.get("model_provider_alias").and_then(|v| v.as_str()),
                            Some("ref-alias"),
                        );
                        assert_eq!(
                            zc.get("model_provider_type").and_then(|v| v.as_str()),
                            Some("anthropic"),
                        );
                        assert_eq!(
                            zc.get("model").and_then(|v| v.as_str()),
                            Some("claude-sonnet-4-6"),
                        );
                        found = true;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_elapsed) => {}
            }
        }
        assert!(
            found,
            "did not capture the fake-anthropic event via borrowed dispatcher",
        );
        zeroclaw_log::clear_broadcast_hook();
    }

    /// Succeeds on every dispatcher-visible method, so each dispatcher method
    /// leaves exactly the accounting it produces for a healthy provider.
    struct EveryMethodFake;

    impl Attributable for EveryMethodFake {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "p"
        }
    }

    fn complete_usage() -> crate::traits::TokenUsage {
        crate::traits::TokenUsage {
            input_tokens: Some(3),
            output_tokens: Some(2),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for EveryMethodFake {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: Some(complete_usage()),
                reasoning_content: None,
            })
        }

        async fn list_models(&self) -> anyhow::Result<Vec<String>> {
            Ok(vec!["m".to_string()])
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            let events = [StreamEvent::Usage(complete_usage()), StreamEvent::Final];
            stream::iter(events.map(Ok)).boxed()
        }

        fn stream_chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
            let chunks = [StreamChunk::delta("ok"), StreamChunk::final_chunk()];
            stream::iter(chunks.map(Ok)).boxed()
        }
    }

    #[tokio::test]
    async fn goal_tool_dispatch_refuses_unaccounted_model_calls() {
        let provider = EveryMethodFake;
        let dispatch = ProviderDispatch::from_ref(&provider);
        let history = [ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &history,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        scope_goal_tool_usage(async {
            let error = dispatch.chat(request, "m", None).await.unwrap_err();
            assert!(is_unaccounted_goal_tool_call(&error));
            assert!(crate::reliable::is_non_retryable(&error));
            let budget = zeroclaw_api::model_provider::GenerationAttemptBudget::new(1);
            assert!(
                dispatch
                    .chat_with_attempt_budget(request, "m", None, ToolRoundPolicy::Batch, &budget)
                    .await
                    .is_err()
            );
            assert_eq!(budget.remaining(), 1);
            assert!(dispatch.chat_accounted(request, "m", None).await.is_err());
            assert!(dispatch.simple_chat("hello", "m", None).await.is_err());
            assert!(
                dispatch
                    .chat_with_history(&history, "m", None)
                    .await
                    .is_err()
            );
            assert!(
                dispatch
                    .chat_with_tools(&history, &[], "m", None)
                    .await
                    .is_err()
            );
            assert!(
                dispatch
                    .chat_with_tools_accounted(&history, &[], "m", None)
                    .await
                    .is_err()
            );
            assert!(
                dispatch
                    .chat_with_system(None, "hello", "m", None)
                    .await
                    .is_err()
            );
            let mut stream = dispatch.stream_chat(request, "m", None, StreamOptions::new(true));
            assert!(stream.next().await.unwrap().is_err());
            let mut stream = dispatch.stream_chat_with_system(
                None,
                "hello",
                "m",
                None,
                StreamOptions::new(true),
            );
            assert!(stream.next().await.unwrap().is_err());
            let mut stream =
                dispatch.stream_chat_with_history(&history, "m", None, StreamOptions::new(true));
            assert!(stream.next().await.unwrap().is_err());
            assert!(dispatch.list_models().await.is_ok());
        })
        .await;

        assert!(dispatch.chat(request, "m", None).await.is_ok());
        let scope = AccountedChatScope::new();
        assert!(
            scope_goal_tool_usage(scope.scope(dispatch.chat(request, "m", None)))
                .await
                .is_ok()
        );
        scope_goal_tool_usage(scope.scope(async {
            assert!(dispatch.chat_accounted(request, "m", None).await.is_err());
            assert!(
                dispatch
                    .chat_with_tools_accounted(&history, &[], "m", None)
                    .await
                    .is_err()
            );
        }))
        .await;
    }

    #[tokio::test]
    async fn goal_tool_stream_refusal_precedes_provider_stream_construction() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct EagerStream(Arc<AtomicUsize>);
        impl Attributable for EagerStream {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "eager"
            }
        }
        #[async_trait::async_trait]
        impl ModelProvider for EagerStream {
            async fn chat_with_system(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
                _: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("ok".into())
            }
            async fn chat(
                &self,
                _: ChatRequest<'_>,
                _: &str,
                _: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(ChatResponse {
                    text: Some("ok".into()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
            fn stream_chat_with_tool_round_policy(
                &self,
                _: ChatRequest<'_>,
                _: &str,
                _: Option<f64>,
                _: StreamOptions,
                _: ToolRoundPolicy,
            ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                stream::empty().boxed()
            }
            fn stream_chat_with_system(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
                _: Option<f64>,
                _: StreamOptions,
            ) -> stream::BoxStream<'static, StreamResult<crate::traits::StreamChunk>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                stream::empty().boxed()
            }
            fn stream_chat_with_history(
                &self,
                _: &[ChatMessage],
                _: &str,
                _: Option<f64>,
                _: StreamOptions,
            ) -> stream::BoxStream<'static, StreamResult<crate::traits::StreamChunk>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                stream::empty().boxed()
            }
        }

        async fn assert_refused<T>(mut stream: stream::BoxStream<'static, StreamResult<T>>) {
            let error = match stream.next().await {
                Some(Err(error)) => error,
                _ => panic!("expected a stream refusal"),
            };
            assert!(matches!(
                error,
                zeroclaw_api::model_provider::StreamError::ModelProvider(ref message)
                    if message.contains("was not sent")
            ));
            assert!(stream.next().await.is_none());
        }

        let constructions = Arc::new(AtomicUsize::new(0));
        let provider = EagerStream(Arc::clone(&constructions));
        let dispatch = ProviderDispatch::from_ref(&provider);
        let request = ChatRequest {
            messages: &[],
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let history = [ChatMessage::user("hello")];
        scope_goal_tool_usage(async {
            assert_refused(dispatch.stream_chat(request, "m", None, StreamOptions::new(true)))
                .await;
            let error = dispatch.chat(request, "m", None).await.unwrap_err();
            assert!(is_unaccounted_goal_tool_call(&error));
            assert!(crate::reliable::is_non_retryable(&error));
            assert_refused(dispatch.stream_chat_with_system(
                None,
                "hello",
                "m",
                None,
                StreamOptions::new(true),
            ))
            .await;
            let error = dispatch.chat(request, "m", None).await.unwrap_err();
            assert!(is_unaccounted_goal_tool_call(&error));
            assert!(crate::reliable::is_non_retryable(&error));
            assert_refused(dispatch.stream_chat_with_history(
                &history,
                "m",
                None,
                StreamOptions::new(true),
            ))
            .await;
            let error = dispatch.chat(request, "m", None).await.unwrap_err();
            assert!(is_unaccounted_goal_tool_call(&error));
            assert!(crate::reliable::is_non_retryable(&error));
        })
        .await;
        assert_eq!(constructions.load(Ordering::SeqCst), 0);

        async fn exercise(
            dispatch: &ProviderDispatchRef<'_>,
            request: ChatRequest<'_>,
            history: &[ChatMessage],
        ) {
            dispatch.chat(request, "m", None).await.unwrap();
            drop(dispatch.stream_chat(request, "m", None, StreamOptions::new(true)));
            drop(dispatch.stream_chat_with_system(
                None,
                "hello",
                "m",
                None,
                StreamOptions::new(true),
            ));
            drop(dispatch.stream_chat_with_history(history, "m", None, StreamOptions::new(true)));
        }
        exercise(&dispatch, request, &history).await;
        assert_eq!(constructions.load(Ordering::SeqCst), 4);
        let scope = AccountedChatScope::new();
        scope_goal_tool_usage(scope.scope(exercise(&dispatch, request, &history))).await;
        assert_eq!(constructions.load(Ordering::SeqCst), 8);
        assert!(AccountedChatScope::new().take().attempts().is_empty());
    }

    /// Runs one dispatcher call in its own accounting scope and summarises
    /// the result, accounting state, attempt leaves and accepted route.
    async fn account<T>(name: &str, call: impl Future<Output = anyhow::Result<T>>) -> String {
        let scope = AccountedChatScope::new();
        let ok = scope.scope(call).await.is_ok();
        let report = scope.take();
        let leaves: Vec<String> = report
            .attempts()
            .iter()
            .map(|attempt| {
                let outcome = match attempt.outcome() {
                    AttemptUsageOutcome::Complete(_) => "complete",
                    AttemptUsageOutcome::Missing => "missing",
                    AttemptUsageOutcome::Invalid { .. } => "invalid",
                    AttemptUsageOutcome::OutcomeUnknown { .. } => "unknown",
                };
                format!("{}/{}={outcome}", attempt.provider_ref(), attempt.model())
            })
            .collect();
        let state = report.accounting_state();
        let accepted = report.accepted_route().is_some();
        format!("{name} ok={ok} {state:?} {leaves:?} accepted={accepted}")
    }

    async fn drain<T>(
        mut events: stream::BoxStream<'static, StreamResult<T>>,
    ) -> anyhow::Result<()> {
        while let Some(event) = events.next().await {
            event.map_err(|error| anyhow::Error::msg(error.to_string()))?;
        }
        Ok(())
    }

    /// Drives every public dispatcher method once. A macro because the owned
    /// and borrowed dispatchers share method names but no trait.
    macro_rules! account_every_method {
        ($dispatch:expr) => {{
            let d = $dispatch;
            let history = [ChatMessage::user("hello")];
            let request = ChatRequest {
                messages: &history,
                tools: None,
                thinking_level: None,
                thinking: None,
            };
            let refusal = || crate::AnthropicRefusalError {
                requested_model: "m".to_string(),
                category: None,
                usage: None,
                attempted_candidate: None,
                attempted_candidate_index: None,
            };
            let single = ToolRoundPolicy::Single;
            let opts = StreamOptions::new(true);
            vec![
                account("chat", d.chat(request, "m", None)).await,
                account(
                    "chat_trp",
                    d.chat_with_tool_round_policy(request, "m", None, single),
                )
                .await,
                account("chat_accounted", d.chat_accounted(request, "m", None)).await,
                account(
                    "refusal",
                    d.chat_after_stream_refusal(request, "m", None, refusal()),
                )
                .await,
                account(
                    "refusal_trp",
                    d.chat_after_stream_refusal_with_tool_round_policy(
                        request,
                        "m",
                        None,
                        refusal(),
                        single,
                    ),
                )
                .await,
                account("stream", drain(d.stream_chat(request, "m", None, opts))).await,
                account(
                    "stream_trp",
                    drain(d.stream_chat_with_tool_round_policy(request, "m", None, opts, single)),
                )
                .await,
                account(
                    "stream_system",
                    drain(d.stream_chat_with_system(None, "hello", "m", None, opts)),
                )
                .await,
                account(
                    "stream_history",
                    drain(d.stream_chat_with_history(&history, "m", None, opts)),
                )
                .await,
                account("simple", d.simple_chat("hello", "m", None)).await,
                account("system", d.chat_with_system(None, "hello", "m", None)).await,
                account("history", d.chat_with_history(&history, "m", None)).await,
                account("tools", d.chat_with_tools(&history, &[], "m", None)).await,
                account(
                    "tools_accounted",
                    d.chat_with_tools_accounted(&history, &[], "m", None),
                )
                .await,
                account("list_models", d.list_models()).await,
                account("list_models_pricing", d.list_models_with_pricing()).await,
                account("warmup", d.warmup()).await,
            ]
        }};
    }

    #[tokio::test]
    async fn owned_and_borrowed_dispatch_account_every_method_identically() {
        let provider: Arc<dyn ModelProvider> = Arc::new(EveryMethodFake);
        let owned = account_every_method!(ProviderDispatch::new(Arc::clone(&provider)));
        let borrowed = account_every_method!(ProviderDispatch::from_ref(provider.as_ref()));
        assert_eq!(owned, borrowed);
        let expected = [
            r#"chat ok=true Complete ["p/m=complete"] accepted=false"#,
            r#"chat_trp ok=true Complete ["p/m=complete"] accepted=false"#,
            r#"chat_accounted ok=true Complete [] accepted=false"#,
            r#"refusal ok=true Complete ["p/m=complete"] accepted=false"#,
            r#"refusal_trp ok=true Complete ["p/m=complete"] accepted=false"#,
            r#"stream ok=true Complete ["p/m=complete"] accepted=true"#,
            r#"stream_trp ok=true Complete ["p/m=complete"] accepted=true"#,
            r#"stream_system ok=true Missing ["p/m=missing"] accepted=true"#,
            r#"stream_history ok=true Missing ["p/m=missing"] accepted=true"#,
            r#"simple ok=true Missing ["p/m=missing"] accepted=false"#,
            r#"system ok=true Missing ["p/m=missing"] accepted=false"#,
            r#"history ok=true Missing ["p/m=missing"] accepted=false"#,
            r#"tools ok=true Missing ["p/m=missing"] accepted=false"#,
            r#"tools_accounted ok=true Complete [] accepted=false"#,
            r#"list_models ok=true Complete [] accepted=false"#,
            r#"list_models_pricing ok=true Complete [] accepted=false"#,
            r#"warmup ok=true Complete [] accepted=false"#,
        ];
        assert_eq!(borrowed, expected);
    }

    /// Logs while building its `warmup` future, as a hand-written (not
    /// `#[async_trait]`) implementation may.
    struct EagerWarmupFake;

    impl Attributable for EagerWarmupFake {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Anthropic))
        }

        fn alias(&self) -> &str {
            "eager-alias"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for EagerWarmupFake {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }

        fn warmup<'life0, 'async_trait>(
            &'life0 self,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            zeroclaw_log::record!(
                INFO,
                zeroclaw_log::Event::new(module_path!(), zeroclaw_log::Action::Note),
                "eager-warmup future built"
            );
            Box::pin(std::future::ready(Ok(())))
        }
    }

    /// The owned dispatcher reaches the provider through the `Arc<T>` blanket
    /// impl, which builds the provider's future on first poll, inside the
    /// dispatcher's attribution span.
    #[tokio::test]
    async fn owned_dispatch_builds_provider_futures_inside_its_span() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let provider: Arc<dyn ModelProvider> = Arc::new(EagerWarmupFake);
        ProviderDispatch::new(provider).warmup().await.unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut alias = None;
        while alias.is_none() && std::time::Instant::now() < deadline {
            if let Ok(Ok(value)) =
                tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await
                && value.get("message").and_then(|v| v.as_str())
                    == Some("eager-warmup future built")
            {
                alias = Some(
                    value
                        .pointer("/zeroclaw/model_provider_alias")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                );
            }
        }
        zeroclaw_log::clear_broadcast_hook();
        assert_eq!(alias, Some(Some("eager-alias".to_string())));
    }
}

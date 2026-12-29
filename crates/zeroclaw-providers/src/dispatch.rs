//! `ProviderDispatch` — single source of truth for `attribution_span!`
//! on the [`ModelProvider`] surface.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use futures_util::FutureExt as _;
use futures_util::stream::{self, StreamExt as _};
use zeroclaw_api::model_provider::{
    ChatMessage, ChatRequest, ChatResponse, ModelInfo, ModelProvider, StreamEvent, StreamOptions,
    StreamResult,
};

pub(crate) mod accounting;
pub(crate) mod capture;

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

/// Scope provider-native effort selection to one logical provider call.
pub fn scope_profile_effort<F: Future>(enabled: bool, call: F) -> impl Future<Output = F::Output> {
    PROFILE_EFFORT_ENABLED.scope(enabled, call)
}

pub(crate) fn profile_effort_enabled() -> bool {
    PROFILE_EFFORT_ENABLED
        .try_with(|enabled| *enabled)
        .unwrap_or(false)
}

/// Classified HTTP failure with the same sanitized display text as `api_error`.
/// Only selected response metadata is retained; request/authentication headers
/// are outside this value.
#[derive(Debug, thiserror::Error)]
#[error("{provider_ref} API error ({status}): {detail}")]
pub struct ProviderHttpFailure {
    pub(crate) provider_ref: String,
    // Keep the original typed status so Display also preserves its reason text.
    pub(crate) status: reqwest::StatusCode,
    pub(crate) detail: String,
    // Observed from the response body before rendering/truncating `detail`.
    pub(crate) provider_error_code: Option<String>,
    pub(crate) request_id: Option<String>,
    pub(crate) retry_after: Option<String>,
}

impl ProviderHttpFailure {
    /// Capture selected response facts before a caller consumes the body.
    /// Adapters fill the public detail with their existing sanitizer/policy.
    pub(crate) fn from_response(provider_ref: &str, response: &reqwest::Response) -> Self {
        Self {
            provider_ref: provider_ref.into(),
            status: response.status(),
            detail: String::new(),
            provider_error_code: None,
            request_id: ["x-request-id", "request-id", "x-goog-request-id"]
                .into_iter()
                .find_map(|key| {
                    response
                        .headers()
                        .get(key)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned)
                }),
            retry_after: response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        }
    }

    /// Numeric status observed at the HTTP response boundary.
    #[must_use]
    pub fn status(&self) -> u16 {
        self.status.as_u16()
    }

    /// Selected provider request ID, when the response supplied one.
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    /// Original `Retry-After` value, without imposing a retry policy.
    #[must_use]
    pub fn retry_after(&self) -> Option<&str> {
        self.retry_after.as_deref()
    }
}

/// Extract a supplied protocol code from its body, never from display prose.
pub(crate) fn http_error_code(body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    body.pointer("/error/code")
        .or_else(|| body.pointer("/error/type"))
        .or_else(|| body.get("code"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// A classified service rejection inside a successful protocol envelope.
/// Codes and details are projections of this one observed body.
#[derive(Debug)]
pub(crate) struct ProviderProtocolFailure {
    pub(crate) body: serde_json::Value,
}

impl ProviderProtocolFailure {
    pub(crate) fn new(body: serde_json::Value) -> Self {
        Self { body }
    }

    pub(crate) fn error(&self) -> &serde_json::Value {
        self.body
            .pointer("/response/error")
            .or_else(|| self.body.get("error"))
            .unwrap_or(&self.body)
    }

    pub(crate) fn code(&self) -> Option<String> {
        let error = self.error();
        error
            .get("code")
            .filter(|value| !value.is_null())
            .or_else(|| {
                // An envelope's type is not a provider rejection code.
                if std::ptr::eq(error, &self.body) {
                    None
                } else {
                    error.get("type").filter(|value| !value.is_null())
                }
            })
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string())
            })
    }
}

impl std::fmt::Display for ProviderProtocolFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = self
            .error()
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| self.error().to_string());
        let display = match self.code() {
            Some(code) => format!("{code}: {message}"),
            None => message,
        };
        formatter.write_str(&crate::sanitize_api_error(&display))
    }
}

impl std::error::Error for ProviderProtocolFailure {}

/// Preserve the failure phase without retaining an unclassified panic payload.
#[derive(Debug, thiserror::Error)]
#[error("provider_adapter_panicked")]
pub(crate) struct ProviderAdapterPanic;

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

/// Derived completeness of all physical leaves in one call report.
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

/// One actual physical provider leaf, in first-poll order.
#[derive(Debug, Clone)]
pub struct AccountedAttempt {
    provider_ref: String,
    model: String,
    outcome: AttemptUsageOutcome,
}

impl AccountedAttempt {
    pub(crate) fn new(provider_ref: String, model: String, outcome: AttemptUsageOutcome) -> Self {
        Self {
            provider_ref,
            model,
            outcome,
        }
    }

    #[must_use]
    pub fn provider_ref(&self) -> &str {
        &self.provider_ref
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub fn outcome(&self) -> &AttemptUsageOutcome {
        &self.outcome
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
    usage: crate::traits::TokenUsage,
}

impl RejectedAttempt {
    pub(crate) fn new(
        provider_ref: String,
        model: String,
        usage: crate::traits::TokenUsage,
    ) -> Self {
        Self {
            provider_ref,
            model,
            usage,
        }
    }

    #[must_use]
    /// Configured provider reference used for rejected-cost attribution.
    pub fn provider_ref(&self) -> &str {
        &self.provider_ref
    }

    #[must_use]
    /// Served model used for rejected-cost attribution.
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    /// Final cumulative usage snapshot for this one physical attempt.
    pub fn usage(&self) -> &crate::traits::TokenUsage {
        &self.usage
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

/// Immutable actual route of a transport-successful Reliable completion.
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
    /// Served model that produced the accepted candidate.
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
                    usage.clone(),
                )),
                _ => None,
            })
            .collect();
        self.attempts = attempts;
        self
    }

    /// Actual physical provider leaves, in first-poll order.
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
    /// Rejected attempts, in dispatch order, for cost-only accounting.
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

/// A successful response plus billed usage from Reliable attempts that were
/// rejected before that response was accepted.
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

    /// Drain native incomplete attempts when the caller abandons the stream
    /// before its terminal event can be handed back to the kernel.
    #[must_use]
    pub fn take_abandoned_anthropic_incomplete(&self) -> Vec<AccountedAttempt> {
        self.collector.close_native_incomplete()
    }

    /// Bind a pre-output native limit recovery to the exact selected attempt.
    pub fn prepare_anthropic_incomplete_recovery(
        &self,
        error: &zeroclaw_api::model_provider::AnthropicIncompleteError,
    ) -> bool {
        self.collector.prepare_cap(error)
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
    /// validation. It preserves the physical leaf and changes only its usage
    /// completeness to an interrupted lower bound.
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
pub struct ProviderDispatch {
    inner: Arc<dyn ModelProvider>,
}

pub struct ProviderDispatchRef<'a> {
    inner: &'a dyn ModelProvider,
}

fn provider_reference(provider: &dyn ModelProvider) -> String {
    provider.dispatch_reference().to_string()
}

/// Short-lived identity used by capability-route recovery for one logical call.
fn receiver_identity(provider: &dyn ModelProvider) -> usize {
    std::ptr::from_ref(provider).cast::<()>() as usize
}

fn capture_messages(system_prompt: Option<&str>, message: &str) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    if let Some(system) = system_prompt {
        messages.push(ChatMessage::system(system));
    }
    messages.push(ChatMessage::user(message));
    messages
}

async fn accounted_chat_call<'a, F>(
    provider: &'a dyn ModelProvider,
    model: &'a str,
    structured: bool,
    intent: zeroclaw_api::session_events::capture::ProviderDispatchIntent,
    future: F,
) -> anyhow::Result<ChatResponse>
where
    F: Future<Output = anyhow::Result<ChatResponse>> + 'a,
{
    let nested_capture = capture::adapter_capture_active();
    let mut recorder = if nested_capture {
        None
    } else {
        capture::Recorder::begin(provider, intent)
            .await
            .map_err(capture::stop)?
    };
    let provider_ref = provider_reference(provider);
    let receiver = receiver_identity(provider);
    let requested = model;
    let model = model.to_string();
    let mut future = Box::pin(future);
    let mut attempt = accounting::AttemptState::unstarted(provider_ref, model);
    let mut recovery = None;
    let mut started = false;
    let result = futures_util::future::poll_fn(move |cx| {
        if structured && !started {
            started = true;
            match accounting::cap_recovery_for_chat(receiver, requested) {
                Ok(position) => recovery = position,
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
        if structured {
            attempt.start_structured(receiver);
        } else {
            attempt.start();
        }
        let mut poll = || {
            if structured {
                accounting::poll_cap_chat(recovery.as_ref(), || Pin::as_mut(&mut future).poll(cx))
            } else {
                Pin::as_mut(&mut future).poll(cx)
            }
        };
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
    });
    let result = if nested_capture {
        match std::panic::AssertUnwindSafe(result).catch_unwind().await {
            Ok(result) => result,
            Err(_) => Err(anyhow::Error::new(ProviderAdapterPanic)),
        }
    } else {
        capture::scope_adapter_capture(&mut recorder, async {
            match std::panic::AssertUnwindSafe(result).catch_unwind().await {
                Ok(result) => result,
                Err(_) => Err(anyhow::Error::new(ProviderAdapterPanic)),
            }
        })
        .await
    };
    let mut capture_unknown = false;
    if let Some(recorder) = &mut recorder {
        match &result {
            Ok(response) => {
                if let Err(error) = recorder.response(response).await {
                    if error.to_string().starts_with("session_capture_") {
                        recorder.error(&error).await.map_err(capture::stop)?;
                    }
                    return Err(capture::stop(error));
                }
            }
            Err(error) => {
                if !recorder.error(error).await.map_err(capture::stop)? {
                    capture_unknown = true;
                }
            }
        }
    }
    if capture_unknown {
        return result.map_err(capture::stop);
    }
    result
}

fn finish_provider_error(lease: &accounting::AttemptLease, error: &anyhow::Error) {
    if let Some(incomplete) = crate::anthropic_incomplete_from_error(error) {
        lease.record_native_incomplete(incomplete.output_limit_usage().cloned());
    } else {
        lease.finish_error_with_usage(crate::reliable::terminal_error_usage(error));
    }
}

async fn accounted_string_call<'a, F>(
    provider: &'a dyn ModelProvider,
    model: &'a str,
    intent: zeroclaw_api::session_events::capture::ProviderDispatchIntent,
    future: F,
) -> anyhow::Result<String>
where
    F: Future<Output = anyhow::Result<String>> + 'a,
{
    let nested_capture = capture::adapter_capture_active();
    let mut recorder = if nested_capture {
        None
    } else {
        capture::Recorder::begin(provider, intent)
            .await
            .map_err(capture::stop)?
    };
    let provider_ref = provider_reference(provider);
    let model = model.to_string();
    let mut future = Box::pin(future);
    let mut attempt = accounting::AttemptState::unstarted(provider_ref, model);
    let result = futures_util::future::poll_fn(move |cx| {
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
    });
    let result = if nested_capture {
        match std::panic::AssertUnwindSafe(result).catch_unwind().await {
            Ok(result) => result,
            Err(_) => Err(anyhow::Error::new(ProviderAdapterPanic)),
        }
    } else {
        capture::scope_adapter_capture(&mut recorder, async {
            match std::panic::AssertUnwindSafe(result).catch_unwind().await {
                Ok(result) => result,
                Err(_) => Err(anyhow::Error::new(ProviderAdapterPanic)),
            }
        })
        .await
    };
    let mut capture_unknown = false;
    if let Some(recorder) = &mut recorder {
        match &result {
            Ok(response) => recorder
                .text_response(response)
                .await
                .map_err(capture::stop)?,
            Err(error) => {
                if !recorder.error(error).await.map_err(capture::stop)? {
                    capture_unknown = true;
                }
            }
        }
    }
    if capture_unknown {
        return result.map_err(capture::stop);
    }
    result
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
        let mut intent = capture::intent(
            &*self.inner,
            model,
            request.messages,
            request.tools.map(serde_json::to_value).transpose()?,
            temperature,
            request.thinking,
        );
        intent.tool_round_policy = policy;
        let messages =
            crate::message_time::project(request.messages, self.inner.is_dispatch_composite());
        let request = ChatRequest {
            messages: &messages,
            ..request
        };
        accounted_chat_call(&*self.inner, model, true, intent, async move {
            zeroclaw_log::scope!(
                model: model,
                => self.inner.chat_with_tool_round_policy(request, model, temperature, policy)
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
        let span = zeroclaw_log::attribution_span!(self.inner.as_ref());
        accounted_chat_call(
            &*self.inner,
            model,
            true,
            capture::intent(
                &*self.inner,
                model,
                request.messages,
                request.tools.map(serde_json::to_value).transpose()?,
                temperature,
                request.thinking,
            ),
            async move {
                let result = zeroclaw_log::scope!(
                    model: model,
                    => self.inner.chat_with_attempt_budget(request, model, temperature, policy, budget)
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
            },
        )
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
        let attribution = zeroclaw_log::attribution_span!(&*self.inner);
        // Enter attribution synchronously so model_scope uses it as parent.
        // Keep adapter preparation and stream polling inside model_scope.
        // Shared parser tasks start on first poll and inherit this attribution.
        let _attribution_enter = attribution.enter();
        let model_scope = zeroclaw_log::info_span!(
            target: "zeroclaw_log_internal_scope",
            "zeroclaw_scope",
            model = %model,
        );
        let provider_ref = provider_reference(&*self.inner);
        let receiver = receiver_identity(&*self.inner);
        let model_name = model.to_string();
        let mut intent = capture::intent(
            &*self.inner,
            model,
            request.messages,
            request.tools.map(|tools| serde_json::json!(tools)),
            temperature,
            request.thinking,
        );
        intent.tool_round_policy = policy;
        let projected =
            crate::message_time::project(request.messages, self.inner.is_dispatch_composite());
        let inner_stream = {
            let _model_enter = model_scope.enter();
            capture::stream_events(
                self.inner.stream_chat_with_tool_round_policy(
                    ChatRequest {
                        messages: &projected,
                        ..request
                    },
                    model,
                    temperature,
                    options,
                    policy,
                ),
                &*self.inner,
                intent,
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
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let messages = capture_messages(system_prompt, message);
            return capture::project_chunks(
                self.stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                    options,
                ),
                options.count_tokens,
            );
        }
        let provider_ref = provider_reference(&*self.inner);
        let model_name = model.to_string();
        let mut inner_stream = capture::stream_chunks(
            self.inner
                .stream_chat_with_system(system_prompt, message, model, temperature, options),
            &*self.inner,
            capture::intent(
                &*self.inner,
                model,
                &capture_messages(system_prompt, message),
                None,
                temperature,
                None,
            ),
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
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            return capture::project_chunks(
                self.stream_chat(
                    ChatRequest {
                        messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                    options,
                ),
                options.count_tokens,
            );
        }
        let provider_ref = provider_reference(&*self.inner);
        let model_name = model.to_string();
        let projected = crate::message_time::project(messages, self.inner.is_dispatch_composite());
        let mut inner_stream = capture::stream_chunks(
            self.inner
                .stream_chat_with_history(&projected, model, temperature, options),
            &*self.inner,
            capture::intent(&*self.inner, model, messages, None, temperature, None),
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

    pub async fn simple_chat(
        &self,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        // Native history must freeze the structured semantic response before
        // this legacy string projection discards reasoning/media/tool blocks.
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let messages = [ChatMessage::user(message)];
            let response = self
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                )
                .await?;
            return Ok(response.text.unwrap_or_default());
        }
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_string_call(
            &*self.inner,
            model,
            capture::intent(
                &*self.inner,
                model,
                &[ChatMessage::user(message)],
                None,
                temperature,
                None,
            ),
            async move {
                zeroclaw_log::scope!(
                    model: model,
                    => (*self.inner).simple_chat(message, model, temperature)
                )
                .await
            },
        )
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
        // Native history must freeze the structured semantic response before
        // this legacy string projection discards reasoning/media/tool blocks.
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let messages = capture_messages(system_prompt, message);
            let response = self
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                )
                .await?;
            return Ok(response.text.unwrap_or_default());
        }
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_string_call(
            &*self.inner,
            model,
            capture::intent(
                &*self.inner,
                model,
                &capture_messages(system_prompt, message),
                None,
                temperature,
                None,
            ),
            async move {
                zeroclaw_log::scope!(
                    model: model,
                    => self.inner.chat_with_system(system_prompt, message, model, temperature)
                )
                .await
            },
        )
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
        // Native history must freeze the structured semantic response before
        // this legacy string projection discards reasoning/media/tool blocks.
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let response = self
                .chat(
                    ChatRequest {
                        messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                )
                .await?;
            return Ok(response.text.unwrap_or_default());
        }
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        accounted_string_call(
            &*self.inner,
            model,
            capture::intent(&*self.inner, model, messages, None, temperature, None),
            async move {
                let projected =
                    crate::message_time::project(messages, self.inner.is_dispatch_composite());
                zeroclaw_log::scope!(
                    model: model,
                    => self.inner.chat_with_history(&projected, model, temperature)
                )
                .await
            },
        )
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
        accounted_chat_call(
            &*self.inner,
            model,
            false,
            capture::intent(
                &*self.inner,
                model,
                messages,
                Some(serde_json::to_value(tools)?),
                temperature,
                None,
            ),
            async move {
                let projected =
                    crate::message_time::project(messages, self.inner.is_dispatch_composite());
                zeroclaw_log::scope!(
                    model: model,
                    => self.inner.chat_with_tools(&projected, tools, model, temperature)
                )
                .await
            },
        )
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

    pub async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        (*self.inner).list_models().instrument(span).await
    }

    /// Wrap the inner provider's `list_models_with_pricing`. Same
    /// `&*self.inner` rationale as `list_models`.
    pub async fn list_models_with_pricing(&self) -> anyhow::Result<Vec<ModelInfo>> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        (*self.inner)
            .list_models_with_pricing()
            .instrument(span)
            .await
    }

    /// Wrap the inner provider's `warmup`. No `model` parameter, so
    /// attribution only.
    pub async fn warmup(&self) -> anyhow::Result<()> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(&*self.inner);
        self.inner.warmup().instrument(span).await
    }
}

impl<'a> ProviderDispatchRef<'a> {
    /// Open `attribution_span!(self.inner)` + `scope!(model: model)`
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
        let span = zeroclaw_log::attribution_span!(self.inner);
        let mut intent = capture::intent(
            self.inner,
            model,
            request.messages,
            request.tools.map(serde_json::to_value).transpose()?,
            temperature,
            request.thinking,
        );
        intent.tool_round_policy = policy;
        let messages =
            crate::message_time::project(request.messages, self.inner.is_dispatch_composite());
        let request = ChatRequest {
            messages: &messages,
            ..request
        };
        accounted_chat_call(self.inner, model, true, intent, async move {
            zeroclaw_log::scope!(
                model: model,
                => self.inner.chat_with_tool_round_policy(request, model, temperature, policy)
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
        let span = zeroclaw_log::attribution_span!(self.inner);
        let mut intent = capture::intent(
            self.inner,
            model,
            request.messages,
            request.tools.map(serde_json::to_value).transpose()?,
            temperature,
            request.thinking,
        );
        intent.tool_round_policy = policy;
        accounted_chat_call(self.inner, model, true, intent, async move {
            let result = zeroclaw_log::scope!(
                model: model,
                => self.inner.chat_with_attempt_budget(request, model, temperature, policy, budget)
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
        let attribution = zeroclaw_log::attribution_span!(self.inner);
        let _attribution_enter = attribution.enter();
        let model_scope = zeroclaw_log::info_span!(
            target: "zeroclaw_log_internal_scope",
            "zeroclaw_scope",
            model = %model,
        );
        let provider_ref = provider_reference(self.inner);
        let receiver = receiver_identity(self.inner);
        let model_name = model.to_string();
        let mut intent = capture::intent(
            self.inner,
            model,
            request.messages,
            request.tools.map(|tools| serde_json::json!(tools)),
            temperature,
            request.thinking,
        );
        intent.tool_round_policy = policy;
        let projected =
            crate::message_time::project(request.messages, self.inner.is_dispatch_composite());
        let inner_stream = {
            let _model_enter = model_scope.enter();
            capture::stream_events(
                self.inner.stream_chat_with_tool_round_policy(
                    ChatRequest {
                        messages: &projected,
                        ..request
                    },
                    model,
                    temperature,
                    options,
                    policy,
                ),
                self.inner,
                intent,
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

    pub fn stream_chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<crate::traits::StreamChunk>> {
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let messages = capture_messages(system_prompt, message);
            return capture::project_chunks(
                self.stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                    options,
                ),
                options.count_tokens,
            );
        }
        let provider_ref = provider_reference(self.inner);
        let model_name = model.to_string();
        let mut inner_stream = capture::stream_chunks(
            self.inner
                .stream_chat_with_system(system_prompt, message, model, temperature, options),
            self.inner,
            capture::intent(
                self.inner,
                model,
                &capture_messages(system_prompt, message),
                None,
                temperature,
                None,
            ),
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
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            return capture::project_chunks(
                self.stream_chat(
                    ChatRequest {
                        messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                    options,
                ),
                options.count_tokens,
            );
        }
        let provider_ref = provider_reference(self.inner);
        let model_name = model.to_string();
        let projected = crate::message_time::project(messages, self.inner.is_dispatch_composite());
        let mut inner_stream = capture::stream_chunks(
            self.inner
                .stream_chat_with_history(&projected, model, temperature, options),
            self.inner,
            capture::intent(self.inner, model, messages, None, temperature, None),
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
        // Native history must freeze the structured semantic response before
        // this legacy string projection discards reasoning/media/tool blocks.
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let messages = [ChatMessage::user(message)];
            let response = self
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                )
                .await?;
            return Ok(response.text.unwrap_or_default());
        }
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(self.inner);
        accounted_string_call(
            self.inner,
            model,
            capture::intent(
                self.inner,
                model,
                &[ChatMessage::user(message)],
                None,
                temperature,
                None,
            ),
            async move {
                zeroclaw_log::scope!(
                    model: model,
                    => self.inner.simple_chat(message, model, temperature)
                )
                .await
            },
        )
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
        // Native history must freeze the structured semantic response before
        // this legacy string projection discards reasoning/media/tool blocks.
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let messages = capture_messages(system_prompt, message);
            let response = self
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                )
                .await?;
            return Ok(response.text.unwrap_or_default());
        }
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(self.inner);
        accounted_string_call(
            self.inner,
            model,
            capture::intent(
                self.inner,
                model,
                &capture_messages(system_prompt, message),
                None,
                temperature,
                None,
            ),
            async move {
                zeroclaw_log::scope!(
                    model: model,
                    => self.inner.chat_with_system(system_prompt, message, model, temperature)
                )
                .await
            },
        )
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
        // Native history must freeze the structured semantic response before
        // this legacy string projection discards reasoning/media/tool blocks.
        if zeroclaw_api::session_events::capture::current_provider_admission().is_some()
            && !self.inner.is_dispatch_composite()
        {
            let response = self
                .chat(
                    ChatRequest {
                        messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    model,
                    temperature,
                )
                .await?;
            return Ok(response.text.unwrap_or_default());
        }
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(self.inner);
        accounted_string_call(
            self.inner,
            model,
            capture::intent(self.inner, model, messages, None, temperature, None),
            async move {
                let projected =
                    crate::message_time::project(messages, self.inner.is_dispatch_composite());
                zeroclaw_log::scope!(
                    model: model,
                    => self.inner.chat_with_history(&projected, model, temperature)
                )
                .await
            },
        )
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
        let span = zeroclaw_log::attribution_span!(self.inner);
        accounted_chat_call(
            self.inner,
            model,
            false,
            capture::intent(
                self.inner,
                model,
                messages,
                Some(serde_json::to_value(tools)?),
                temperature,
                None,
            ),
            async move {
                let projected =
                    crate::message_time::project(messages, self.inner.is_dispatch_composite());
                zeroclaw_log::scope!(
                    model: model,
                    => self.inner.chat_with_tools(&projected, tools, model, temperature)
                )
                .await
            },
        )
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
        let span = zeroclaw_log::attribution_span!(self.inner);
        self.inner.list_models().instrument(span).await
    }

    /// Wrap the inner provider's `list_models_with_pricing`.
    pub async fn list_models_with_pricing(&self) -> anyhow::Result<Vec<ModelInfo>> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(self.inner);
        self.inner.list_models_with_pricing().instrument(span).await
    }

    /// Wrap the inner provider's `warmup`. No `model` parameter, so
    /// attribution only.
    pub async fn warmup(&self) -> anyhow::Result<()> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(self.inner);
        self.inner.warmup().instrument(span).await
    }

    #[must_use]
    pub fn inner(&self) -> &'a dyn ModelProvider {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn protocol_failure_display_uses_existing_error_sanitizer_without_changing_content() {
        let body = serde_json::json!({"error":{
            "code":"invalid_api_key", "message":"rejected sk-fixture-secret-1234567890",
            "future":{"original":true}
        }});
        let failure = super::ProviderProtocolFailure::new(body.clone());
        let display = failure.to_string();
        assert_eq!(
            display,
            crate::sanitize_api_error("invalid_api_key: rejected sk-fixture-secret-1234567890")
        );
        assert!(!display.contains("sk-fixture-secret-1234567890"));
        assert_eq!(failure.body, body);
    }

    #[test]
    fn protocol_failure_codes_come_from_the_error_not_the_envelope_type() {
        let failure = super::ProviderProtocolFailure::new(serde_json::json!({
            "type": "response.failed",
            "response": {"error": {"code": null, "type": "context_length_exceeded", "message": "large"}},
        }));
        assert_eq!(failure.code().as_deref(), Some("context_length_exceeded"));
        let envelope = super::ProviderProtocolFailure::new(serde_json::json!({
            "type": "response.failed", "message": "unclassified envelope",
        }));
        assert!(envelope.code().is_none());
    }

    use super::*;
    use futures_util::StreamExt;
    use std::sync::Arc;
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::{
        ChatRequest, ChatResponse, ModelProvider, StreamChunk, StreamEvent, StreamOptions,
        StreamResult, ToolRoundPolicy,
    };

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
                output_blocks: Vec::new(),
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
                output_blocks: Vec::new(),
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
                            thinking: None,
                            thinking_level: None,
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
                        thinking: None,
                        thinking_level: None,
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
            thinking: None,
            thinking_level: None,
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
                        thinking: None,
                        thinking_level: None,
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
                        thinking: None,
                    thinking_level: None,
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
            thinking: None,
            thinking_level: None,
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
        TypedEvidence,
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
        fn dispatch_reference(&self) -> &str {
            if matches!(self.mode, AccountingStreamMode::TypedEvidence) {
                "configured.physical"
            } else {
                self.alias()
            }
        }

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
                AccountingStreamMode::TypedEvidence => {
                    use crate::traits::{ProviderContentPosition, ProviderOutputBlock};
                    stream::iter(vec![
                        Ok(StreamEvent::ContentPosition(ProviderContentPosition {
                            output_index: 7,
                            content_index: Some(2),
                        })),
                        Ok(StreamEvent::OutputBlock(ProviderOutputBlock::Reasoning {
                            representation: "signed_thinking".into(),
                            bytes: vec![0, 255, 13, 10],
                            replay_requirement: "provider_defined".into(),
                        })),
                        Ok(StreamEvent::OutputBlock(ProviderOutputBlock::Other {
                            type_name: "vendor.future".into(),
                            content: serde_json::json!({"alpha": [0, 1]}),
                        })),
                        Ok(StreamEvent::ProtocolMetadata(
                            serde_json::json!({"request_id": "request-1"}),
                        )),
                        Ok(StreamEvent::PreExecutedToolCall {
                            provider_call_id: Some("call-1".into()),
                            name: "shell".into(),
                            args: "{}".into(),
                        }),
                        Ok(StreamEvent::PreExecutedToolResult {
                            provider_call_id: Some("call-1".into()),
                            name: "shell".into(),
                            output: "ok".into(),
                        }),
                        Ok(StreamEvent::Final),
                    ])
                    .boxed()
                }
            }
        }
    }

    #[tokio::test]
    async fn direct_stream_preserves_typed_evidence_order_and_provider_call_identity() {
        use crate::traits::ProviderOutputBlock;

        let scope = AccountedChatScope::new();
        let provider = AccountingStreamFake {
            mode: AccountingStreamMode::TypedEvidence,
        };
        let messages = [ChatMessage::user("hello")];
        let events = scope
            .scope(async {
                ProviderDispatch::from_ref(&provider)
                    .stream_chat(
                        ChatRequest::new(&messages),
                        "served-model",
                        None,
                        StreamOptions::new(true),
                    )
                    .collect::<Vec<_>>()
                    .await
            })
            .await;
        let [
            Ok(StreamEvent::ContentPosition(position)),
            Ok(StreamEvent::OutputBlock(ProviderOutputBlock::Reasoning { bytes, .. })),
            Ok(StreamEvent::OutputBlock(ProviderOutputBlock::Other { type_name, content })),
            Ok(StreamEvent::ProtocolMetadata(metadata)),
            Ok(StreamEvent::PreExecutedToolCall {
                provider_call_id: call_id,
                ..
            }),
            Ok(StreamEvent::PreExecutedToolResult {
                provider_call_id: result_id,
                ..
            }),
            Ok(StreamEvent::Final),
        ] = events.as_slice()
        else {
            panic!("dispatch changed typed stream order or content: {events:?}");
        };
        assert_eq!(
            (position.output_index, position.content_index),
            (7, Some(2))
        );
        assert_eq!(bytes, &[0, 255, 13, 10]);
        assert_eq!(type_name, "vendor.future");
        assert_eq!(content, &serde_json::json!({"alpha": [0, 1]}));
        assert_eq!(metadata["request_id"], "request-1");
        assert_eq!(call_id.as_deref(), Some("call-1"));
        assert_eq!(result_id, call_id);
        let report = scope.take();
        assert!(report.accepted_route().is_some());
        assert_eq!(report.attempts()[0].provider_ref(), "configured.physical");
        assert_eq!(provider.alias(), "configured.stream");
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
                            thinking: None,
                            thinking_level: None,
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
                        thinking: None,
                        thinking_level: None,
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
            thinking: None,
            thinking_level: None,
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
            thinking: None,
            thinking_level: None,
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
}

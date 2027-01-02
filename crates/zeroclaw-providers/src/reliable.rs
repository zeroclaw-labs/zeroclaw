use super::AnthropicRefusalError;
use super::ModelProvider;
use super::dispatch::accounting::{
    CapBranchResult, CapCursor, CapRecovery, CapRouteMismatch, CapRouteOwner, CapRouteStep,
    cap_recovery_branch, cap_recovery_current, cap_route_stream, mark_cap_walk,
};
use super::dispatch::{
    AcceptedRoute, AccountedCallReport, ProviderDispatch, current_dispatch_billable_usage,
    mark_current_dispatch_composite, stream_as_dispatch_composite,
    stream_with_exact_dispatch_route, with_exact_dispatch_route,
};
use super::safeguard_notice::{
    SafeguardFallbackKind, SafeguardFallbackNotice, commit_safeguard_fallback,
    take_last_safeguard_fallback,
};
use super::traits::{
    ChatMessage, ChatRequest, ChatResponse, StreamChunk, StreamError, StreamEvent, StreamOptions,
    StreamResult, TokenUsage,
};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use parking_lot::Mutex as ParkingMutex;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
#[cfg(test)]
use zeroclaw_api::model_provider::AnthropicIncompleteError;
use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, tag, turn_stop};

/// Info about a model_provider fallback that occurred during a request.
#[derive(Debug, Clone)]
pub struct ProviderFallbackInfo {
    /// ModelProvider family that was originally requested.
    pub requested_provider: String,
    /// Model that was originally requested.
    pub requested_model: String,
    /// ModelProvider family that actually served the request.
    pub actual_provider: String,
    /// Model that actually served the request.
    pub actual_model: String,
}

/// Fallback metadata for a caller that needs exact configured-candidate
/// provenance in addition to the stable provider-family display fields.
#[derive(Debug, Clone)]
pub struct ProviderFallbackAttribution {
    /// Stable provider/model record for channel and direct-agent notices.
    pub fallback: ProviderFallbackInfo,
    /// Exact configured candidate that was requested before fallback.
    pub requested_candidate: String,
    /// Exact configured candidate that served the recovered request.
    pub actual_candidate: String,
}

tokio::task_local! {
    static PROVIDER_FALLBACK: RefCell<Option<ProviderFallbackAttribution>>;
}

tokio::task_local! {
    static PROVIDER_CONTEXT_TRUNCATED: RefCell<bool>;
}

tokio::task_local! {
    static RELIABLE_CALL_ACCOUNTING: Arc<ParkingMutex<ReliableCallAccounting>>;
}

tokio::task_local! {
    static STREAM_REFUSAL_RECOVERY: RefCell<Option<AnthropicRefusalError>>;
}

tokio::task_local! {
    static PROVIDER_ATTEMPT_ALLOWLIST: Option<Arc<HashSet<String>>>;
}

/// Restrict physical provider attempts for one automatically routed turn.
/// `None` preserves the existing unrestricted reliability behavior.
pub async fn scope_provider_attempt_allowlist<F: std::future::Future>(
    allowed: Option<Arc<HashSet<String>>>,
    future: F,
) -> F::Output {
    PROVIDER_ATTEMPT_ALLOWLIST.scope(allowed, future).await
}

/// Return whether a physical provider reference is eligible in the current
/// turn. Direct side routes (for example the configured vision provider) use
/// this before dispatch so they cannot bypass Reliable's candidate filter.
pub fn provider_ref_allowed_for_turn(provider_ref: &str) -> bool {
    PROVIDER_ATTEMPT_ALLOWLIST
        .try_with(|allowed| {
            allowed
                .as_ref()
                .is_none_or(|candidates| candidates.contains(provider_ref))
        })
        .unwrap_or(true)
}

/// Seed a non-streaming recovery with the refusal that ended a pre-output
/// stream. Reliable consumes it to skip the exact already-billed candidate;
/// a direct Anthropic provider consumes it to return the same refusal without
/// replaying the HTTP request.
pub(crate) async fn scope_stream_refusal_recovery<F: std::future::Future>(
    refusal: AnthropicRefusalError,
    future: F,
) -> F::Output {
    STREAM_REFUSAL_RECOVERY
        .scope(RefCell::new(Some(refusal)), future)
        .await
}

pub(crate) fn take_stream_refusal_recovery() -> Option<AnthropicRefusalError> {
    STREAM_REFUSAL_RECOVERY
        .try_with(|cell| cell.borrow_mut().take())
        .ok()
        .flatten()
}

#[derive(Debug)]
struct RecoveryOwner;

/// Coordinates are meaningful only within the Reliable instance that selected
/// them. Holding its token also prevents identity reuse during this call.
#[derive(Debug, Clone)]
struct ReliableEntryId {
    owner: Arc<RecoveryOwner>,
    model_slot: usize,
    entry_index: usize,
}

/// Explicit outcome of the retry policy for one entry. Returned by the pure
/// [`ReliableModelProvider::stream_recovery_decision`]; callers must not infer
/// precedence from branch order — read the `match` arms instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryDecision {
    /// Attempt the entry with the given retry budget.
    Admit(u32),
    /// Skip the entry entirely (avoids replaying a failed stream entry).
    Skip,
}

/// Call-scoped outcome retained independently of the provider result.
///
/// In particular, callers must extract it before propagating an error: a
/// rejected attempt can have been billed even when Reliable eventually fails.
#[derive(Debug, Default)]
pub(crate) struct ReliableCallAccounting {
    accepted_route: Option<AcceptedRoute>,
    stream_resume_after: Vec<ReliableEntryId>,
    stream_failed_cooldown_key: Option<String>,
    stream_failed_candidate: Option<String>,
    stream_recovery_non_retryable: bool,
    /// Typed-terminal profile keys shared by every layer of this call's cap
    /// walk. Ordinary recovery never reads or updates this set.
    cap_walk_terminal_keys: HashSet<String>,
    stream_recovery_terminal_cause: Option<crate::traits::SharedProviderError>,
    stream_recovery_semantic_empty: bool,
    stream_recovery_semantic_empty_permission: bool,
    stream_recovery_image_replacement_permission: bool,
    stream_recovery_failure: Option<ProviderErrorDiagnostic>,
    /// True iff the recorded stream failure carries a transport-reported
    /// connect failure: some error in the chain downcasts to
    /// `StreamError::ConnectFailed`, which only a send site emits. This
    /// grant matches the non-streaming retry loop, which already retries
    /// connect failures on the same entry; the redirect limit on that
    /// variant applies equally to both paths. Provider error text never
    /// sets this.
    stream_recovery_connect_failed: bool,
}

impl ReliableCallAccounting {
    /// Transfer the selected stream's provisional physical attempt to the
    /// runtime semantic classifier. It becomes a rejected report only when
    /// that classifier rejects the completed stream response.
    #[doc(hidden)]
    fn into_report(mut self) -> AccountedCallReport {
        AccountedCallReport::new(self.accepted_route.take())
    }
}

/// An opaque per-call accounting scope for the landed dispatch seam.
///
/// The runtime retains this handle across cancellation so a dropped provider
/// future cannot erase reports from attempts that had already completed.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReliableCallAccountingScope {
    accounting: Arc<ParkingMutex<ReliableCallAccounting>>,
}

impl ReliableCallAccountingScope {
    pub(crate) async fn scope<F: std::future::Future>(&self, future: F) -> F::Output {
        RELIABLE_CALL_ACCOUNTING
            .scope(self.accounting.clone(), future)
            .await
    }

    pub(crate) fn take(&self) -> AccountedCallReport {
        std::mem::take(&mut *self.accounting.lock()).into_report()
    }

    pub(crate) fn blocks_direct_stream_recovery(&self) -> bool {
        let accounting = self.accounting.lock();
        accounting.stream_recovery_non_retryable && accounting.stream_failed_cooldown_key.is_none()
    }

    pub(crate) fn direct_stream_profile_rejection(
        &self,
        error: &anyhow::Error,
    ) -> Option<ReliableProviderTerminalFailure> {
        // Reliable registers the selected entry on first poll and can recover
        // through a different profile. A direct stream has no such ladder.
        let has_recovery_owner = self.accounting.lock().stream_failed_cooldown_key.is_some();
        if has_recovery_owner || !is_exact_profile_rejection(error) {
            return None;
        }
        Some(ReliableProviderTerminalFailure::from_error(error))
    }
}

#[cfg(test)]
async fn scope_reliable_call_accounting<F: std::future::Future>(
    future: F,
) -> (F::Output, AccountedCallReport) {
    let scope = ReliableCallAccountingScope::default();
    let output = scope.scope(future).await;
    (output, scope.take())
}

fn accounted_rejected_attempt_usage() -> Option<TokenUsage> {
    current_dispatch_billable_usage()
}

/// Preserve Reliable's exact-entry recovery policy, but only once the selected
/// stream has actually been polled.  Billing ownership belongs to dispatch;
/// this is continuation state, not an attempt record.
fn activate_stream_recovery_after_first_poll(
    owner: Arc<RecoveryOwner>,
    model_slot: usize,
    entry_index: usize,
    cooldown_key: String,
    candidate: String,
) {
    let _ = RELIABLE_CALL_ACCOUNTING.try_with(|accounting| {
        let mut accounting = accounting.lock();
        accounting.stream_failed_cooldown_key = Some(cooldown_key);
        accounting.stream_failed_candidate = Some(candidate);
        let selection = ReliableEntryId {
            owner,
            model_slot,
            entry_index,
        };
        if let Some(previous) = accounting
            .stream_resume_after
            .iter_mut()
            .find(|previous| Arc::ptr_eq(&previous.owner, &selection.owner))
        {
            *previous = selection;
        } else {
            accounting.stream_resume_after.push(selection);
        }
    });
}

fn stream_with_recovery_identity<T>(
    stream: stream::BoxStream<'static, StreamResult<T>>,
    owner: Arc<RecoveryOwner>,
    model_slot: usize,
    entry_index: usize,
    cooldown_key: String,
    candidate: String,
) -> stream::BoxStream<'static, StreamResult<T>>
where
    T: Send + 'static,
{
    let mut stream = stream;
    let mut identity = Some((owner, cooldown_key, candidate));
    stream::poll_fn(move |cx| {
        if let Some((owner, cooldown_key, candidate)) = identity.take() {
            activate_stream_recovery_after_first_poll(
                owner,
                model_slot,
                entry_index,
                cooldown_key,
                candidate,
            );
        }
        stream.as_mut().poll_next(cx)
    })
    .boxed()
}

/// A later direct/primary recovery supersedes a stream's provisional fallback
/// candidate. Presentation still waits for runtime semantic acceptance.
pub(crate) fn clear_provisional_provider_route() {
    let _ = RELIABLE_CALL_ACCOUNTING.try_with(|accounting| accounting.lock().accepted_route = None);
}

fn record_accepted_attempt(
    entry: &ReliableModelProviderEntry,
    model: &str,
    fallback: Option<ProviderFallbackAttribution>,
) {
    let route = AcceptedRoute::new(
        entry.cooldown_key.clone(),
        entry.served_model(model).to_string(),
        fallback,
    );
    let _ = RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| accounting.lock().accepted_route = Some(route));
}

fn record_cap_accepted(
    actual: CapBranchResult,
    origin: Option<&CapCursor>,
    requested_provider: &str,
    requested_model: &str,
    diverged: bool,
) {
    let _ = RELIABLE_CALL_ACCOUNTING.try_with(|accounting| {
        let mut accounting = accounting.lock();
        if actual.delegated
            && accounting.accepted_route.as_ref().is_some_and(|route| {
                route.provider_ref() == actual.provider
                    && route.model() == actual.model
                    && route.fallback().is_some()
            })
        {
            return;
        }
        let first = origin.map_or(requested_provider, |cursor| cursor.origin().0);
        let fallback = diverged.then(|| ProviderFallbackAttribution {
            fallback: ProviderFallbackInfo {
                requested_provider: first.to_owned(),
                requested_model: requested_model.to_owned(),
                actual_provider: actual.provider.clone(),
                actual_model: actual.model.clone(),
            },
            requested_candidate: first.to_owned(),
            actual_candidate: actual.provider.clone(),
        });
        accounting.accepted_route =
            Some(AcceptedRoute::new(actual.provider, actual.model, fallback));
    });
}

fn has_reliable_call_accounting() -> bool {
    RELIABLE_CALL_ACCOUNTING.try_with(|_| ()).is_ok()
}

pub(crate) fn mark_stream_recovery_semantic_empty() {
    let _ = RELIABLE_CALL_ACCOUNTING.try_with(|accounting| {
        let mut accounting = accounting.lock();
        accounting.stream_recovery_semantic_empty = true;
        accounting.stream_recovery_semantic_empty_permission = true;
    });
}

/// Permit one non-streaming call to the exact entry whose image-bearing stream
/// ended in HTTP 400. Runtime grants this only after constructing a provider-
/// only request view with the novel image identities removed.
#[doc(hidden)]
pub fn permit_exact_image_recovery() {
    let _ = RELIABLE_CALL_ACCOUNTING.try_with(|accounting| {
        accounting
            .lock()
            .stream_recovery_image_replacement_permission = true;
    });
}

/// Preserve the classified stream failure while runtime attempts eligible
/// non-streaming recovery candidates.
///
/// Typed non-retryable causes are retained through the shared carrier that
/// dispatch egress installs for typed `ModelProviderSource` errors.
///
/// The diagnostic is presentation-only. The recovery exception is decided
/// from the error chain itself: it is granted only when some cause
/// downcasts to `StreamError::ConnectFailed`, which a streaming adapter
/// emits at the send site on a transport-reported connect failure. The
/// exception matches the non-streaming retry loop, which already retries
/// connect failures on the same entry; the redirect limit on that variant
/// applies equally to both paths. Provider error text never grants it.
pub(crate) fn record_stream_recovery_failure(error: &anyhow::Error) {
    let non_retryable = has_typed_non_retryable_marker(error);
    let terminal_cause = non_retryable
        .then(|| {
            error.chain().find_map(|cause| {
                cause
                    .downcast_ref::<crate::traits::SharedProviderError>()
                    .cloned()
            })
        })
        .flatten();
    let stream_recovery_connect_failed = error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<StreamError>(),
            Some(StreamError::ConnectFailed(_))
        )
    });
    let _ = RELIABLE_CALL_ACCOUNTING.try_with(|accounting| {
        // Provider source, Display and Drop callbacks may re-enter accounting
        // through public hooks, so run them outside this guard.
        let diagnostic = provider_error_diagnostic(error);
        let mut accounting = accounting.lock();
        accounting.stream_recovery_non_retryable = non_retryable;
        let previous_cause = std::mem::replace(
            &mut accounting.stream_recovery_terminal_cause,
            terminal_cause,
        );
        accounting.stream_recovery_connect_failed = stream_recovery_connect_failed;
        accounting.stream_recovery_failure = Some(diagnostic);
        previous_cause
    });
}

fn stream_recovery_terminal_provider_keys() -> HashSet<String> {
    RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| {
            let accounting = accounting.lock();
            if accounting.stream_recovery_non_retryable {
                accounting
                    .stream_failed_cooldown_key
                    .iter()
                    .cloned()
                    .collect()
            } else {
                HashSet::new()
            }
        })
        .unwrap_or_default()
}

fn cap_walk_excludes(key: &str) -> bool {
    RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| accounting.lock().cap_walk_terminal_keys.contains(key))
        .unwrap_or(false)
}

fn exclude_for_cap_walk(key: &str) {
    let _ = RELIABLE_CALL_ACCOUNTING.try_with(|accounting| {
        accounting
            .lock()
            .cap_walk_terminal_keys
            .insert(key.to_owned());
    });
}

fn stream_recovery_terminal_cause() -> Option<(Option<String>, anyhow::Error)> {
    RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| {
            let accounting = accounting.lock();
            accounting
                .stream_recovery_terminal_cause
                .clone()
                .map(|cause| {
                    (
                        accounting.stream_failed_candidate.clone(),
                        anyhow::Error::new(cause),
                    )
                })
        })
        .ok()
        .flatten()
}

fn stream_recovery_was_semantic_empty() -> bool {
    RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| accounting.lock().stream_recovery_semantic_empty)
        .unwrap_or(false)
}

fn carries_recorded_stream_cause(error: &anyhow::Error) -> bool {
    let recorded = RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| accounting.lock().stream_recovery_terminal_cause.clone())
        .ok()
        .flatten();
    recorded.is_some_and(|recorded| {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<crate::traits::SharedProviderError>()
                .is_some_and(|cause| cause.is_same_failure(&recorded))
        })
    })
}

fn stream_recovery_failed_candidate() -> Option<String> {
    RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| accounting.lock().stream_failed_candidate.clone())
        .ok()
        .flatten()
}

fn stream_recovery_failure_diagnostic() -> Option<(Option<String>, ProviderErrorDiagnostic)> {
    RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| {
            let accounting = accounting.lock();
            accounting
                .stream_recovery_failure
                .clone()
                .map(|diagnostic| (accounting.stream_failed_candidate.clone(), diagnostic))
        })
        .ok()
        .flatten()
}

/// Take (consume) the last model_provider fallback info, if any.
/// Must be called within a `scope_provider_fallback` scope.
pub fn take_last_provider_fallback() -> Option<ProviderFallbackInfo> {
    PROVIDER_FALLBACK
        .try_with(|cell| cell.borrow_mut().take())
        .ok()
        .flatten()
        .map(|attribution| attribution.fallback)
}

/// Take fallback metadata including the exact configured candidates.
pub fn take_last_provider_fallback_attribution() -> Option<ProviderFallbackAttribution> {
    PROVIDER_FALLBACK
        .try_with(|cell| cell.borrow_mut().take())
        .ok()
        .flatten()
}

/// Take whether Reliable shortened the provider-visible transcript while
/// recovering the current request from a context-window error.
///
/// This is intentionally distinct from fallback attribution: retrying the
/// same candidate must not render a fallback notice, but the caller must not
/// cache that response under the untrimmed request transcript.
pub fn take_last_provider_context_truncation() -> bool {
    PROVIDER_CONTEXT_TRUNCATED
        .try_with(|cell| std::mem::take(&mut *cell.borrow_mut()))
        .unwrap_or(false)
}

fn record_provider_context_truncation() {
    let _ = PROVIDER_CONTEXT_TRUNCATED.try_with(|cell| *cell.borrow_mut() = true);
}

/// Record the fallback that served the current successful provider request, or
/// clear stale attribution when the primary served it.
///
/// A fallback scope can span an agentic tool loop, which issues several model
/// requests. The caller-visible result must describe the request that produced
/// the final response, not an earlier request that only produced a tool call.
fn record_successful_provider_fallback(record: Option<&ProviderFallbackRecord>) {
    if let Some(record) = record {
        record.record();
    } else {
        let _ = PROVIDER_FALLBACK.try_with(|cell| *cell.borrow_mut() = None);
    }
}

/// Commit the route of a response the runtime has accepted semantically.
/// A primary/direct accepted response intentionally clears an earlier fallback
/// candidate in the same outer delivery scope.
pub(crate) fn commit_accepted_provider_route(route: Option<ProviderFallbackAttribution>) {
    let _ = PROVIDER_FALLBACK.try_with(|cell| *cell.borrow_mut() = route);
}

/// Run the given future within a provider-fallback scope.
/// Both `record_provider_fallback` (inside ReliableModelProvider) and
/// `take_last_provider_fallback` (post-loop channel code) must execute
/// within this scope for the data to be visible.
pub async fn scope_provider_fallback<F: std::future::Future>(future: F) -> F::Output {
    PROVIDER_FALLBACK
        .scope(
            RefCell::new(None),
            PROVIDER_CONTEXT_TRUNCATED.scope(RefCell::new(false), future),
        )
        .await
}

/// Record a model_provider fallback event.
/// No-ops when called outside a `scope_provider_fallback` scope.
fn record_provider_fallback(
    requested_provider: &str,
    requested_model: &str,
    actual_provider: &str,
    actual_model: &str,
    requested_candidate: &str,
    actual_candidate: &str,
) -> ProviderFallbackInfo {
    let fallback = ProviderFallbackInfo {
        requested_provider: requested_provider.to_string(),
        requested_model: requested_model.to_string(),
        actual_provider: actual_provider.to_string(),
        actual_model: actual_model.to_string(),
    };
    let _ = PROVIDER_FALLBACK.try_with(|cell| {
        *cell.borrow_mut() = Some(ProviderFallbackAttribution {
            fallback: fallback.clone(),
            requested_candidate: requested_candidate.to_string(),
            actual_candidate: actual_candidate.to_string(),
        });
    });
    // An accounted runtime call owns presentation timing. Legacy direct trait
    // callers still receive the historical immediate recovery record.
    if !has_reliable_call_accounting() {
        commit_accepted_provider_route(Some(ProviderFallbackAttribution {
            fallback: fallback.clone(),
            requested_candidate: requested_candidate.to_string(),
            actual_candidate: actual_candidate.to_string(),
        }));
    }
    fallback
}

/// Retain refusal accounting and presentation data independently from the
/// terminal cause. A later candidate failure may replace the terminal error,
/// while the billed usage and a successful-rescue notice must still survive.
fn remember_refusal(
    refusal_seen: &mut Option<AnthropicRefusalError>,
    rejected_attempt_usage: &mut RejectedAttemptUsage,
    error: &anyhow::Error,
) {
    if let Some(refusal) = error.downcast_ref::<AnthropicRefusalError>() {
        rejected_attempt_usage.record(refusal.usage.as_deref());
        if refusal_seen.is_none() {
            *refusal_seen = Some(refusal.clone());
        }
    }
}

fn record_refusal_rescue(
    refusal_seen: &Option<AnthropicRefusalError>,
    requested_model: &str,
    served_model: &str,
) {
    let Some(refusal) = refusal_seen else {
        return;
    };
    let server_notice = take_last_safeguard_fallback()
        .filter(|notice| notice.kind == SafeguardFallbackKind::ServerSide);
    commit_safeguard_fallback(Some(SafeguardFallbackNotice {
        kind: if server_notice.is_some() {
            SafeguardFallbackKind::ClientAndServer
        } else {
            SafeguardFallbackKind::ClientSide
        },
        requested_model: requested_model.to_string(),
        served_model: server_notice
            .map(|notice| notice.served_model)
            .unwrap_or_else(|| served_model.to_string()),
        category: refusal.category.clone(),
    }));
}

struct ProviderFallbackRecord {
    requested_provider: String,
    requested_model: String,
    actual_provider: String,
    actual_model: String,
    requested_candidate: String,
    actual_candidate: String,
}

impl ProviderFallbackRecord {
    fn new_if_true_fallback(
        requested_provider: &str,
        requested_model: &str,
        actual_provider: &str,
        actual_model: &str,
        used_later_candidate: bool,
        requested_candidate: &str,
        actual_candidate: &str,
    ) -> Option<Self> {
        if !used_later_candidate && requested_model == actual_model {
            return None;
        }

        Some(Self {
            requested_provider: requested_provider.to_string(),
            requested_model: requested_model.to_string(),
            actual_provider: actual_provider.to_string(),
            actual_model: actual_model.to_string(),
            requested_candidate: requested_candidate.to_string(),
            actual_candidate: actual_candidate.to_string(),
        })
    }

    fn record(&self) {
        record_provider_fallback(
            &self.requested_provider,
            &self.requested_model,
            &self.actual_provider,
            &self.actual_model,
            &self.requested_candidate,
            &self.actual_candidate,
        );
    }

    fn info(&self) -> ProviderFallbackInfo {
        ProviderFallbackInfo {
            requested_provider: self.requested_provider.clone(),
            requested_model: self.requested_model.clone(),
            actual_provider: self.actual_provider.clone(),
            actual_model: self.actual_model.clone(),
        }
    }

    fn attribution(&self) -> ProviderFallbackAttribution {
        ProviderFallbackAttribution {
            fallback: self.info(),
            requested_candidate: self.requested_candidate.clone(),
            actual_candidate: self.actual_candidate.clone(),
        }
    }
}

fn stream_with_success_recording<T, IsFinal>(
    stream: stream::BoxStream<'static, StreamResult<T>>,
    fallback_record: Option<ProviderFallbackRecord>,
    accepted_route: AcceptedRoute,
    is_final: IsFinal,
) -> stream::BoxStream<'static, StreamResult<T>>
where
    T: Send + 'static,
    IsFinal: Fn(&T) -> bool + Send + 'static,
{
    stream::unfold(
        (
            stream,
            fallback_record,
            accepted_route,
            false,
            false,
            is_final,
        ),
        |(mut stream, fallback_record, accepted_route, saw_error, recorded, is_final)| async move {
            match stream.next().await {
                Some(event) => {
                    let mut saw_error = saw_error;
                    let mut recorded = recorded;
                    match &event {
                        Ok(value) if !saw_error && !recorded && is_final(value) => {
                            record_successful_provider_fallback(fallback_record.as_ref());
                            record_accepted_route(accepted_route.clone());
                            recorded = true;
                        }
                        Err(_) => {
                            saw_error = true;
                        }
                        Ok(_) => {}
                    }
                    Some((
                        event,
                        (
                            stream,
                            fallback_record,
                            accepted_route,
                            saw_error,
                            recorded,
                            is_final,
                        ),
                    ))
                }
                None => None,
            }
        },
    )
    .boxed()
}

fn record_accepted_route(route: AcceptedRoute) {
    let _ = RELIABLE_CALL_ACCOUNTING
        .try_with(|accounting| accounting.lock().accepted_route = Some(route));
}

/// Classify a chat call that exhausted every provider/model in the chain.
/// The kind comes from the typed terminal failure the exhaustion path already
/// built, so the auth case is classified where it was identified rather than
/// re-sniffed from the aggregate text.
fn provider_exhausted_stop(err: &anyhow::Error) -> TurnStop {
    let kind = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
        .map(ReliableProviderTerminalFailure::kind);
    let detail = err.to_string();
    match kind {
        Some(
            ReliableProviderTerminalFailureKind::Authentication
            | ReliableProviderTerminalFailureKind::CredentialsMissing,
        ) => TurnStop::fatal(TurnStopCode::ProviderAuth, detail),
        _ => TurnStop::recoverable(TurnStopCode::ProviderUnavailable, detail),
    }
}

/// Attach the exhaustion stop without disturbing the error itself: `tag` keeps
/// the cause's `Display` and source chain, so every existing `chain()` walk
/// (rejected usage, semantic-empty, terminal failure) still finds what it did.
fn provider_exhausted(err: anyhow::Error) -> anyhow::Error {
    let stop = provider_exhausted_stop(&err);
    tag(err, stop)
}

pub fn transient_error_hint(err: &anyhow::Error) -> Option<&'static str> {
    if crate::model_refusal_from_error(err).is_some() {
        return Some(
            "The model's safety system declined this request. Rephrase it, or configure fallback_models on the provider to auto-switch models.",
        );
    }
    let msg = err.to_string();
    // 503 / service unavailable / high demand (Gemini, OpenAI, etc.)
    if msg.contains("503")
        || msg.to_ascii_lowercase().contains("unavailable")
        || msg.to_ascii_lowercase().contains("high demand")
        || msg.to_ascii_lowercase().contains("overloaded")
    {
        return Some(
            "I'm temporarily unable to reach my AI backend — please try again in a moment.",
        );
    }
    // 429 / quota / rate limit
    if msg.contains("429")
        || msg.to_ascii_lowercase().contains("rate limit")
        || msg.to_ascii_lowercase().contains("quota")
    {
        return Some("I've hit a usage limit — please try again shortly.");
    }
    None
}

/// Provider-declared terminal failures override retry/message heuristics.
fn has_typed_non_retryable_marker(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|source| source.is::<crate::traits::NonRetryableProviderError>())
}

/// The status shape rule shared by `embedded_status_code` and the
/// error-text marker parser (`http_status_from_error_text`): a status
/// code is a run of exactly three ASCII digits with no alphanumeric byte
/// on either side.
fn is_status_shaped_run(bytes: &[u8], start: usize) -> bool {
    start + 3 <= bytes.len()
        && bytes[start..start + 3].iter().all(u8::is_ascii_digit)
        && (start == 0 || !bytes[start - 1].is_ascii_alphanumeric())
        && (start + 3 == bytes.len() || !bytes[start + 3].is_ascii_alphanumeric())
}

/// First status-shaped HTTP status code embedded in an error message and
/// admitted by `accept`: a run of exactly three ASCII digits, not adjacent
/// (either side) to an ASCII alphanumeric character
/// (`is_status_shaped_run`). Numbers glued to units or words ("480s"),
/// longer digit runs ("0409", "4800"), and values `accept` rejects are
/// not status codes. This keeps timing and sizing numbers in provider
/// messages (for example a stream-idle bound of 480 s) from being misread
/// as an HTTP status.
fn embedded_status_code(message: &str, accept: impl Fn(u16) -> bool) -> Option<u16> {
    let bytes = message.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        if !bytes[start].is_ascii_digit() {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if is_status_shaped_run(bytes, start)
            && let Some(code) = message
                .get(start..start + 3)
                .and_then(|digits| digits.parse::<u16>().ok())
            && accept(code)
        {
            return Some(code);
        }
        start = end;
    }
    None
}

/// First status-shaped HTTP client error (4xx) code embedded in a message.
fn embedded_client_status(message: &str) -> Option<u16> {
    embedded_status_code(message, |code| (400..500).contains(&code))
}

/// Check if an error is non-retryable (client errors that won't resolve with retries).
pub fn is_non_retryable(err: &anyhow::Error) -> bool {
    // A provider's typed classification is definitive. Check the full chain
    // before text or status heuristics so recoverable-looking wording cannot
    // override an explicit provider safety decision.
    has_typed_non_retryable_marker(err) || is_non_retryable_without_marker(err)
}

/// Apply legacy heuristics only after the definitive provider marker check.
fn is_non_retryable_without_marker(err: &anyhow::Error) -> bool {
    // A typed model refusal cannot be repaired by replaying the same request
    // against the same candidate. Advance directly to the next configured
    // provider/model entry.
    if err.downcast_ref::<AnthropicRefusalError>().is_some() {
        return true;
    }

    // Typed stop next; the string heuristics below stay as the fallback for
    // errors that came from outside our code.
    if let Some(stop) = turn_stop(err) {
        match stop.code {
            // Recoverable by trimming history — same carve-out as the string path.
            TurnStopCode::ContextOverflow => return false,
            TurnStopCode::ProviderAuth => return true,
            _ => {}
        }
    }

    // Context window errors are NOT non-retryable — they can be recovered
    // by truncating conversation history, so let the retry loop handle them.
    if is_context_window_exceeded(err) {
        return false;
    }

    // Tool schema validation errors are NOT non-retryable — the model_provider's
    // built-in fallback in compatible.rs can recover by switching to
    // prompt-guided tool instructions.
    if is_tool_schema_error(err) {
        return false;
    }

    // 4xx errors are generally non-retryable (bad request, auth failure, etc.),
    // except 429 (rate-limit — transient) and 408 (timeout — worth retrying).
    if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>()
        && let Some(status) = reqwest_err.status()
    {
        let code = status.as_u16();
        return status.is_client_error() && code != 429 && code != 408;
    }
    // Fallback: parse status codes from stringified errors (some model_providers
    // embed codes in error messages rather than returning typed HTTP errors).
    // Only status-shaped numbers count (see `embedded_client_status`), so
    // elapsed times and other digit noise in a message never look like an
    // HTTP client error.
    let msg = err.to_string();
    if let Some(code) = embedded_client_status(&msg) {
        return code != 429 && code != 408;
    }

    // Heuristic: detect auth/model failures by keyword when no HTTP status
    // is available (e.g. gRPC or custom transport errors).
    let msg_lower = msg.to_lowercase();
    let auth_failure_hints = [
        "invalid api key",
        "incorrect api key",
        "missing api key",
        "api key not set",
        "authentication failed",
        "auth failed",
        "unauthorized",
        "forbidden",
        "permission denied",
        "access denied",
        "invalid token",
    ];

    if auth_failure_hints
        .iter()
        .any(|hint| msg_lower.contains(hint))
    {
        return true;
    }

    has_model_not_found_hint(&msg_lower)
}

struct AttemptFailureSignals {
    non_retryable: bool,
    typed_terminal: bool,
    rate_limited: bool,
    non_retryable_rate_limit: bool,
}

/// Derive the four retry arms' signals once. Explicit provider decisions win
/// over rate/overload wording; overload downgrades only legacy heuristics.
fn attempt_failure_signals(error: &anyhow::Error) -> AttemptFailureSignals {
    let typed_terminal = has_typed_non_retryable_marker(error);
    let rate_limited = !typed_terminal && is_rate_limited(error);
    let non_retryable_rate_limit = rate_limited && has_business_quota_hint(error);
    AttemptFailureSignals {
        non_retryable: typed_terminal
            || error.downcast_ref::<AnthropicRefusalError>().is_some()
            || non_retryable_rate_limit
            || (is_non_retryable_without_marker(error) && !is_overloaded(error)),
        typed_terminal,
        rate_limited,
        non_retryable_rate_limit,
    }
}

/// Check if an error indicates an authentication/authorization failure.
/// Used by channels to evict cached model_providers whose OAuth tokens may have
/// expired so the next request triggers a fresh credential resolution.
pub fn is_auth_error(err: &anyhow::Error) -> bool {
    if let Some(stop) = turn_stop(err)
        && stop.code == TurnStopCode::ProviderAuth
    {
        return true;
    }

    if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>()
        && let Some(status) = reqwest_err.status()
    {
        let code = status.as_u16();
        return code == 401 || code == 403;
    }

    let msg_lower = err.to_string().to_lowercase();
    let hints = [
        "401 unauthorized",
        "403 forbidden",
        "invalid api key",
        "incorrect api key",
        "authentication failed",
        "auth failed",
        "unauthorized",
        "invalid token",
        "token expired",
        "access_token",
    ];

    hints.iter().any(|hint| msg_lower.contains(hint))
}

fn is_missing_credential_error(err: &anyhow::Error) -> bool {
    let lower = err.to_string().to_lowercase();
    [
        "missing api key",
        "api key not set",
        "api key is required",
        "missing access token",
        "token not set",
        "anthropic credentials not set",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
}

pub fn is_tool_schema_error(err: &anyhow::Error) -> bool {
    let lower = err.to_string().to_lowercase();
    let hints = [
        "tool call validation failed",
        "was not in request",
        "not found in tool list",
        "invalid_tool_call",
    ];
    hints.iter().any(|hint| lower.contains(hint))
}

pub fn is_context_window_exceeded(err: &anyhow::Error) -> bool {
    if crate::anthropic_incomplete_from_error(err).is_some() {
        return false;
    }
    if let Some(stop) = turn_stop(err)
        && stop.code == TurnStopCode::ContextOverflow
    {
        return true;
    }
    // Profile names are diagnostic data, not evidence of a context failure.
    if is_exact_profile_rejection(err) {
        return false;
    }
    // A typed terminal stream cause remains non-retryable when it reaches
    // the turn's context recovery, including after Reliable retains it.
    if has_typed_non_retryable_marker(err)
        && err.chain().any(|cause| {
            cause.is::<crate::traits::SharedProviderError>()
                || matches!(
                    cause.downcast_ref::<StreamError>(),
                    Some(StreamError::ModelProviderSource(_))
                )
        })
    {
        return false;
    }
    let hints = [
        "exceeds the context window",
        "exceeds the available context size",
        "context window of this model",
        "maximum context length",
        "context length exceeded",
        // snake_case form used by local OpenAI-compatible servers.
        "context_length_exceeded",
        "too many tokens",
        "token limit exceeded",
        "prompt is too long",
        "input is too long",
        "prompt exceeds max length",
    ];

    err.chain().any(|cause| {
        let lower = cause.to_string().to_lowercase();
        hints.iter().any(|hint| lower.contains(hint))
    })
}

/// Check if an error is a rate-limit (429) error.
fn is_rate_limited(err: &anyhow::Error) -> bool {
    if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>()
        && let Some(status) = reqwest_err.status()
    {
        return status.as_u16() == 429;
    }
    let msg = err.to_string();
    msg.contains("429")
        && (msg.contains("Too Many") || msg.contains("rate") || msg.contains("limit"))
}

/// Check if an error is an overload (transient server-side shed): the
/// upstream accepted the request and dropped it under load. The decision is
/// layered, each layer decisive when it applies:
///
/// 1. A typed reqwest status: overload iff it is 529.
/// 2. The outermost status the crate's recognised markers yield
///    (`modelprovider error:`, `api error (`, `http `): 529 is an
///    overload; any 4xx is definitive and not one; another 5xx falls
///    through to the wording, so a gateway's 502 or 503 whose body says
///    "overloaded" still gets the overload floor. A status quoted from
///    an upstream body never outranks the adapter's own status.
/// 3. A status-shaped embedded client status (4xx): definitive, not an
///    overload; a parsed client status outranks wording, so
///    "429 ...: servers overloaded" is a rate limit, not a shed.
/// 4. Otherwise the wording: "overloaded" (case-insensitive, covering
///    `overloaded_error`) or a status-shaped 529.
///
/// Residual: a status-shaped `529` (space or punctuation on both sides) in
/// a message with no recognised status marker and no typed classification
/// is treated as overload — the price of the text fallback.
/// `attempt_failure_signals` keeps that residual from overriding
/// typed or quota decisions. Consulted on error values only — successful
/// response text never reaches it. A plain 503 (even one whose body
/// mentions "overload") is not an overload signal; it keeps the ordinary
/// server-error policy without the overload backoff floor.
fn is_overloaded(err: &anyhow::Error) -> bool {
    if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>()
        && let Some(status) = reqwest_err.status()
    {
        return status.as_u16() == 529;
    }
    let msg = err.to_string();
    let lower = msg.to_lowercase();
    if let Some(status) = http_status_from_error_text(&lower) {
        if status == 529 {
            return true;
        }
        if (400..500).contains(&status) {
            return false;
        }
    }
    if embedded_client_status(&msg).is_some() {
        return false;
    }
    lower.contains("overloaded") || embedded_status_code(&lower, |code| code == 529).is_some()
}

/// Business-quota evidence is terminal only when the owner also proves 429.
fn has_business_quota_hint(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    let lower = msg.to_lowercase();

    let business_hints = [
        "plan does not include",
        "doesn't include",
        "not include",
        "insufficient balance",
        "insufficient_balance",
        "insufficient quota",
        "insufficient_quota",
        "quota exhausted",
        "out of credits",
        "no available package",
        "package not active",
        "purchase package",
        "model not available for your plan",
    ];

    if business_hints.iter().any(|hint| lower.contains(hint)) {
        return true;
    }

    // Known model_provider business codes observed for 429 where retry is futile.
    for token in lower.split(|c: char| !c.is_ascii_digit()) {
        if let Ok(code) = token.parse::<u16>()
            && matches!(code, 1113 | 1311)
        {
            return true;
        }
    }

    false
}

/// Try to extract the time until a quota resets (in milliseconds) from an
/// error body that states it. OpenAI Codex's `usage_limit_reached` 429 carries
/// `"resets_in_seconds": <n>` (and `"resets_at": <unix seconds>`) for a rolling
/// window that lasts hours; this is distinct from Retry-After, which asks for
/// a short wait before retrying the same request.
fn parse_stated_reset_ms(err: &anyhow::Error) -> Option<u64> {
    let msg = err.to_string();
    let number_after = |key: &str| -> Option<u64> {
        let (_, rest) = msg.split_once(key)?;
        let rest = rest.trim_start_matches(|c: char| c == '"' || c == ':' || c.is_whitespace());
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u64>().ok()
    };
    let ms = if let Some(secs) = number_after("\"resets_in_seconds\"") {
        secs.saturating_mul(1000)
    } else {
        let resets_at = number_after("\"resets_at\"")?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        resets_at.saturating_sub(now).saturating_mul(1000)
    };
    // A reset that is already due says nothing about how long to wait, so
    // leave the choice to Retry-After or the default cooldown.
    (ms > 0).then_some(ms)
}

/// Try to extract a Retry-After value (in milliseconds) from an error message.
/// Looks for patterns like `Retry-After: 5` or `retry_after: 2.5` in the error string.
fn parse_retry_after_ms(err: &anyhow::Error) -> Option<u64> {
    let msg = err.to_string();
    // ASCII lowercasing keeps every byte offset of `msg`, so a position found
    // in `lower` is a valid slice position in `msg`. The prefixes are ASCII.
    let lower = msg.to_ascii_lowercase();

    // Look for "retry-after: <number>" or "retry_after: <number>"
    for prefix in &[
        "retry-after:",
        "retry_after:",
        "retry-after ",
        "retry_after ",
    ] {
        if let Some(pos) = lower.find(prefix) {
            let Some(after) = msg.get(pos + prefix.len()..) else {
                continue;
            };
            let num_str: String = after
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(secs) = num_str.parse::<f64>()
                && secs.is_finite()
                && secs >= 0.0
                && let Ok(duration) = Duration::try_from_secs_f64(secs)
                && let Ok(value) = u64::try_from(duration.as_millis())
            {
                return Some(value);
            }
        }
    }
    None
}

/// The last four bytes of an API key, for a log line that names a key
/// without printing it. A key is operator text and may hold multi-byte
/// characters, so the tail starts at the next character boundary instead of
/// inside a character: it can come out shorter than four bytes, never longer.
fn api_key_tail(key: &str) -> &str {
    let start = key.ceil_char_boundary(key.len().saturating_sub(4));
    key.get(start..).unwrap_or_default()
}

fn failure_reason(rate_limited: bool, non_retryable: bool) -> &'static str {
    if rate_limited && non_retryable {
        "rate_limited_non_retryable"
    } else if rate_limited {
        "rate_limited"
    } else if non_retryable {
        "non_retryable"
    } else {
        "retryable"
    }
}

fn compact_error_detail(err: &anyhow::Error) -> String {
    super::sanitize_api_error(&format!("{err:#}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sanitized HTTP failure retained across provider wrappers so runtime policy
/// can act on the status code without parsing provider prose.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ProviderHttpError {
    status: u16,
    message: String,
}

impl ProviderHttpError {
    pub(crate) fn new(status: reqwest::StatusCode, message: impl Into<String>) -> Self {
        Self {
            status: status.as_u16(),
            message: message.into(),
        }
    }

    #[must_use]
    pub fn status(&self) -> u16 {
        self.status
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderErrorDiagnostic {
    kind: &'static str,
    phase: &'static str,
    hint: &'static str,
    endpoint: Option<String>,
    stream_idle_timeout_secs: Option<u64>,
}

impl ProviderErrorDiagnostic {
    fn classified(
        kind: &'static str,
        phase: &'static str,
        hint: &'static str,
        endpoint: Option<String>,
    ) -> Self {
        Self {
            kind,
            phase,
            hint,
            endpoint,
            stream_idle_timeout_secs: None,
        }
    }
}

/// Parse the idle bound named by streaming clients:
/// `no data from provider for {N}s (stream idle timeout...)`.
fn stream_idle_timeout_secs(error_detail: &str) -> Option<u64> {
    const PREFIX: &str = "no data from provider for ";
    let lower = error_detail.to_ascii_lowercase();
    let start = lower.find(PREFIX)? + PREFIX.len();
    let rest = error_detail.get(start..)?;
    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    let secs = rest.get(..digit_len)?.parse().ok()?;
    rest.get(digit_len..)
        .map(str::to_ascii_lowercase)
        .is_some_and(|suffix| suffix.starts_with("s (stream idle timeout"))
        .then_some(secs)
}

fn stream_idle_timeout_diagnostic(
    error_detail: &str,
    endpoint: Option<String>,
) -> Option<ProviderErrorDiagnostic> {
    let secs = stream_idle_timeout_secs(error_detail);
    if secs.is_none()
        && !error_detail
            .to_ascii_lowercase()
            .contains("stream idle timeout")
    {
        return None;
    }
    Some(ProviderErrorDiagnostic {
        kind: "stream_idle_timeout",
        phase: "stream",
        hint: "provider stream sent no data before the idle timeout; raise timeout_secs or switch provider",
        endpoint,
        stream_idle_timeout_secs: secs,
    })
}

/// A terminal Reliable failure that can be rendered safely at a user-facing
/// delivery boundary without exposing retry-attempt diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReliableProviderTerminalFailureKind {
    ContextWindow,
    CredentialsMissing,
    Authentication,
    RateLimited,
    ProviderServer,
    ModelNotFound,
    ClientRequest,
    Connection,
    Timeout,
    StreamIdleTimeout,
    Other,
}

impl ReliableProviderTerminalFailureKind {
    fn from_diagnostic_kind(kind: &str) -> Self {
        match kind {
            "context_window" => Self::ContextWindow,
            "credentials_missing" => Self::CredentialsMissing,
            "auth" => Self::Authentication,
            "rate_limited" => Self::RateLimited,
            "provider_server" => Self::ProviderServer,
            "model_not_found" => Self::ModelNotFound,
            "client_error" => Self::ClientRequest,
            "connect" | "connect_timeout" | "dns" => Self::Connection,
            "timeout" => Self::Timeout,
            "stream_idle_timeout" => Self::StreamIdleTimeout,
            _ => Self::Other,
        }
    }
}

/// The typed terminal presentation cause for a Reliable provider failure.
///
/// `Display` intentionally remains the full diagnostic summary used by logs.
/// User-facing delivery must select a localized message from [`Self::kind`]
/// instead of exposing the retry envelope.
#[derive(Debug)]
pub struct ReliableProviderTerminalFailure {
    kind: ReliableProviderTerminalFailureKind,
    provider: Option<String>,
    endpoint: Option<String>,
    diagnostic: String,
    terminal_cause: Option<anyhow::Error>,
    stream_idle_timeout_secs: Option<u64>,
}

impl ReliableProviderTerminalFailure {
    pub fn new(
        kind: ReliableProviderTerminalFailureKind,
        endpoint: Option<String>,
        diagnostic: String,
    ) -> Self {
        Self {
            kind,
            provider: None,
            endpoint,
            diagnostic,
            terminal_cause: None,
            stream_idle_timeout_secs: None,
        }
    }

    /// Classify a provider error into a safe terminal presentation cause.
    pub fn from_error(error: &anyhow::Error) -> Self {
        let diagnostic = provider_error_diagnostic(error);
        Self::new(
            ReliableProviderTerminalFailureKind::from_diagnostic_kind(diagnostic.kind),
            diagnostic.endpoint,
            format!(
                "provider error: kind={}; phase={}; hint={}",
                diagnostic.kind, diagnostic.phase, diagnostic.hint
            ),
        )
        .with_stream_idle_timeout_secs(diagnostic.stream_idle_timeout_secs)
    }

    fn with_cause(
        provider: Option<&str>,
        diagnostic: ProviderErrorDiagnostic,
        failure_aggregate: String,
        terminal_cause: anyhow::Error,
    ) -> Self {
        Self {
            kind: ReliableProviderTerminalFailureKind::from_diagnostic_kind(diagnostic.kind),
            provider: provider
                .filter(|provider| !provider.is_empty())
                .map(str::to_owned),
            endpoint: diagnostic.endpoint,
            diagnostic: failure_aggregate,
            terminal_cause: Some(terminal_cause),
            stream_idle_timeout_secs: diagnostic.stream_idle_timeout_secs,
        }
    }

    pub fn kind(&self) -> ReliableProviderTerminalFailureKind {
        self.kind
    }

    /// Attach the configured provider identity used for safe user-facing text.
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        let provider = provider.into();
        self.provider = (!provider.is_empty()).then_some(provider);
        self
    }

    /// Attach an underlying terminal cause while retaining diagnostic and kind mapping.
    pub fn with_terminal_cause(mut self, cause: anyhow::Error) -> Self {
        self.terminal_cause = Some(cause);
        self
    }

    /// Attach the idle bound named by a stream idle timeout, when known.
    pub fn with_stream_idle_timeout_secs(mut self, secs: Option<u64>) -> Self {
        self.stream_idle_timeout_secs = secs;
        self
    }

    /// Idle bound in seconds when this failure is a stream idle timeout.
    pub fn stream_idle_timeout_secs(&self) -> Option<u64> {
        self.stream_idle_timeout_secs
    }

    /// The underlying terminal cause if one was attached.
    pub fn terminal_cause(&self) -> Option<&anyhow::Error> {
        self.terminal_cause.as_ref()
    }

    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    pub fn endpoint_is_local(&self) -> bool {
        self.endpoint.as_deref().is_some_and(|endpoint| {
            reqwest::Url::parse(endpoint)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .is_some_and(|host| {
                    host.eq_ignore_ascii_case("localhost")
                        || host
                            .parse::<IpAddr>()
                            .is_ok_and(|address| address.is_loopback())
                })
        })
    }
}

impl std::fmt::Display for ReliableProviderTerminalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.diagnostic)
    }
}

impl std::error::Error for ReliableProviderTerminalFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.terminal_cause
            .as_ref()
            .map(|cause| cause.as_ref() as &(dyn std::error::Error + 'static))
    }
}

fn sanitized_url_endpoint(mut url: reqwest::Url) -> String {
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    super::sanitize_api_error(url.as_ref())
}

fn endpoint_from_error_text(text: &str) -> Option<String> {
    let start = text.find("https://").or_else(|| text.find("http://"))?;
    let raw = text
        .get(start..)?
        .split(|c: char| c.is_whitespace() || matches!(c, ')' | ',' | ';' | '"'))
        .next()
        .unwrap_or("");
    let url = reqwest::Url::parse(raw)
        .or_else(|_| reqwest::Url::parse(raw.trim_end_matches([':', '.'])))
        .ok()?;
    Some(sanitized_url_endpoint(url))
}

/// HTTP status code carried by one of the crate's recognised error-text
/// markers: a `modelprovider error:` prefix at the start of the text, or
/// an `api error (` / `http ` marker anywhere in it. The outermost marker
/// wins: adapters format their own response status first and append the
/// upstream body after it (the Gemini CLI OAuth refresh bail in
/// `gemini.rs` is the shape in hand), and `anyhow::Error::to_string`
/// renders the outermost message, so the first marker in the text carries
/// the wrapper's status; anything later is quoted payload and never
/// outranks it. The shape rule is the one `embedded_status_code` applies:
/// exactly three digits, no alphanumeric neighbour.
fn http_status_from_error_text(text: &str) -> Option<u16> {
    for prefix in [
        "model_provider stream error: modelprovider error:",
        "modelprovider error:",
    ] {
        if let Some(after_prefix) = text.strip_prefix(prefix).map(str::trim_start)
            && let Some(code) = after_prefix
                .get(..3)
                .and_then(|value| value.parse::<u16>().ok())
                .filter(|code| (400..600).contains(code))
                .filter(|_| {
                    after_prefix
                        .as_bytes()
                        .get(3)
                        .is_some_and(u8::is_ascii_whitespace)
                })
        {
            return Some(code);
        }
    }

    // Earliest accepted marker occurrence wins, across both markers: a
    // status quoted from an upstream body sits after the adapter's own
    // status and must not override it.
    let bytes = text.as_bytes();
    let mut outermost: Option<(usize, u16)> = None;
    for marker in ["api error (", "http "] {
        let mut scanned_to = 0;
        let mut remainder = text;
        while let Some((before, after)) = remainder.split_once(marker) {
            let marker_at = scanned_to + before.len();
            let status_at = marker_at + marker.len();
            if is_status_shaped_run(bytes, status_at)
                && let Some(code) = text
                    .get(status_at..status_at + 3)
                    .and_then(|digits| digits.parse::<u16>().ok())
                && (400..600).contains(&code)
                && outermost.is_none_or(|(at, _)| marker_at < at)
            {
                outermost = Some((marker_at, code));
            }
            scanned_to = status_at;
            remainder = after;
        }
    }
    outermost.map(|(_, code)| code)
}

fn http_status_diagnostic(code: u16, endpoint: Option<String>) -> ProviderErrorDiagnostic {
    let (kind, hint) = if matches!(code, 401 | 403) {
        ("auth", "check provider credentials")
    } else if code == 429 {
        ("rate_limited", "wait, change key/quota, or switch provider")
    } else if (500..600).contains(&code) {
        (
            "provider_server",
            "provider returned a server error; retry or switch provider",
        )
    } else if code == 404 {
        (
            "model_not_found",
            "check the configured model id for this provider",
        )
    } else if (400..500).contains(&code) {
        (
            "client_error",
            "provider rejected the request; check config, model, or request shape",
        )
    } else {
        ("http_error", "inspect provider response or switch provider")
    };
    ProviderErrorDiagnostic::classified(kind, "http_response", hint, endpoint)
}

fn http_status_is_authoritative(code: u16) -> bool {
    matches!(code, 401 | 403 | 404 | 429) || (500..600).contains(&code)
}

fn has_model_not_found_hint(message: &str) -> bool {
    message.split(": ").any(|segment| {
        let segment = segment.trim_start();

        [
            "model not found",
            "unknown model",
            "unsupported model",
            "invalid model",
        ]
        .iter()
        .any(|hint| segment.starts_with(hint))
            || ["model ", "requested model ", "the requested model "]
                .iter()
                .find_map(|prefix| segment.strip_prefix(prefix))
                .is_some_and(|model_detail| {
                    [
                        " not found",
                        " does not exist",
                        " is unknown",
                        " is unsupported",
                        " is not supported",
                        " is invalid",
                    ]
                    .iter()
                    .any(|hint| model_detail.contains(hint))
                        || model_detail == "unknown"
                })
    })
}

fn is_exact_profile_rejection(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<crate::auth::ExactProfileRejection>())
}

fn provider_error_diagnostic(err: &anyhow::Error) -> ProviderErrorDiagnostic {
    if is_exact_profile_rejection(err) {
        return ProviderErrorDiagnostic::classified(
            "credentials_missing",
            "configuration",
            "stored credential profile name does not exactly match the configured alias; store the token again under the exact alias name",
            None,
        );
    }
    let error_detail = compact_error_detail(err);
    let lower = error_detail.to_lowercase();
    let endpoint = err
        .downcast_ref::<reqwest::Error>()
        .and_then(|reqwest_err| reqwest_err.url().cloned().map(sanitized_url_endpoint))
        .or_else(|| endpoint_from_error_text(&error_detail));
    let structured_status = err
        .downcast_ref::<reqwest::Error>()
        .and_then(reqwest::Error::status)
        .map(|status| status.as_u16());
    let text_status = http_status_from_error_text(&lower);

    let http_status = structured_status.or(text_status);

    if let Some(status) = http_status.filter(|status| http_status_is_authoritative(*status)) {
        return http_status_diagnostic(status, endpoint);
    }

    if is_context_window_exceeded(err) {
        return ProviderErrorDiagnostic::classified(
            "context_window",
            "request_validation",
            "reduce context or use a larger-context model",
            endpoint,
        );
    }

    if is_missing_credential_error(err) {
        return ProviderErrorDiagnostic::classified(
            "credentials_missing",
            "configuration",
            "configure provider credentials",
            endpoint,
        );
    }

    if is_auth_error(err) {
        return ProviderErrorDiagnostic::classified(
            "auth",
            "http_response",
            "check provider credentials",
            endpoint,
        );
    }

    if is_rate_limited(err) {
        return ProviderErrorDiagnostic::classified(
            "rate_limited",
            "http_response",
            "wait, change key/quota, or switch provider",
            endpoint,
        );
    }

    if is_overloaded(err) {
        // Overload (529 / `overloaded_error`) is a server-side shed:
        // classify and present it exactly like any other 5xx.
        return ProviderErrorDiagnostic::classified(
            "provider_server",
            "http_response",
            "provider returned a server error; retry or switch provider",
            endpoint,
        );
    }

    if let Some(status) = http_status {
        return http_status_diagnostic(status, endpoint);
    }

    // Idle-timeout text also contains "timed out" from the wrapped reqwest
    // chain, so classify it before generic request-timeout matching.
    if let Some(diagnostic) = stream_idle_timeout_diagnostic(&error_detail, endpoint.clone()) {
        return diagnostic;
    }

    if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>() {
        if reqwest_err.is_timeout() && reqwest_err.is_connect() {
            return ProviderErrorDiagnostic::classified(
                "connect_timeout",
                "tls_or_connect",
                "connection reached the host but timed out during connect/TLS; check VPN, firewall, routing, or switch provider",
                endpoint,
            );
        }

        if reqwest_err.is_timeout() {
            return ProviderErrorDiagnostic::classified(
                "timeout",
                "request",
                "provider request timed out; retry or switch provider",
                endpoint,
            );
        }

        if reqwest_err.is_connect() {
            return ProviderErrorDiagnostic::classified(
                "connect",
                "connect",
                "could not open provider connection; check network, VPN, or firewall",
                endpoint,
            );
        }
    }

    if (lower.contains("client error (connect)") && lower.contains("timed out"))
        || lower.contains("ssl connection timeout")
        || (lower.contains("tls") && lower.contains("timeout"))
    {
        return ProviderErrorDiagnostic::classified(
            "connect_timeout",
            "tls_or_connect",
            "connection reached the host but timed out during connect/TLS; check VPN, firewall, routing, or switch provider",
            endpoint,
        );
    }

    if lower.contains("client error (connect)") || lower.contains("connection refused") {
        return ProviderErrorDiagnostic::classified(
            "connect",
            "connect",
            "could not open provider connection; check network, VPN, or firewall",
            endpoint,
        );
    }

    if lower.contains("timed out") || lower.contains("timeout") {
        return ProviderErrorDiagnostic::classified(
            "timeout",
            "request",
            "provider request timed out; retry or switch provider",
            endpoint,
        );
    }

    if lower.contains("dns") || lower.contains("resolve") {
        return ProviderErrorDiagnostic::classified(
            "dns",
            "dns",
            "DNS resolution failed; check network or provider host",
            endpoint,
        );
    }

    if has_model_not_found_hint(&lower) {
        return ProviderErrorDiagnostic::classified(
            "model_not_found",
            "http_response",
            "check the configured model id for this provider",
            endpoint,
        );
    }

    ProviderErrorDiagnostic::classified(
        "provider_error",
        "unknown",
        "inspect provider error or switch provider",
        endpoint,
    )
}

fn provider_failure_attrs(
    provider_name: &str,
    model: &str,
    error_detail: &str,
    diagnostic: &ProviderErrorDiagnostic,
) -> serde_json::Value {
    serde_json::json!({
        "model_provider": provider_name,
        "model": model,
        "error": error_detail,
        "error_kind": diagnostic.kind,
        "error_phase": diagnostic.phase,
        "endpoint": diagnostic.endpoint.as_deref(),
        "hint": diagnostic.hint,
    })
}

fn provider_retry_attrs(
    provider_name: &str,
    model: &str,
    attempt: u32,
    backoff_ms: u64,
    reason: &str,
    error_detail: &str,
    diagnostic: &ProviderErrorDiagnostic,
) -> serde_json::Value {
    serde_json::json!({
        "model_provider": provider_name,
        "model": model,
        "attempt": attempt,
        "backoff_ms": backoff_ms,
        "reason": reason,
        "error": error_detail,
        "error_kind": diagnostic.kind,
        "error_phase": diagnostic.phase,
        "endpoint": diagnostic.endpoint.as_deref(),
        "hint": diagnostic.hint,
    })
}

fn provider_exhausted_attrs(
    provider_name: &str,
    model: &str,
    last_error_detail: Option<&str>,
    last_diagnostic: Option<&ProviderErrorDiagnostic>,
) -> serde_json::Value {
    serde_json::json!({
        "model_provider": provider_name,
        "model": model,
        "error": last_error_detail,
        "error_kind": last_diagnostic.map(|diagnostic| diagnostic.kind),
        "error_phase": last_diagnostic.map(|diagnostic| diagnostic.phase),
        "endpoint": last_diagnostic.and_then(|diagnostic| diagnostic.endpoint.as_deref()),
        "hint": last_diagnostic.map(|diagnostic| diagnostic.hint),
    })
}

fn is_context_turn_boundary(message: &ChatMessage) -> bool {
    message.role == "user"
        && !zeroclaw_api::tool_carrier::is_tool_result_carrier(&message.role, &message.content)
        && !message.is_pruned_context_separator()
}

fn context_truncation_limit(messages: &[ChatMessage]) -> &'static str {
    if messages.iter().any(is_context_turn_boundary) {
        "only one complete user turn remains"
    } else {
        "history contains no complete user turn"
    }
}

/// Truncate conversation history at a user-turn boundary near the oldest half.
/// Returns the number of non-system messages dropped while keeping at least the
/// most recent complete turn and preserving tool calls with all of their
/// results.
fn truncate_for_context(messages: &mut Vec<ChatMessage>) -> usize {
    let non_system: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role != "system")
        .map(|(i, _)| i)
        .collect();

    let turn_boundaries: Vec<usize> = non_system
        .iter()
        .enumerate()
        .filter_map(|(position, &message_index)| {
            is_context_turn_boundary(&messages[message_index]).then_some(position)
        })
        .collect();
    if turn_boundaries.len() <= 1 {
        return 0;
    }

    let target_drop = non_system.len() / 2;
    let Some(&last_boundary) = turn_boundaries.last() else {
        return 0;
    };
    let first_kept_position = turn_boundaries
        .iter()
        .copied()
        .skip(1)
        .find(|&position| position >= target_drop)
        .unwrap_or(last_boundary);
    let first_kept_index = non_system[first_kept_position];
    let mut original_index = 0usize;
    messages.retain(|message| {
        let keep = message.role == "system" || original_index >= first_kept_index;
        original_index += 1;
        keep
    });

    first_kept_position
}

const MAX_RETAINED_FAILURE_EVENTS: usize = 8;
const MAX_FAILURE_AGGREGATE_BYTES: usize = 2_048;

#[derive(Clone, Debug, Default)]
struct FailureEvents {
    total: usize,
    retained: Vec<String>,
}

impl FailureEvents {
    fn push(&mut self, event: String) {
        self.total += 1;
        if self.retained.len() < MAX_RETAINED_FAILURE_EVENTS {
            self.retained.push(event);
        }
    }

    fn next_index(&self) -> usize {
        self.total + 1
    }
}

fn push_failure(
    failures: &mut FailureEvents,
    attempt: u32,
    max_attempts: u32,
    reason: &'static str,
    diagnostic: Option<&ProviderErrorDiagnostic>,
) {
    // This aggregate can cross into model-visible tool results and durable
    // background results. Keep it to fields controlled by ZeroClaw; the
    // provider response detail is retained in the structured attempt logs.
    let mut failure = format!(
        "event {} (retry {attempt}/{max_attempts}): {reason}",
        failures.next_index()
    );
    if let Some(diagnostic) = diagnostic {
        failure.push_str(&format!(
            "; kind={}; phase={}; hint={}",
            diagnostic.kind, diagnostic.phase, diagnostic.hint
        ));
    }
    failures.push(failure);
}

fn omitted_failure_marker(count: usize) -> String {
    format!("[{count} additional failure event(s) omitted]")
}

fn format_failure_aggregate(header: String, failures: &FailureEvents) -> String {
    let all_omitted_marker = omitted_failure_marker(failures.total);
    let minimum_suffix_len = if failures.total > 0 {
        1 + all_omitted_marker.len()
    } else {
        0
    };
    let mut output = if header.len() + minimum_suffix_len <= MAX_FAILURE_AGGREGATE_BYTES {
        header
    } else {
        format!(
            "Model provider failure after {} failure event(s). Events:",
            failures.total
        )
    };
    let mut retained_count = 0;

    for failure in &failures.retained {
        let candidate_retained_count = retained_count + 1;
        let omitted_after = failures.total - candidate_retained_count;
        let reserved_marker_len = if omitted_after > 0 {
            1 + omitted_failure_marker(omitted_after).len()
        } else {
            0
        };
        if output.len() + 1 + failure.len() + reserved_marker_len > MAX_FAILURE_AGGREGATE_BYTES {
            break;
        }
        output.push('\n');
        output.push_str(failure);
        retained_count = candidate_retained_count;
    }

    let omitted = failures.total - retained_count;
    if omitted > 0 {
        output.push('\n');
        output.push_str(&omitted_failure_marker(omitted));
    }
    debug_assert!(output.len() <= MAX_FAILURE_AGGREGATE_BYTES);
    output
}

fn failure_aggregate(failures: &FailureEvents) -> String {
    format_failure_aggregate(
        format!(
            "All model providers/models failed after {} failure event(s). Events:",
            failures.total
        ),
        failures,
    )
}

fn context_failure_aggregate(message: &str, failures: &FailureEvents) -> String {
    format_failure_aggregate(
        format!(
            "{message} Failed after {} failure event(s). Events:",
            failures.total
        ),
        failures,
    )
}

fn is_empty_completion(resp: &ChatResponse) -> bool {
    resp.is_semantically_empty_terminal()
}

fn is_empty_text_completion(text: &str) -> bool {
    zeroclaw_api::model_provider::strip_think_tags(text).is_empty()
}

fn is_semantic_empty_completion_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion>())
}

/// A semantic-empty heuristic cannot override a provider's typed no-replay
/// decision. Such errors follow the ordinary typed terminal path instead.
fn is_replayable_semantic_empty_error(error: &anyhow::Error) -> bool {
    is_semantic_empty_completion_error(error) && !has_typed_non_retryable_marker(error)
}

/// Extract billing metadata a Reliable terminal error preserves alongside its
/// actual cause. The caller still returns the original error unchanged.
pub(crate) fn terminal_error_usage(error: &anyhow::Error) -> Option<TokenUsage> {
    crate::rejected_attempt_usage_from_error(error).cloned()
}

pub(crate) fn rejected_usage_aggregate(
    error: &anyhow::Error,
) -> Option<&ReliableRejectedCompletionUsage> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ReliableRejectedCompletionUsage>())
}

/// A Reliable chat request exhausted its candidates after receiving rejected
/// semantic completions. The provider-reported usage is retained so the turn
/// loop can account for work that was billed even though no response was
/// accepted.
#[derive(Debug)]
pub struct ReliableRejectedCompletionUsage {
    pub usage: TokenUsage,
    failures: FailureEvents,
    terminal_cause: Option<anyhow::Error>,
    // A later failure can replace the cap as terminal cause without removing
    // this aggregate's native-cap provenance.
    includes_native_limit: bool,
}

impl ReliableRejectedCompletionUsage {
    fn from_snapshot(
        (usage, includes_native_limit): (TokenUsage, bool),
        failures: FailureEvents,
        terminal_cause: Option<anyhow::Error>,
    ) -> Self {
        Self {
            usage,
            failures,
            terminal_cause,
            includes_native_limit,
        }
    }
}

impl std::fmt::Display for ReliableRejectedCompletionUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", failure_aggregate(&self.failures))
    }
}

impl std::error::Error for ReliableRejectedCompletionUsage {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.terminal_cause
            .as_ref()
            .map(|cause| cause.as_ref() as &(dyn std::error::Error + 'static))
    }
}

/// The final candidate attempt completed successfully at the transport layer
/// but supplied neither usable text nor a native tool call. This remains typed
/// independently from optional rejected-attempt usage so delivery layers can
/// classify the actual terminal failure without guessing from accounting data.
#[derive(Debug)]
pub struct ReliableSemanticEmptyCompletion {
    failures: FailureEvents,
    rejected_usage: Option<ReliableRejectedCompletionUsage>,
    terminal_cause: zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion,
}

impl std::fmt::Display for ReliableSemanticEmptyCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", failure_aggregate(&self.failures))
    }
}

impl std::error::Error for ReliableSemanticEmptyCompletion {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.rejected_usage
            .as_ref()
            .map(|usage| usage as &(dyn std::error::Error + 'static))
            .or(Some(&self.terminal_cause))
    }
}

fn reliable_terminal_error_with_cause(
    provider: Option<&str>,
    failures: FailureEvents,
    rejected_attempt_usage: RejectedAttemptUsage,
    final_cause_is_semantic_empty: bool,
    final_cause: Option<anyhow::Error>,
) -> anyhow::Error {
    let rejected_attempt_usage = rejected_attempt_usage.terminal_usage();
    if final_cause_is_semantic_empty {
        let terminal_cause = zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion;
        return anyhow::Error::new(ReliableSemanticEmptyCompletion {
            failures: failures.clone(),
            rejected_usage: rejected_attempt_usage.map(|usage| {
                ReliableRejectedCompletionUsage::from_snapshot(
                    usage,
                    failures,
                    Some(anyhow::Error::new(
                        zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion,
                    )),
                )
            }),
            terminal_cause,
        });
    }

    let (recovered_provider, recovered_cause) = if final_cause.is_none() {
        stream_recovery_terminal_cause()
            .map(|(candidate, cause)| (candidate, Some(cause)))
            .unwrap_or_default()
    } else {
        (None, None)
    };
    // A skipped stream retains its first-polled candidate, even when a
    // delegated provider has already wrapped the same recorded cause.
    let retained = (recovered_cause.is_none()
        && final_cause
            .as_ref()
            .is_some_and(carries_recorded_stream_cause))
    .then(stream_recovery_failed_candidate)
    .flatten();
    let provider = if recovered_cause.is_some() {
        recovered_provider.as_deref()
    } else {
        retained.as_deref().or(provider)
    };
    let final_cause = final_cause.or(recovered_cause);
    let terminal_failure = if let Some(cause) = final_cause {
        Some(ReliableProviderTerminalFailure::with_cause(
            provider,
            provider_error_diagnostic(&cause),
            failure_aggregate(&failures),
            cause,
        ))
    } else {
        stream_recovery_failure_diagnostic().map(|(candidate, diagnostic)| {
            ReliableProviderTerminalFailure::new(
                ReliableProviderTerminalFailureKind::from_diagnostic_kind(diagnostic.kind),
                diagnostic.endpoint,
                failure_aggregate(&failures),
            )
            .with_stream_idle_timeout_secs(diagnostic.stream_idle_timeout_secs)
            .with_provider(candidate.as_deref().or(provider).unwrap_or_default())
        })
    }
    .map(anyhow::Error::new);
    match rejected_attempt_usage {
        Some(usage) => anyhow::Error::new(ReliableRejectedCompletionUsage::from_snapshot(
            usage,
            failures,
            terminal_failure,
        )),
        None => {
            terminal_failure.unwrap_or_else(|| anyhow::Error::msg(failure_aggregate(&failures)))
        }
    }
}

/// Optional wire carriers stay `Some` only when every contributing attempt
/// reported them. Mixed absences collapse to `None`; overflow / non-finite
/// sums also become `None`. Reported zero is preserved when unanimous.
pub(crate) fn merge_reported_usage_carriers(target: &mut TokenUsage, source: &TokenUsage) {
    target.reasoning_tokens =
        sum_unanimous_reported_u64(target.reasoning_tokens, source.reasoning_tokens);
    target.provider_total_tokens =
        sum_unanimous_reported_u64(target.provider_total_tokens, source.provider_total_tokens);
    target.provider_cost_usd =
        sum_unanimous_reported_f64(target.provider_cost_usd, source.provider_cost_usd);
}

fn sum_unanimous_reported_u64(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(a), Some(b)) => a.checked_add(b),
        _ => None,
    }
}

fn sum_unanimous_reported_f64(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (left, right) {
        (Some(a), Some(b)) => {
            let sum = a + b;
            sum.is_finite().then_some(sum)
        }
        _ => None,
    }
}

pub(crate) fn accumulate_usage(total: &mut Option<TokenUsage>, usage: Option<&TokenUsage>) {
    let Some(usage) = usage else {
        return;
    };
    match total {
        None => {
            *total = Some(TokenUsage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_input_tokens: usage.cached_input_tokens,
                // RejectedAttemptUsage adds cache writes separately for native limits.
                cache_creation_input_tokens: None,
                reasoning_tokens: usage.reasoning_tokens,
                provider_total_tokens: usage.provider_total_tokens,
                provider_cost_usd: usage.provider_cost_usd.filter(|cost| cost.is_finite()),
            });
        }
        Some(accumulated) => {
            for (target, value) in [
                (&mut accumulated.input_tokens, usage.input_tokens),
                (&mut accumulated.output_tokens, usage.output_tokens),
                (
                    &mut accumulated.cached_input_tokens,
                    usage.cached_input_tokens,
                ),
            ] {
                if let Some(value) = value {
                    // Preserve reported-zero: only missing (`None`) stays absent until
                    // a concrete count arrives.
                    *target = Some(target.unwrap_or(0).saturating_add(value));
                }
            }
            merge_reported_usage_carriers(accumulated, usage);
        }
    }
}

fn accumulate_cache_creation(total: &mut Option<u64>, tokens: Option<u64>) {
    if let Some(tokens) = tokens {
        *total = Some(total.unwrap_or(0).saturating_add(tokens));
    }
}

#[derive(Default)]
struct RejectedAttemptUsage {
    legacy: Option<TokenUsage>,
    additional_cache_creation: Option<u64>,
    includes_native_limit: bool,
}

impl RejectedAttemptUsage {
    fn record(&mut self, usage: Option<&TokenUsage>) {
        accumulate_usage(&mut self.legacy, usage);
        accumulate_cache_creation(
            &mut self.additional_cache_creation,
            usage.and_then(|usage| usage.cache_creation_input_tokens),
        );
    }

    fn into_usage(self) -> Option<TokenUsage> {
        let mut usage = self.legacy?;
        // Keep the legacy cap-free projection, including an existing streamed
        // refusal seed. Native-limit ladders also retain later cache writes.
        if self.includes_native_limit {
            accumulate_cache_creation(
                &mut usage.cache_creation_input_tokens,
                self.additional_cache_creation,
            );
        }
        Some(usage)
    }

    fn terminal_usage(self) -> Option<(TokenUsage, bool)> {
        let includes_native_limit = self.includes_native_limit;
        self.into_usage()
            .map(|usage| (usage, includes_native_limit))
            .or_else(|| accounted_rejected_attempt_usage().map(|usage| (usage, false)))
    }
}

fn record_anthropic_incomplete_usage(
    error: &anyhow::Error,
    rejected: &mut RejectedAttemptUsage,
) -> Option<bool> {
    let incomplete = crate::anthropic_incomplete_from_error(error);
    let is_limit = incomplete.is_some_and(|incomplete| {
        incomplete.reason == zeroclaw_api::model_provider::AnthropicIncompleteReason::OutputLimit
    });
    if !has_reliable_call_accounting() {
        let aggregate = rejected_usage_aggregate(error);
        if let Some(aggregate) = aggregate.filter(|rejected| rejected.includes_native_limit) {
            // Already-classified totals cover the whole inner ladder, even
            // when its actual terminal cause is unrelated to the cap.
            rejected.includes_native_limit = true;
            rejected.record(Some(&aggregate.usage));
        } else if is_limit {
            rejected.includes_native_limit = true;
            if let Some(usage) = crate::rejected_attempt_usage_from_error(error)
                && usage
                    .input_tokens
                    .zip(usage.output_tokens)
                    .is_some_and(|(i, o)| i.checked_add(o).is_some())
            {
                rejected.record(Some(usage));
            }
        }
    }
    incomplete.map(|incomplete| incomplete.recovery_eligible)
}

fn combine_response_usage(response: &mut ChatResponse, rejected: RejectedAttemptUsage) {
    let include_creation = rejected.includes_native_limit;
    let Some(prior_attempts) = rejected.into_usage() else {
        return;
    };
    let mut combined = Some(prior_attempts);
    accumulate_usage(&mut combined, response.usage.as_ref());
    if include_creation && let (Some(total), Some(accepted)) = (&mut combined, &response.usage) {
        accumulate_cache_creation(
            &mut total.cache_creation_input_tokens,
            accepted.cache_creation_input_tokens,
        );
    }
    response.usage = combined;
}

fn can_retry_after_context_trim(
    attempt: u32,
    retry_limit: u32,
    prior_failure: Option<&anyhow::Error>,
) -> bool {
    // Do not take a final-iteration continue that would leave an earlier
    // native cap as the terminal cause of the actual context failure.
    attempt < retry_limit
        || prior_failure
            .and_then(crate::anthropic_incomplete_from_error)
            .is_none()
}

enum ReliableModelProviderEntryProvider {
    Direct(Box<dyn ModelProvider>),
    Pinned(crate::model_pin::ModelPinnedProvider),
    #[cfg(test)]
    DispatchObservedPinned {
        pinned_model: String,
        provider: Box<dyn ModelProvider>,
    },
}

impl ReliableModelProviderEntryProvider {
    fn as_model_provider(&self) -> &dyn ModelProvider {
        match self {
            Self::Direct(provider) => provider.as_ref(),
            Self::Pinned(provider) => provider,
            #[cfg(test)]
            Self::DispatchObservedPinned { provider, .. } => provider.as_ref(),
        }
    }

    fn served_model<'a>(&'a self, requested_model: &'a str) -> &'a str {
        match self {
            Self::Direct(_) => requested_model,
            Self::Pinned(provider) => provider.pinned_model(),
            #[cfg(test)]
            Self::DispatchObservedPinned { pinned_model, .. } => pinned_model,
        }
    }
}

pub(crate) struct ReliableModelProviderEntry {
    display_name: String,
    /// Exact configured candidate identity used for fallback attribution.
    ///
    /// This deliberately differs from `display_name`: two aliases can share a
    /// provider family and model while still being distinct fallback candidates.
    candidate_name: String,
    cooldown_key: String,
    provider: ReliableModelProviderEntryProvider,
}

impl ReliableModelProviderEntry {
    pub(crate) fn new(
        display_name: impl Into<String>,
        cooldown_key: impl Into<String>,
        provider: Box<dyn ModelProvider>,
    ) -> Self {
        let display_name = display_name.into();
        Self {
            candidate_name: display_name.clone(),
            display_name,
            cooldown_key: cooldown_key.into(),
            provider: ReliableModelProviderEntryProvider::Direct(provider),
        }
    }

    pub(crate) fn new_with_candidate(
        display_name: impl Into<String>,
        cooldown_key: impl Into<String>,
        candidate_name: impl Into<String>,
        provider: Box<dyn ModelProvider>,
    ) -> Self {
        Self {
            display_name: display_name.into(),
            candidate_name: candidate_name.into(),
            cooldown_key: cooldown_key.into(),
            provider: ReliableModelProviderEntryProvider::Direct(provider),
        }
    }

    /// Build an entry that serves `pinned_model` regardless of the requested
    /// model. The [`crate::model_pin::ModelPinnedProvider`] wrapper is the
    /// source of truth for the pinned model; this entry reads it from the
    /// wrapper at use-time.
    pub(crate) fn new_pinned(
        display_name: impl Into<String>,
        cooldown_key: impl Into<String>,
        alias: &str,
        pinned_model: &str,
        inner: Box<dyn ModelProvider>,
    ) -> Self {
        let cooldown_key = cooldown_key.into();
        Self {
            display_name: display_name.into(),
            candidate_name: cooldown_key.clone(),
            cooldown_key,
            provider: ReliableModelProviderEntryProvider::Pinned(
                crate::model_pin::ModelPinnedProvider::builder(alias)
                    .pinned_model(pinned_model)
                    .inner(inner)
                    .build(),
            ),
        }
    }

    /// Build a test-only pinned entry whose provider observes Reliable's dispatch argument.
    #[cfg(test)]
    fn new_dispatch_observed_pinned(
        display_name: impl Into<String>,
        cooldown_key: impl Into<String>,
        pinned_model: impl Into<String>,
        provider: Box<dyn ModelProvider>,
    ) -> Self {
        let cooldown_key = cooldown_key.into();
        Self {
            display_name: display_name.into(),
            candidate_name: cooldown_key.clone(),
            cooldown_key,
            provider: ReliableModelProviderEntryProvider::DispatchObservedPinned {
                pinned_model: pinned_model.into(),
                provider,
            },
        }
    }

    /// Model this entry serves for `requested_model`: the pinned model when
    /// the entry is model-pinned, otherwise the requested model unchanged.
    fn served_model<'a>(&'a self, requested_model: &'a str) -> &'a str {
        self.provider.served_model(requested_model)
    }

    fn candidate_name(&self) -> &str {
        &self.candidate_name
    }

    fn provider(&self) -> &dyn ModelProvider {
        self.provider.as_model_provider()
    }
}

/// ModelProvider wrapper with retry + auth-key rotation. The model_provider Vec exists
/// for tests to exercise multi-provider failover; production wiring always
/// passes a single primary. Per-model failover chains are also test-only —
/// the schema no longer surfaces them.
pub struct ReliableModelProvider {
    /// `[providers.models.<family>.<alias>]` config-key alias.
    alias: String,
    recovery_owner: Arc<RecoveryOwner>,
    cap_route_owner: CapRouteOwner,
    model_providers: Vec<ReliableModelProviderEntry>,
    max_retries: u32,
    base_backoff_ms: u64,
    /// Extra API keys for rotation (index tracks round-robin position).
    api_keys: Vec<String>,
    key_index: AtomicUsize,
    /// Per-model failover chains. Test-only: model_name → [alt1, alt2, ...].
    model_fallbacks: HashMap<String, Vec<String>>,
    /// Transient provider cooldowns after retryable rate limits.
    /// Source of truth: live provider 429 / Retry-After evidence observed by
    /// this wrapper. It is intentionally in-memory and per wrapper instance.
    rate_limit_cooldowns: Mutex<HashMap<String, Instant>>,
}

impl ReliableModelProvider {
    pub fn new(
        alias: &str,
        model_providers: Vec<(String, Box<dyn ModelProvider>)>,
        max_retries: u32,
        base_backoff_ms: u64,
    ) -> Self {
        let model_providers = model_providers
            .into_iter()
            .map(|(display_name, provider)| {
                ReliableModelProviderEntry::new(display_name.clone(), display_name, provider)
            })
            .collect();

        Self::new_with_entries(alias, model_providers, max_retries, base_backoff_ms)
    }

    pub(crate) fn new_with_entries(
        alias: &str,
        model_providers: Vec<ReliableModelProviderEntry>,
        max_retries: u32,
        base_backoff_ms: u64,
    ) -> Self {
        Self {
            alias: alias.to_string(),
            recovery_owner: Arc::new(RecoveryOwner),
            cap_route_owner: CapRouteOwner::default(),
            model_providers,
            max_retries,
            base_backoff_ms: base_backoff_ms.max(50),
            api_keys: Vec::new(),
            key_index: AtomicUsize::new(0),
            model_fallbacks: HashMap::new(),
            rate_limit_cooldowns: Mutex::new(HashMap::new()),
        }
    }

    /// Build a provider whose entries mirror `push_pinned_entries`: every entry
    /// shares ONE `cooldown_key` (the `<family>.<alias>` reference) and differs
    /// only in its pinned model, exactly as a `fallback_models` list produces.
    ///
    /// Exposed for cross-crate regressions that need the same-alias
    /// pinned-model failover shape; the production builder reaches
    /// `new_pinned` directly.
    #[doc(hidden)]
    pub fn new_pinned_for_test(
        alias: &str,
        entries: Vec<(&str, &str, &str, std::sync::Arc<dyn ModelProvider>)>,
        max_retries: u32,
        base_backoff_ms: u64,
    ) -> Self {
        let model_providers = entries
            .into_iter()
            .map(|(cooldown_key, provider_alias, pinned_model, inner)| {
                ReliableModelProviderEntry::new_pinned(
                    cooldown_key,
                    cooldown_key,
                    provider_alias,
                    pinned_model,
                    Box::new(inner),
                )
            })
            .collect();
        Self::new_with_entries(alias, model_providers, max_retries, base_backoff_ms)
    }
    /// Set additional API keys for round-robin rotation on rate-limit errors.
    pub fn with_api_keys(mut self, keys: Vec<String>) -> Self {
        self.api_keys = keys;
        self
    }

    #[cfg(test)]
    pub fn with_model_fallbacks(mut self, fallbacks: HashMap<String, Vec<String>>) -> Self {
        self.model_fallbacks = fallbacks;
        self
    }

    /// Build the list of models to try: [original, alt1, alt2, ...]
    fn model_chain<'a>(&'a self, model: &'a str) -> Vec<&'a str> {
        let mut chain = vec![model];
        if let Some(fallbacks) = self.model_fallbacks.get(model) {
            chain.extend(fallbacks.iter().map(|s| s.as_str()));
        }
        chain
    }

    /// Advance to the next API key and return it, or None if no extra keys configured.
    fn rotate_key(&self) -> Option<&str> {
        if self.api_keys.is_empty() {
            return None;
        }
        let idx = self.key_index.fetch_add(1, Ordering::Relaxed) % self.api_keys.len();
        Some(&self.api_keys[idx])
    }

    /// Compute backoff duration, respecting Retry-After if present.
    fn compute_backoff(&self, base: u64, err: &anyhow::Error) -> u64 {
        if let Some(retry_after) = parse_retry_after_ms(err) {
            // Use Retry-After but cap at 30s to avoid indefinite waits
            retry_after.min(30_000).max(base)
        } else if is_overloaded(err) {
            // Overload sheds arrive without a Retry-After; an immediate
            // re-send lands back in the same shed window, so hold at least
            // the floor. Growth across attempts stays the loop's doubling.
            base.max(Self::OVERLOAD_BACKOFF_FLOOR_MS)
        } else {
            base
        }
    }

    fn configured_provider_identity(&self) -> Option<&str> {
        self.model_providers
            .first()
            .map(ReliableModelProviderEntry::candidate_name)
            .filter(|provider| !provider.is_empty())
    }

    fn provider_allowed_for_turn(entry: &ReliableModelProviderEntry) -> bool {
        provider_ref_allowed_for_turn(entry.candidate_name())
    }

    fn eligible_provider_count(&self) -> usize {
        self.model_providers
            .iter()
            .filter(|entry| Self::provider_allowed_for_turn(entry))
            .count()
    }

    fn log_provider_policy_skip(entry: &ReliableModelProviderEntry) {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "model_provider": entry.candidate_name(),
                    "reason": "effort_routing_policy",
                })),
            "Skipping model_provider outside the turn routing policy"
        );
    }

    /// Default cooldown after a retryable 429 when Retry-After is absent.
    const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(10);

    /// Upper bound on a cooldown taken from a quota's stated reset time.
    /// Long enough for a rolling five-hour subscription window, short
    /// enough that a wrong or stale value cannot sideline a provider for days.
    const STATED_RESET_COOLDOWN_CAP: Duration = Duration::from_secs(6 * 60 * 60);

    /// Minimum wait between attempts after an overload when no Retry-After
    /// is parsed. Overload sheds typically outlast one round trip.
    const OVERLOAD_BACKOFF_FLOOR_MS: u64 = 2_000;

    /// Returns whether a cooldown is active and prunes expired cooldowns.
    fn provider_cooldown_active(&self, cooldown_key: &str) -> bool {
        let now = Instant::now();
        let mut cooldowns = self
            .rate_limit_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match cooldowns.get(cooldown_key).copied() {
            Some(deadline) if now < deadline => true,
            Some(_) => {
                cooldowns.remove(cooldown_key);
                false
            }
            None => false,
        }
    }

    fn provider_should_skip_for_cooldown(&self, entry: &ReliableModelProviderEntry) -> bool {
        self.eligible_provider_count() > 1 && self.provider_cooldown_active(&entry.cooldown_key)
    }

    /// Atomically checks whether another distinct provider candidate remains
    /// reachable after cooling down `entry` for `later_model_slot` and
    /// `entry_index`.
    /// If one remains, or `err` states when the quota resets, inserts
    /// `entry.cooldown_key`'s cooldown under the same lock acquisition, logs
    /// it, and returns `true`. A stated reset marks an exhausted quota window
    /// that retrying in place cannot outlast, even on the last candidate.
    /// Otherwise leaves `entry.cooldown_key` uncooled and returns `false` so
    /// the caller falls through to backoff/retry instead of immediately
    /// aborting or cooling down the last usable provider.
    fn cool_down_if_fallback_remains(
        &self,
        later_model_slot: bool,
        entry_index: usize,
        entry: &ReliableModelProviderEntry,
        model: &str,
        err: &anyhow::Error,
        terminal_provider_keys: &HashSet<String>,
    ) -> bool {
        let cooldown = Self::rate_limit_cooldown_duration(err);
        let quota_reset_stated = parse_stated_reset_ms(err).is_some();
        let now = Instant::now();
        let cooled_down = {
            let mut cooldowns = self
                .rate_limit_cooldowns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let has_fallback = self.model_providers.iter().enumerate().any(|(idx, other)| {
                if !((idx > entry_index || later_model_slot)
                    && other.cooldown_key != entry.cooldown_key
                    && Self::provider_allowed_for_turn(other)
                    && !terminal_provider_keys.contains(&other.cooldown_key))
                {
                    return false;
                }
                match cooldowns.get(&other.cooldown_key).copied() {
                    Some(deadline) if now < deadline => false,
                    Some(_) => {
                        cooldowns.remove(&other.cooldown_key);
                        true
                    }
                    None => true,
                }
            });
            if has_fallback || quota_reset_stated {
                cooldowns.insert(entry.cooldown_key.clone(), now + cooldown);
                true
            } else {
                false
            }
        };
        if cooled_down {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "model_provider": entry.display_name,
                        "model": model,
                        "cooldown_ms": cooldown.as_millis(),
                    })),
                "ModelProvider rate-limited; trying next provider"
            );
        }
        cooled_down
    }

    /// Admit an entry with its configured retry budget, except for this
    /// owner's exact stream-failed entry, which is skipped to avoid replaying
    /// it. Image replacement and semantic-empty (with budget) each permit one atomic
    /// non-stream attempt. A typed connect failure and the single-candidate
    /// case instead carry the full configured budget. An explicit one-attempt
    /// grant takes precedence when these exceptions overlap.
    fn effective_retry_limit(
        &self,
        model_slot: usize,
        entry_index: usize,
        has_other_candidate: bool,
    ) -> Option<u32> {
        let max_retries = self.max_retries;
        RELIABLE_CALL_ACCOUNTING
            .try_with(|accounting| {
                let mut accounting = accounting.lock();
                let failed_selection = accounting.stream_resume_after.iter().position(|failed| {
                    Arc::ptr_eq(&self.recovery_owner, &failed.owner)
                        && model_slot == failed.model_slot
                        && entry_index == failed.entry_index
                });
                let exact_failed_entry = failed_selection.is_some();
                // Connect-failed is a transport fact, not an error-text
                // reading: the flag is set only when the recorded failure
                // carries `StreamError::ConnectFailed`, which adapters emit
                // at the send site on a transport-reported connect failure.
                // A provider's own error text (an SSE error frame on an
                // accepted 200 response, an API error body) never grants
                // this; unknown provenance keeps the skip.
                let connect_failed = accounting.stream_recovery_connect_failed;
                let decision = Self::stream_recovery_decision(
                    max_retries,
                    exact_failed_entry,
                    connect_failed,
                    accounting.stream_recovery_semantic_empty_permission,
                    accounting.stream_recovery_image_replacement_permission,
                    has_other_candidate,
                );
                match decision {
                    RetryDecision::Admit(limit) => {
                        if exact_failed_entry {
                            // Consume one-shot recovery grants so each fires at
                            // most once. Clearing this owner's resume marker merges the
                            // single-candidate and connect-failed grants into
                            // an explicit one-attempt recovery when more than
                            // one applies, and keeps connect-failed from firing
                            // twice in one call. The next candidate keeps its
                            // own ordinary budget.
                            accounting.stream_recovery_semantic_empty_permission = false;
                            accounting.stream_recovery_image_replacement_permission = false;
                            if (!has_other_candidate || connect_failed)
                                && let Some(index) = failed_selection
                            {
                                accounting.stream_resume_after.remove(index);
                            }
                        }
                        Some(limit)
                    }
                    RetryDecision::Skip => None,
                }
            })
            .unwrap_or(Some(max_retries))
    }

    fn stream_recovery_selection(&self) -> Option<(usize, usize)> {
        RELIABLE_CALL_ACCOUNTING
            .try_with(|accounting| {
                accounting
                    .lock()
                    .stream_resume_after
                    .iter()
                    .find(|failed| Arc::ptr_eq(&self.recovery_owner, &failed.owner))
                    .map(|failed| (failed.model_slot, failed.entry_index))
            })
            .ok()
            .flatten()
    }

    /// Pure retry policy for a single entry: precedence is encoded in this
    /// `match` so each recovery mode is an explicit, independently testable
    /// decision rather than a branch in an if-chain. Stateful one-shot
    /// consumption lives in [`Self::effective_retry_limit`], not here.
    fn stream_recovery_decision(
        max_retries: u32,
        exact_failed_entry: bool,
        connect_failed: bool,
        semantic_empty_permission: bool,
        image_replacement_permission: bool,
        has_other_candidate: bool,
    ) -> RetryDecision {
        if !exact_failed_entry {
            return RetryDecision::Admit(max_retries);
        }
        // Explicit one-attempt recovery wins when exceptions overlap. See
        // `effective_retry_limit` for the merged one-shot consumption.
        if image_replacement_permission || (max_retries > 0 && semantic_empty_permission) {
            return RetryDecision::Admit(0);
        }
        // Connect failure on the stream send: the exception matches the
        // non-streaming retry loop, which already retries connect failures
        // on the same entry; the redirect limit on the variant applies
        // equally to both paths. The grant carries the configured budget
        // even when another candidate exists (a zero budget still means
        // exactly one attempt).
        if connect_failed {
            return RetryDecision::Admit(max_retries);
        }
        // Single-candidate stream failure: no alternative entry exists, so a
        // non-stream retry of the same entry is recovery, not replay, and it
        // carries the configured budget (a zero budget still means exactly
        // one attempt). Semantic-empty keeps its single-attempt grant.
        if !has_other_candidate {
            return RetryDecision::Admit(max_retries);
        }
        RetryDecision::Skip
    }

    fn record_cooldown_skip_failure(failures: &mut FailureEvents, max_attempts: u32) {
        let diagnostic = ProviderErrorDiagnostic::classified(
            "rate_limited",
            "cooldown",
            "wait for provider cooldown or switch provider",
            None,
        );
        push_failure(
            failures,
            0,
            max_attempts,
            "rate_limit_cooldown",
            Some(&diagnostic),
        );
    }

    fn log_cooldown_skip(&self, provider_name: &str, model: &str) {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "model_provider": provider_name,
                    "model": model,
                })
            ),
            "Skipping model_provider during rate-limit cooldown"
        );
    }

    fn rate_limit_cooldown_duration(err: &anyhow::Error) -> Duration {
        // A quota that says when it resets is out until then: re-trying it on
        // every call before that only adds a refused round trip and latency.
        parse_stated_reset_ms(err)
            .map(|ms| Duration::from_millis(ms).min(Self::STATED_RESET_COOLDOWN_CAP))
            .or_else(|| parse_retry_after_ms(err).map(|ms| Duration::from_millis(ms.min(60_000))))
            .unwrap_or(Self::RATE_LIMIT_COOLDOWN)
    }

    fn set_rate_limit_cooldown(&self, cooldown_key: &str, err: &anyhow::Error) -> Duration {
        let cooldown = Self::rate_limit_cooldown_duration(err);

        let mut cooldowns = self
            .rate_limit_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cooldowns.insert(cooldown_key.to_string(), Instant::now() + cooldown);
        cooldown
    }

    fn cool_down_rate_limited_provider(
        &self,
        entry: &ReliableModelProviderEntry,
        model: &str,
        err: &anyhow::Error,
    ) -> Duration {
        let cooldown = self.set_rate_limit_cooldown(&entry.cooldown_key, err);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "model_provider": entry.display_name,
                    "model": model,
                    "cooldown_ms": cooldown.as_millis(),
                })
            ),
            "ModelProvider rate-limited; trying next provider"
        );
        cooldown
    }

    /// Shared tail of the empty-completion retry path used by every chat method:
    /// record the empty attempt, warn, sleep the current backoff, then double it
    /// (capped). The caller owns the response-shape check and either retries
    /// or records its final failed attempt. See [`is_empty_completion`].
    async fn backoff_after_empty_completion(
        &self,
        failures: &mut FailureEvents,
        provider_name: &str,
        model: &str,
        attempt: u32,
        backoff_ms: &mut u64,
    ) {
        self.record_empty_completion_failure(failures, provider_name, model, attempt, true);
        tokio::time::sleep(Duration::from_millis(*backoff_ms)).await;
        *backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
    }

    /// Record an invalid but HTTP-successful provider response. The retry
    /// loops use this as an ordinary failure so that exhaustion advances to
    /// fallback instead of returning a successful blank turn.
    fn record_empty_completion_failure(
        &self,
        failures: &mut FailureEvents,
        provider_name: &str,
        model: &str,
        attempt: u32,
        retrying: bool,
    ) {
        push_failure(
            failures,
            attempt + 1,
            self.max_retries + 1,
            "empty_response",
            None,
        );
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "model_provider": provider_name,
                    "model": model,
                    "attempt": attempt + 1,
                    "retrying": retrying,
                })),
            if retrying {
                "Empty completion; retrying"
            } else {
                "Empty completion; retries exhausted"
            }
        );
    }
}

impl ReliableModelProvider {
    async fn chat_inner(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: Option<&zeroclaw_api::model_provider::GenerationAttemptBudget>,
    ) -> anyhow::Result<ChatResponse> {
        mark_current_dispatch_composite();
        let models = self.model_chain(model);
        let cap_mode = cap_recovery_current();
        let witnessed = match cap_mode.as_ref() {
            Some(CapRecovery::Witnessed(cursor)) => Some(cursor),
            _ => None,
        };
        let cap_selection = if let Some(cursor) = witnessed {
            let Some(CapRouteStep::Reliable {
                owner,
                model_slot,
                entry_index,
                requested,
                current,
                served,
                candidate,
                sole,
            }) = cursor.step()
            else {
                return Err(cursor.mismatch());
            };
            if !owner.matches(&self.cap_route_owner)
                || requested != model
                || models
                    .get(*model_slot)
                    .is_none_or(|actual| actual != current)
                || self.model_providers.get(*entry_index).is_none_or(|entry| {
                    entry.served_model(current) != served || entry.candidate_name() != candidate
                })
            {
                return Err(cursor.mismatch());
            }
            let still_sole =
                cursor.sole && *sole && models.len() == 1 && self.eligible_provider_count() == 1;
            Some((
                (*model_slot, *entry_index),
                still_sole,
                cursor.has_reliable_child(),
            ))
        } else {
            None
        };
        if cap_mode.is_some() {
            mark_cap_walk();
        }
        let mut failures = FailureEvents::default();
        let mut streamed_refusal = cap_mode
            .is_none()
            .then(take_stream_refusal_recovery)
            .flatten();
        let mut refusal_seen = streamed_refusal.clone();
        let mut final_cause_is_semantic_empty =
            cap_mode.is_none() && stream_recovery_was_semantic_empty();
        let mut terminal_provider_keys = stream_recovery_terminal_provider_keys();
        let mut effective_messages = request.messages.to_vec();
        let mut context_truncated = false;
        let mut rejected_attempt_usage = RejectedAttemptUsage {
            legacy: streamed_refusal
                .as_ref()
                .and_then(|refusal| refusal.usage.as_deref().cloned()),
            ..Default::default()
        };
        // A cap walk keeps its witnessed origin instead of the ordinary
        // stream-recovery seed. Later failures replace both cause and owner.
        let stream_seed = cap_mode.is_none();
        let (mut final_cause_provider, mut final_cause) = stream_recovery_terminal_cause()
            .filter(|(_, cause)| stream_seed && crate::model_refusal_from_error(cause).is_some())
            .map(|(candidate, cause)| (candidate, Some(cause)))
            .or_else(|| {
                witnessed.map(|cursor| {
                    (
                        Some(cursor.origin().0.to_owned()),
                        Some(anyhow::Error::new(cursor.origin().1.clone())),
                    )
                })
            })
            .unwrap_or_else(|| {
                (
                    streamed_refusal
                        .as_ref()
                        .and_then(|refusal| refusal.attempted_candidate.clone())
                        .or_else(|| stream_seed.then(stream_recovery_failed_candidate).flatten()),
                    streamed_refusal.as_ref().cloned().map(anyhow::Error::new),
                )
            });
        rejected_attempt_usage.includes_native_limit = final_cause
            .as_ref()
            .is_some_and(|cause| crate::anthropic_incomplete_from_error(cause).is_some());

        let has_other_candidate = models.len().saturating_mul(self.eligible_provider_count()) > 1;

        for (model_slot, current_model) in models.iter().enumerate() {
            for (entry_index, entry) in self.model_providers.iter().enumerate() {
                if budget.is_some_and(|budget| budget.remaining() == 0) {
                    return Err(crate::bounded::exhausted(provider_exhausted(
                        reliable_terminal_error_with_cause(
                            final_cause_provider
                                .as_deref()
                                .or_else(|| self.configured_provider_identity()),
                            failures,
                            rejected_attempt_usage,
                            final_cause_is_semantic_empty,
                            final_cause,
                        ),
                    )));
                }
                if !Self::provider_allowed_for_turn(entry) {
                    Self::log_provider_policy_skip(entry);
                    continue;
                }
                let skip_streamed_refusal = streamed_refusal.as_ref().is_some_and(|refusal| {
                    if let Some(selection) = self.stream_recovery_selection() {
                        return selection == (model_slot, entry_index);
                    }
                    refusal.requested_model == *current_model
                        && model_slot == 0
                        && refusal.attempted_candidate_index.map_or_else(
                            || {
                                refusal
                                    .attempted_candidate
                                    .as_deref()
                                    .map_or(entry_index == 0, |candidate| {
                                        candidate == entry.candidate_name()
                                    })
                            },
                            |index| index == entry_index,
                        )
                });
                if skip_streamed_refusal {
                    streamed_refusal = None;
                    continue;
                }
                let key = (model_slot, entry_index);
                let mut child_mode = cap_mode.as_ref().map(|_| CapRecovery::Fresh);
                let retry_limit = if let Some((selected, sole, delegated)) = cap_selection {
                    if key < selected || (key == selected && !sole && !delegated) {
                        continue;
                    }
                    if key == selected {
                        let Some(cursor) = witnessed else { continue };
                        let mut child = cursor.clone().next();
                        child.sole = sole;
                        child_mode = Some(CapRecovery::Witnessed(child));
                        if delegated { 0 } else { self.max_retries }
                    } else {
                        self.max_retries
                    }
                } else if cap_mode.is_some() {
                    self.max_retries
                } else {
                    let Some(limit) =
                        self.effective_retry_limit(model_slot, entry_index, has_other_candidate)
                    else {
                        continue;
                    };
                    limit
                };
                if terminal_provider_keys.contains(&entry.cooldown_key)
                    || (cap_mode.is_some() && cap_walk_excludes(&entry.cooldown_key))
                {
                    continue;
                }
                let provider_name = entry.display_name.as_str();
                let served_model = entry.served_model(current_model);
                if self.provider_should_skip_for_cooldown(entry) {
                    self.log_cooldown_skip(provider_name, served_model);
                    Self::record_cooldown_skip_failure(&mut failures, self.max_retries + 1);
                    continue;
                }

                let mut backoff_ms = self.base_backoff_ms;
                let mut last_error_detail: Option<String> = None;
                let mut last_diagnostic: Option<ProviderErrorDiagnostic> = None;

                for attempt in 0..=retry_limit {
                    if budget.is_some_and(|budget| budget.remaining() == 0) {
                        return Err(crate::bounded::exhausted(provider_exhausted(
                            reliable_terminal_error_with_cause(
                                final_cause_provider
                                    .as_deref()
                                    .or_else(|| self.configured_provider_identity()),
                                failures,
                                rejected_attempt_usage,
                                final_cause_is_semantic_empty,
                                final_cause,
                            ),
                        )));
                    }
                    commit_safeguard_fallback(None);
                    let req = ChatRequest {
                        messages: &effective_messages,
                        tools: request.tools,
                        thinking_level: request.thinking_level,
                        thinking: request.thinking,
                    };
                    let dispatch_model = if matches!(child_mode, Some(CapRecovery::Witnessed(_))) {
                        served_model
                    } else {
                        current_model
                    };
                    let (result, actual) = cap_recovery_branch(
                        child_mode.clone(),
                        with_exact_dispatch_route(
                            entry.cooldown_key.clone(),
                            served_model.to_string(),
                            async {
                                let dispatch = ProviderDispatch::from_ref(entry.provider());
                                match budget {
                                    Some(budget) => {
                                        dispatch
                                            .chat_with_attempt_budget(
                                                req,
                                                dispatch_model,
                                                temperature,
                                                policy,
                                                budget,
                                            )
                                            .await
                                    }
                                    None => {
                                        dispatch
                                            .chat_with_tool_round_policy(
                                                req,
                                                dispatch_model,
                                                temperature,
                                                policy,
                                            )
                                            .await
                                    }
                                }
                            },
                        ),
                    )
                    .await;
                    if cap_mode.is_some() && actual.is_none() {
                        if let Err(error) = result
                            && error.downcast_ref::<CapRouteMismatch>().is_some()
                        {
                            return Err(error);
                        }
                        break;
                    }
                    let actual_provider = actual.as_ref().map_or_else(
                        || entry.candidate_name(),
                        |attempt| attempt.provider.as_str(),
                    );
                    match result {
                        Ok(mut resp) => {
                            if is_empty_completion(&resp) {
                                if budget.is_some() {
                                    final_cause_is_semantic_empty = true;
                                    final_cause_provider = Some(entry.candidate_name().to_string());
                                }
                                if let Some(usage) = resp.usage.clone()
                                    && !has_reliable_call_accounting()
                                {
                                    rejected_attempt_usage.record(Some(&usage));
                                }
                                if attempt < retry_limit
                                    && budget.is_none_or(|budget| budget.remaining() > 0)
                                {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                break;
                            }
                            if !has_reliable_call_accounting() {
                                combine_response_usage(&mut resp, rejected_attempt_usage);
                            }
                            if let Some(actual) = actual {
                                let diverged = cap_selection.map_or(
                                    model_slot != 0 || entry_index != 0,
                                    |(selected, _, _)| key != selected,
                                );
                                record_refusal_rescue(&refusal_seen, model, &actual.model);
                                record_cap_accepted(
                                    actual,
                                    witnessed,
                                    self.configured_provider_identity().unwrap_or_default(),
                                    model,
                                    diverged,
                                );
                                return Ok(resp);
                            }
                            if attempt > 0
                                || served_model != model
                                || model_slot != 0
                                || entry_index != 0
                                || context_truncated
                                || self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    != Some(provider_name)
                            {
                                ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"model_provider": provider_name, "model": served_model, "attempt": attempt, "original_model": model, "context_truncated": context_truncated})), "ModelProvider recovered (failover/retry)");
                                let primary = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.candidate_name())
                                    .unwrap_or("");
                                let primary_provider = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    .unwrap_or("");
                                let fallback_record = ProviderFallbackRecord::new_if_true_fallback(
                                    primary_provider,
                                    model,
                                    provider_name,
                                    served_model,
                                    model_slot != 0 || entry_index != 0,
                                    primary,
                                    entry.candidate_name(),
                                );
                                record_successful_provider_fallback(fallback_record.as_ref());
                                record_accepted_attempt(
                                    entry,
                                    current_model,
                                    fallback_record
                                        .as_ref()
                                        .map(ProviderFallbackRecord::attribution),
                                );
                            } else {
                                record_successful_provider_fallback(None);
                                record_accepted_attempt(entry, current_model, None);
                            }
                            record_refusal_rescue(&refusal_seen, model, served_model);
                            return Ok(resp);
                        }
                        Err(e) => {
                            if budget.is_some()
                                && (e.is::<zeroclaw_api::model_provider::BoundedChatUnsupported>() || e.chain().any(|source| source.is::<zeroclaw_api::model_provider::BoundedChatUnsupported>()))
                            {
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }
                            if budget.is_some() && (e.is::<zeroclaw_api::model_provider::GenerationAttemptBudgetExhausted>() || e.chain().any(|source| source.is::<zeroclaw_api::model_provider::GenerationAttemptBudgetExhausted>())) {
                                return Err(crate::bounded::exhausted(provider_exhausted(reliable_terminal_error_with_cause(
                                    Some(entry.candidate_name()), failures, rejected_attempt_usage,
                                    false, Some(e),
                                ))));
                            }
                            if e.downcast_ref::<CapRouteMismatch>().is_some() {
                                return Err(e);
                            }
                            if let Some(recoverable) =
                                record_anthropic_incomplete_usage(&e, &mut rejected_attempt_usage)
                            {
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    retry_limit + 1,
                                    "anthropic_incomplete",
                                    None,
                                );
                                if !recoverable {
                                    return Err(reliable_terminal_error_with_cause(
                                        Some(actual_provider),
                                        failures,
                                        rejected_attempt_usage,
                                        false,
                                        Some(e),
                                    ));
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(actual_provider.to_owned());
                                final_cause_is_semantic_empty = false;
                                break;
                            }
                            remember_refusal(&mut refusal_seen, &mut rejected_attempt_usage, &e);
                            if actual.as_ref().is_some_and(|attempt| attempt.delegated) {
                                final_cause_is_semantic_empty =
                                    is_replayable_semantic_empty_error(&e);
                                final_cause_provider = Some(actual_provider.to_owned());
                                final_cause = Some(e);
                                break;
                            }
                            if is_replayable_semantic_empty_error(&e) {
                                if budget.is_some() {
                                    final_cause_is_semantic_empty = true;
                                    final_cause_provider = Some(entry.candidate_name().to_string());
                                }
                                if attempt < retry_limit
                                    && budget.is_none_or(|budget| budget.remaining() > 0)
                                {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                break;
                            }
                            final_cause_is_semantic_empty = false;
                            // Context window exceeded: truncate history and retry
                            if is_context_window_exceeded(&e)
                                && !is_non_retryable(&e)
                                && !context_truncated
                                && (cap_mode.is_none() || attempt < retry_limit)
                                && can_retry_after_context_trim(
                                    attempt,
                                    retry_limit,
                                    final_cause.as_ref(),
                                )
                            {
                                let diagnostic = provider_error_diagnostic(&e);
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    self.max_retries + 1,
                                    "context_window",
                                    Some(&diagnostic),
                                );
                                let dropped = truncate_for_context(&mut effective_messages);
                                if dropped > 0 {
                                    record_provider_context_truncation();
                                    context_truncated = true;
                                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": provider_name, "model": served_model, "dropped": dropped, "remaining": effective_messages.len()})), "Context window exceeded; truncated history and retrying");
                                    final_cause = Some(e);
                                    final_cause_provider = Some(entry.candidate_name().to_string());
                                    continue; // Retry with truncated messages (counts as an attempt)
                                }
                                // No complete older turn can be removed safely.
                                let truncation_limit =
                                    context_truncation_limit(&effective_messages);
                                let context_error = context_failure_aggregate(
                                    &format!(
                                        "Request exceeds model context window and cannot be reduced without \
                                         breaking message/tool pairing ({truncation_limit}). Try using a model \
                                         with a larger context window, reducing the number of tools/skills, or \
                                         enabling compact_context in config."
                                    ),
                                    &failures,
                                );
                                return Err(reliable_terminal_error_with_cause(
                                    Some(entry.candidate_name()),
                                    failures,
                                    rejected_attempt_usage,
                                    false,
                                    Some(e),
                                )
                                .context(context_error));
                            }

                            let AttemptFailureSignals {
                                non_retryable,
                                typed_terminal,
                                rate_limited,
                                non_retryable_rate_limit,
                            } = attempt_failure_signals(&e);
                            let failure_reason = failure_reason(rate_limited, non_retryable);
                            let error_detail = compact_error_detail(&e);
                            let diagnostic = provider_error_diagnostic(&e);
                            last_error_detail = Some(error_detail.clone());
                            last_diagnostic = Some(diagnostic.clone());

                            push_failure(
                                &mut failures,
                                attempt + 1,
                                self.max_retries + 1,
                                failure_reason,
                                Some(&diagnostic),
                            );

                            if rate_limited
                                && !non_retryable_rate_limit
                                && let Some(new_key) = self.rotate_key()
                            {
                                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": provider_name, "error": error_detail})), &format!("Rate limited; key rotation selected key ending ...{} \
                                     but cannot apply (ModelProvider trait has no set_api_key). \
                                     Retrying with original key.", api_key_tail(new_key)));
                            }

                            if non_retryable {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_failure_attrs(
                                            provider_name,
                                            served_model,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "Non-retryable error, moving on"
                                );
                                if typed_terminal {
                                    terminal_provider_keys.insert(entry.cooldown_key.clone());
                                    if cap_mode.is_some() {
                                        exclude_for_cap_walk(&entry.cooldown_key);
                                    }
                                }
                                // A quota refusal that states its reset time
                                // keeps the provider out until then, not only
                                // for this call.
                                if rate_limited
                                    && self.model_providers.len() > 1
                                    && parse_stated_reset_ms(&e).is_some()
                                {
                                    self.cool_down_rate_limited_provider(entry, served_model, &e);
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if rate_limited
                                && self.cool_down_if_fallback_remains(
                                    model_slot + 1 < models.len(),
                                    entry_index,
                                    entry,
                                    served_model,
                                    &e,
                                    &terminal_provider_keys,
                                )
                            {
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if attempt < retry_limit
                                && budget.is_none_or(|budget| budget.remaining() > 0)
                            {
                                let wait = self.compute_backoff(backoff_ms, &e);
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_retry_attrs(
                                            provider_name,
                                            served_model,
                                            attempt + 1,
                                            wait,
                                            failure_reason,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "ModelProvider call failed, retrying"
                                );
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                                backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
                            }
                            final_cause = Some(e);
                            final_cause_provider = Some(entry.candidate_name().to_string());
                        }
                    }
                }

                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(provider_exhausted_attrs(
                            provider_name,
                            served_model,
                            last_error_detail.as_deref(),
                            last_diagnostic.as_ref(),
                        )),
                    "Exhausted retries, trying next model_provider/model"
                );
            }

            if *current_model != model {
                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"original_model": model, "fallback_model": *current_model})), "Model fallback exhausted all model_providers, trying next fallback model");
            }
        }

        let error = provider_exhausted(reliable_terminal_error_with_cause(
            final_cause_provider
                .as_deref()
                .or_else(|| self.configured_provider_identity()),
            failures,
            rejected_attempt_usage,
            final_cause_is_semantic_empty,
            final_cause,
        ));
        Err(if budget.is_some_and(|budget| budget.remaining() == 0) {
            crate::bounded::exhausted(error)
        } else {
            error
        })
    }
}

#[async_trait]
impl ModelProvider for ReliableModelProvider {
    fn supports_forced_tool_choice(&self, model: &str) -> bool {
        self.eligible_provider_count() > 0
            && self.model_chain(model).iter().all(|model| {
                self.model_providers
                    .iter()
                    .filter(|entry| Self::provider_allowed_for_turn(entry))
                    .all(|entry| {
                        entry
                            .provider()
                            .supports_forced_tool_choice(entry.served_model(model))
                    })
            })
    }

    fn has_stable_request_identity(&self, model: &str) -> bool {
        if self.model_providers.len() != 1
            || self
                .model_fallbacks
                .get(model)
                .is_some_and(|fallbacks| !fallbacks.is_empty())
        {
            return false;
        }

        self.model_providers
            .first()
            .is_some_and(|entry| entry.provider().has_stable_request_identity(model))
    }

    fn supports_exact_request_replay(&self, request: ChatRequest<'_>, model: &str) -> bool {
        if self.max_retries != 0
            || !self.api_keys.is_empty()
            || self.model_providers.len() != 1
            || self
                .model_fallbacks
                .get(model)
                .is_some_and(|fallbacks| !fallbacks.is_empty())
        {
            return false;
        }

        self.model_providers.first().is_some_and(|entry| {
            entry
                .provider()
                .supports_exact_request_replay(request, entry.served_model(model))
        })
    }

    async fn warmup(&self) -> anyhow::Result<()> {
        for entry in &self.model_providers {
            let provider_name = entry.display_name.as_str();
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"model_provider": provider_name})),
                "Warming up model_provider connection pool"
            );
            if ProviderDispatch::from_ref(entry.provider())
                .warmup()
                .await
                .is_err()
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"model_provider": provider_name})),
                    "Warmup failed (non-fatal)"
                );
            }
        }
        Ok(())
    }

    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        mark_current_dispatch_composite();
        let models = self.model_chain(model);
        let mut failures = FailureEvents::default();
        let mut refusal_seen = None;
        let mut rejected_attempt_usage = RejectedAttemptUsage::default();
        let mut final_cause_is_semantic_empty = stream_recovery_was_semantic_empty();
        let mut final_cause = None;
        let mut final_cause_provider = None;
        let mut terminal_provider_keys = stream_recovery_terminal_provider_keys();

        // Outer: model fallback chain. Middle: model_provider priority. Inner: retries.
        // Each iteration: attempt one (model_provider, model) call. On success, return
        // immediately. On non-retryable error, break to next model_provider. On
        // retryable error, sleep with exponential backoff and retry.
        for (model_slot, current_model) in models.iter().enumerate() {
            for (entry_index, entry) in self.model_providers.iter().enumerate() {
                if !Self::provider_allowed_for_turn(entry) {
                    Self::log_provider_policy_skip(entry);
                    continue;
                }
                if terminal_provider_keys.contains(&entry.cooldown_key) {
                    continue;
                }
                let provider_name = entry.display_name.as_str();
                let served_model = entry.served_model(current_model);
                if self.provider_should_skip_for_cooldown(entry) {
                    self.log_cooldown_skip(provider_name, served_model);
                    Self::record_cooldown_skip_failure(&mut failures, self.max_retries + 1);
                    continue;
                }

                let mut backoff_ms = self.base_backoff_ms;
                let mut last_error_detail: Option<String> = None;
                let mut last_diagnostic: Option<ProviderErrorDiagnostic> = None;

                for attempt in 0..=self.max_retries {
                    commit_safeguard_fallback(None);
                    match with_exact_dispatch_route(
                        entry.cooldown_key.clone(),
                        entry.served_model(current_model).to_string(),
                        ProviderDispatch::from_ref(entry.provider()).chat_with_system(
                            system_prompt,
                            message,
                            current_model,
                            temperature,
                        ),
                    )
                    .await
                    {
                        Ok(resp) => {
                            if is_empty_text_completion(&resp) {
                                if attempt < self.max_retries {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                break;
                            }
                            if attempt > 0
                                || served_model != model
                                || model_slot != 0
                                || entry_index != 0
                                || self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    != Some(provider_name)
                            {
                                ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"model_provider": provider_name, "model": served_model, "attempt": attempt, "original_model": model})), "ModelProvider recovered (failover/retry)");
                                let primary = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.candidate_name())
                                    .unwrap_or("");
                                let primary_provider = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    .unwrap_or("");
                                let fallback_record = ProviderFallbackRecord::new_if_true_fallback(
                                    primary_provider,
                                    model,
                                    provider_name,
                                    served_model,
                                    model_slot != 0 || entry_index != 0,
                                    primary,
                                    entry.candidate_name(),
                                );
                                record_successful_provider_fallback(fallback_record.as_ref());
                                record_accepted_attempt(
                                    entry,
                                    current_model,
                                    fallback_record
                                        .as_ref()
                                        .map(ProviderFallbackRecord::attribution),
                                );
                            } else {
                                record_successful_provider_fallback(None);
                                record_accepted_attempt(entry, current_model, None);
                            }
                            record_refusal_rescue(&refusal_seen, model, served_model);
                            return Ok(resp);
                        }
                        Err(e) => {
                            if let Some(recoverable) =
                                record_anthropic_incomplete_usage(&e, &mut rejected_attempt_usage)
                            {
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    self.max_retries + 1,
                                    "anthropic_incomplete",
                                    None,
                                );
                                if !recoverable {
                                    return Err(reliable_terminal_error_with_cause(
                                        Some(entry.candidate_name()),
                                        failures,
                                        rejected_attempt_usage,
                                        false,
                                        Some(e),
                                    ));
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                final_cause_is_semantic_empty = false;
                                break;
                            }
                            remember_refusal(&mut refusal_seen, &mut rejected_attempt_usage, &e);
                            if is_replayable_semantic_empty_error(&e) {
                                if attempt < self.max_retries {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                break;
                            }
                            final_cause_is_semantic_empty = false;
                            // Context window exceeded: no history to truncate
                            // in chat_with_system, bail immediately.
                            if is_context_window_exceeded(&e) && !is_non_retryable(&e) {
                                let diagnostic = provider_error_diagnostic(&e);
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    self.max_retries + 1,
                                    "context_window",
                                    Some(&diagnostic),
                                );
                                let context_error = context_failure_aggregate(
                                    "Request exceeds model context window.",
                                    &failures,
                                );
                                return Err(reliable_terminal_error_with_cause(
                                    Some(entry.candidate_name()),
                                    failures,
                                    rejected_attempt_usage,
                                    false,
                                    Some(e),
                                )
                                .context(context_error));
                            }

                            let AttemptFailureSignals {
                                non_retryable,
                                typed_terminal,
                                rate_limited,
                                non_retryable_rate_limit,
                            } = attempt_failure_signals(&e);
                            let failure_reason = failure_reason(rate_limited, non_retryable);
                            let error_detail = compact_error_detail(&e);
                            let diagnostic = provider_error_diagnostic(&e);
                            last_error_detail = Some(error_detail.clone());
                            last_diagnostic = Some(diagnostic.clone());

                            push_failure(
                                &mut failures,
                                attempt + 1,
                                self.max_retries + 1,
                                failure_reason,
                                Some(&diagnostic),
                            );

                            // Rate-limit with rotatable keys: cycle to the next API key
                            // so the retry hits a different quota bucket.
                            if rate_limited
                                && !non_retryable_rate_limit
                                && let Some(new_key) = self.rotate_key()
                            {
                                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": provider_name, "error": error_detail})), &format!("Rate limited; key rotation selected key ending ...{} \
                                     but cannot apply (ModelProvider trait has no set_api_key). \
                                     Retrying with original key.", api_key_tail(new_key)));
                            }

                            if non_retryable {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_failure_attrs(
                                            provider_name,
                                            served_model,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "Non-retryable error, moving on"
                                );
                                if typed_terminal {
                                    terminal_provider_keys.insert(entry.cooldown_key.clone());
                                }
                                // A quota refusal that states its reset time
                                // keeps the provider out until then, not only
                                // for this call.
                                if rate_limited
                                    && self.model_providers.len() > 1
                                    && parse_stated_reset_ms(&e).is_some()
                                {
                                    self.cool_down_rate_limited_provider(entry, served_model, &e);
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if rate_limited
                                && self.cool_down_if_fallback_remains(
                                    model_slot + 1 < models.len(),
                                    entry_index,
                                    entry,
                                    served_model,
                                    &e,
                                    &terminal_provider_keys,
                                )
                            {
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if attempt < self.max_retries {
                                let wait = self.compute_backoff(backoff_ms, &e);
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_retry_attrs(
                                            provider_name,
                                            served_model,
                                            attempt + 1,
                                            wait,
                                            failure_reason,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "ModelProvider call failed, retrying"
                                );
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                                backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
                            }
                            final_cause = Some(e);
                            final_cause_provider = Some(entry.candidate_name().to_string());
                        }
                    }
                }

                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(provider_exhausted_attrs(
                            provider_name,
                            served_model,
                            last_error_detail.as_deref(),
                            last_diagnostic.as_ref(),
                        )),
                    "Exhausted retries, trying next model_provider/model"
                );
            }

            if *current_model != model {
                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"original_model": model, "fallback_model": *current_model})), "Model fallback exhausted all model_providers, trying next fallback model");
            }
        }

        Err(provider_exhausted(reliable_terminal_error_with_cause(
            final_cause_provider
                .as_deref()
                .or_else(|| self.configured_provider_identity()),
            failures,
            rejected_attempt_usage,
            final_cause_is_semantic_empty,
            final_cause,
        )))
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        mark_current_dispatch_composite();
        let models = self.model_chain(model);
        let mut failures = FailureEvents::default();
        let mut refusal_seen = None;
        let mut rejected_attempt_usage = RejectedAttemptUsage::default();
        let mut final_cause_is_semantic_empty = stream_recovery_was_semantic_empty();
        let mut final_cause = None;
        let mut final_cause_provider = None;
        let mut terminal_provider_keys = stream_recovery_terminal_provider_keys();
        let mut effective_messages = messages.to_vec();
        let mut context_truncated = false;

        for (model_slot, current_model) in models.iter().enumerate() {
            for (entry_index, entry) in self.model_providers.iter().enumerate() {
                if !Self::provider_allowed_for_turn(entry) {
                    Self::log_provider_policy_skip(entry);
                    continue;
                }
                if terminal_provider_keys.contains(&entry.cooldown_key) {
                    continue;
                }
                let provider_name = entry.display_name.as_str();
                let served_model = entry.served_model(current_model);
                if self.provider_should_skip_for_cooldown(entry) {
                    self.log_cooldown_skip(provider_name, served_model);
                    Self::record_cooldown_skip_failure(&mut failures, self.max_retries + 1);
                    continue;
                }

                let mut backoff_ms = self.base_backoff_ms;
                let mut last_error_detail: Option<String> = None;
                let mut last_diagnostic: Option<ProviderErrorDiagnostic> = None;

                for attempt in 0..=self.max_retries {
                    commit_safeguard_fallback(None);
                    match with_exact_dispatch_route(
                        entry.cooldown_key.clone(),
                        entry.served_model(current_model).to_string(),
                        ProviderDispatch::from_ref(entry.provider()).chat_with_history(
                            &effective_messages,
                            current_model,
                            temperature,
                        ),
                    )
                    .await
                    {
                        Ok(resp) => {
                            if is_empty_text_completion(&resp) {
                                if attempt < self.max_retries {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                break;
                            }
                            if attempt > 0
                                || served_model != model
                                || model_slot != 0
                                || entry_index != 0
                                || context_truncated
                                || self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    != Some(provider_name)
                            {
                                ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"model_provider": provider_name, "model": served_model, "attempt": attempt, "original_model": model, "context_truncated": context_truncated})), "ModelProvider recovered (failover/retry)");
                                let primary = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.candidate_name())
                                    .unwrap_or("");
                                let primary_provider = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    .unwrap_or("");
                                let fallback_record = ProviderFallbackRecord::new_if_true_fallback(
                                    primary_provider,
                                    model,
                                    provider_name,
                                    served_model,
                                    model_slot != 0 || entry_index != 0,
                                    primary,
                                    entry.candidate_name(),
                                );
                                record_successful_provider_fallback(fallback_record.as_ref());
                                record_accepted_attempt(
                                    entry,
                                    current_model,
                                    fallback_record
                                        .as_ref()
                                        .map(ProviderFallbackRecord::attribution),
                                );
                            } else {
                                record_successful_provider_fallback(None);
                                record_accepted_attempt(entry, current_model, None);
                            }
                            record_refusal_rescue(&refusal_seen, model, served_model);
                            return Ok(resp);
                        }
                        Err(e) => {
                            if let Some(recoverable) =
                                record_anthropic_incomplete_usage(&e, &mut rejected_attempt_usage)
                            {
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    self.max_retries + 1,
                                    "anthropic_incomplete",
                                    None,
                                );
                                if !recoverable {
                                    return Err(reliable_terminal_error_with_cause(
                                        Some(entry.candidate_name()),
                                        failures,
                                        rejected_attempt_usage,
                                        false,
                                        Some(e),
                                    ));
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                final_cause_is_semantic_empty = false;
                                break;
                            }
                            remember_refusal(&mut refusal_seen, &mut rejected_attempt_usage, &e);
                            if is_replayable_semantic_empty_error(&e) {
                                if attempt < self.max_retries {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }
                            final_cause_is_semantic_empty = false;
                            // Context window exceeded: truncate history and retry
                            if is_context_window_exceeded(&e)
                                && !is_non_retryable(&e)
                                && !context_truncated
                                && can_retry_after_context_trim(
                                    attempt,
                                    self.max_retries,
                                    final_cause.as_ref(),
                                )
                            {
                                let diagnostic = provider_error_diagnostic(&e);
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    self.max_retries + 1,
                                    "context_window",
                                    Some(&diagnostic),
                                );
                                let dropped = truncate_for_context(&mut effective_messages);
                                if dropped > 0 {
                                    record_provider_context_truncation();
                                    context_truncated = true;
                                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": provider_name, "model": served_model, "dropped": dropped, "remaining": effective_messages.len()})), "Context window exceeded; truncated history and retrying");
                                    // Keep the actual failure and owner if no later attempt runs.
                                    final_cause = Some(e);
                                    final_cause_provider = Some(entry.candidate_name().to_string());
                                    continue; // Retry with truncated messages (counts as an attempt)
                                }
                                // No complete older turn can be removed safely.
                                let truncation_limit =
                                    context_truncation_limit(&effective_messages);
                                let context_error = context_failure_aggregate(
                                    &format!(
                                        "Request exceeds model context window and cannot be reduced without \
                                         breaking message/tool pairing ({truncation_limit}). Try using a model \
                                         with a larger context window, reducing the number of tools/skills, or \
                                         enabling compact_context in config."
                                    ),
                                    &failures,
                                );
                                return Err(reliable_terminal_error_with_cause(
                                    Some(entry.candidate_name()),
                                    failures,
                                    rejected_attempt_usage,
                                    false,
                                    Some(e),
                                )
                                .context(context_error));
                            }

                            let AttemptFailureSignals {
                                non_retryable,
                                typed_terminal,
                                rate_limited,
                                non_retryable_rate_limit,
                            } = attempt_failure_signals(&e);
                            let failure_reason = failure_reason(rate_limited, non_retryable);
                            let error_detail = compact_error_detail(&e);
                            let diagnostic = provider_error_diagnostic(&e);
                            last_error_detail = Some(error_detail.clone());
                            last_diagnostic = Some(diagnostic.clone());

                            push_failure(
                                &mut failures,
                                attempt + 1,
                                self.max_retries + 1,
                                failure_reason,
                                Some(&diagnostic),
                            );

                            if rate_limited
                                && !non_retryable_rate_limit
                                && let Some(new_key) = self.rotate_key()
                            {
                                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": provider_name, "error": error_detail})), &format!("Rate limited; key rotation selected key ending ...{} \
                                     but cannot apply (ModelProvider trait has no set_api_key). \
                                     Retrying with original key.", api_key_tail(new_key)));
                            }

                            if non_retryable {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_failure_attrs(
                                            provider_name,
                                            served_model,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "Non-retryable error, moving on"
                                );
                                if typed_terminal {
                                    terminal_provider_keys.insert(entry.cooldown_key.clone());
                                }
                                // A quota refusal that states its reset time
                                // keeps the provider out until then, not only
                                // for this call.
                                if rate_limited
                                    && self.model_providers.len() > 1
                                    && parse_stated_reset_ms(&e).is_some()
                                {
                                    self.cool_down_rate_limited_provider(entry, served_model, &e);
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if rate_limited
                                && self.cool_down_if_fallback_remains(
                                    model_slot + 1 < models.len(),
                                    entry_index,
                                    entry,
                                    served_model,
                                    &e,
                                    &terminal_provider_keys,
                                )
                            {
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if attempt < self.max_retries {
                                let wait = self.compute_backoff(backoff_ms, &e);
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_retry_attrs(
                                            provider_name,
                                            served_model,
                                            attempt + 1,
                                            wait,
                                            failure_reason,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "ModelProvider call failed, retrying"
                                );
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                                backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
                            }
                            final_cause = Some(e);
                            final_cause_provider = Some(entry.candidate_name().to_string());
                        }
                    }
                }

                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(provider_exhausted_attrs(
                            provider_name,
                            served_model,
                            last_error_detail.as_deref(),
                            last_diagnostic.as_ref(),
                        )),
                    "Exhausted retries, trying next model_provider/model"
                );
            }
        }

        Err(provider_exhausted(reliable_terminal_error_with_cause(
            final_cause_provider
                .as_deref()
                .or_else(|| self.configured_provider_identity()),
            failures,
            rejected_attempt_usage,
            final_cause_is_semantic_empty,
            final_cause,
        )))
    }

    fn supports_single_tool_rounds(&self, model: &str) -> bool {
        !self.model_providers.is_empty()
            && self.model_chain(model).iter().all(|model| {
                self.model_providers.iter().all(|entry| {
                    entry
                        .provider()
                        .supports_single_tool_rounds(entry.served_model(model))
                })
            })
    }

    fn capabilities(&self) -> crate::traits::ProviderCapabilities {
        let mut capabilities = self
            .model_providers
            .iter()
            .find(|entry| Self::provider_allowed_for_turn(entry))
            .map(|entry| entry.provider().capabilities())
            .unwrap_or_default();
        // A request may advance past the primary after a retryable failure.
        // Report vision only when every reachable provider can accept images;
        // otherwise the turn engine must select a dedicated vision route before
        // dispatch instead of admitting an image that a fallback could reject.
        capabilities.vision = self.eligible_provider_count() > 0
            && self
                .model_providers
                .iter()
                .filter(|entry| Self::provider_allowed_for_turn(entry))
                .all(|entry| entry.provider().supports_vision());
        capabilities.native_tool_calling = self.eligible_provider_count() > 0
            && self
                .model_providers
                .iter()
                .filter(|entry| Self::provider_allowed_for_turn(entry))
                .all(|entry| entry.provider().supports_native_tools());
        capabilities
    }

    fn capabilities_for_model(&self, model: &str) -> crate::traits::ProviderCapabilities {
        let mut capabilities = self
            .model_providers
            .iter()
            .find(|entry| Self::provider_allowed_for_turn(entry))
            .map(|entry| entry.provider().capabilities_for_model(model))
            .unwrap_or_default();
        capabilities.vision = self.eligible_provider_count() > 0
            && self
                .model_providers
                .iter()
                .filter(|entry| Self::provider_allowed_for_turn(entry))
                .all(|entry| entry.provider().capabilities_for_model(model).vision);
        capabilities.native_tool_calling = self.eligible_provider_count() > 0
            && self
                .model_providers
                .iter()
                .filter(|entry| Self::provider_allowed_for_turn(entry))
                .all(|entry| {
                    entry
                        .provider()
                        .capabilities_for_model(model)
                        .native_tool_calling
                });
        capabilities
    }

    fn vision_limited_by(&self, model: &str) -> Option<String> {
        // Name the fallback entry that forces the ANDed `vision` above to
        // `false`, so error sites can blame it instead of the primary. When
        // the primary (index 0) is itself the non-vision entry there is no
        // fallback to blame - report `None` and let the caller fall back to
        // its ordinary "this model_provider" wording rather than mislabeling
        // the primary's own limitation as a fallback's.
        self.model_providers
            .iter()
            .filter(|entry| Self::provider_allowed_for_turn(entry))
            .enumerate()
            .find(|(_, entry)| !entry.provider().capabilities_for_model(model).vision)
            .and_then(|(index, entry)| (index != 0).then(|| entry.candidate_name().to_string()))
    }

    fn has_mixed_native_tool_support_for_model(&self, model: &str) -> bool {
        let mut has_native = false;
        let mut has_text_only = false;

        for entry in self
            .model_providers
            .iter()
            .filter(|entry| Self::provider_allowed_for_turn(entry))
        {
            let provider = entry.provider();
            if provider.has_mixed_native_tool_support_for_model(model) {
                return true;
            }
            if provider.capabilities_for_model(model).native_tool_calling {
                has_native = true;
            } else {
                has_text_only = true;
            }
            if has_native && has_text_only {
                return true;
            }
        }

        false
    }

    fn supports_native_tools(&self) -> bool {
        // The turn loop selects one tool protocol before Reliable chooses a
        // candidate. A native request is therefore safe only when every
        // candidate the request may reach accepts native tool specifications.
        self.eligible_provider_count() > 0
            && self
                .model_providers
                .iter()
                .filter(|entry| Self::provider_allowed_for_turn(entry))
                .all(|entry| entry.provider().supports_native_tools())
    }

    fn supports_vision(&self) -> bool {
        self.capabilities().vision
    }

    async fn chat_with_tools(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        mark_current_dispatch_composite();
        let models = self.model_chain(model);
        let mut failures = FailureEvents::default();
        let mut refusal_seen = None;
        let mut final_cause_is_semantic_empty = stream_recovery_was_semantic_empty();
        let mut terminal_provider_keys = stream_recovery_terminal_provider_keys();
        let mut effective_messages = messages.to_vec();
        let mut context_truncated = false;
        let mut rejected_attempt_usage = RejectedAttemptUsage::default();
        let mut final_cause = None;
        let mut final_cause_provider = None;

        let has_other_candidate = models.len().saturating_mul(self.eligible_provider_count()) > 1;

        for (model_slot, current_model) in models.iter().enumerate() {
            for (entry_index, entry) in self.model_providers.iter().enumerate() {
                if !Self::provider_allowed_for_turn(entry) {
                    Self::log_provider_policy_skip(entry);
                    continue;
                }
                let Some(retry_limit) =
                    self.effective_retry_limit(model_slot, entry_index, has_other_candidate)
                else {
                    continue;
                };
                if terminal_provider_keys.contains(&entry.cooldown_key) {
                    continue;
                }
                let provider_name = entry.display_name.as_str();
                let served_model = entry.served_model(current_model);
                if self.provider_should_skip_for_cooldown(entry) {
                    self.log_cooldown_skip(provider_name, served_model);
                    Self::record_cooldown_skip_failure(&mut failures, self.max_retries + 1);
                    continue;
                }

                let mut backoff_ms = self.base_backoff_ms;
                let mut last_error_detail: Option<String> = None;
                let mut last_diagnostic: Option<ProviderErrorDiagnostic> = None;

                for attempt in 0..=retry_limit {
                    commit_safeguard_fallback(None);
                    match with_exact_dispatch_route(
                        entry.cooldown_key.clone(),
                        entry.served_model(current_model).to_string(),
                        ProviderDispatch::from_ref(entry.provider()).chat_with_tools(
                            &effective_messages,
                            tools,
                            current_model,
                            temperature,
                        ),
                    )
                    .await
                    {
                        Ok(mut resp) => {
                            if is_empty_completion(&resp) {
                                if let Some(usage) = resp.usage.clone()
                                    && !has_reliable_call_accounting()
                                {
                                    rejected_attempt_usage.record(Some(&usage));
                                }
                                if attempt < retry_limit {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                break;
                            }
                            if !has_reliable_call_accounting() {
                                combine_response_usage(&mut resp, rejected_attempt_usage);
                            }
                            if attempt > 0
                                || served_model != model
                                || model_slot != 0
                                || entry_index != 0
                                || context_truncated
                                || self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    != Some(provider_name)
                            {
                                ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"model_provider": provider_name, "model": served_model, "attempt": attempt, "original_model": model, "context_truncated": context_truncated})), "ModelProvider recovered (failover/retry)");
                                let primary = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.candidate_name())
                                    .unwrap_or("");
                                let primary_provider = self
                                    .model_providers
                                    .first()
                                    .map(|entry| entry.display_name.as_str())
                                    .unwrap_or("");
                                let fallback_record = ProviderFallbackRecord::new_if_true_fallback(
                                    primary_provider,
                                    model,
                                    provider_name,
                                    served_model,
                                    model_slot != 0 || entry_index != 0,
                                    primary,
                                    entry.candidate_name(),
                                );
                                record_successful_provider_fallback(fallback_record.as_ref());
                                record_accepted_attempt(
                                    entry,
                                    current_model,
                                    fallback_record
                                        .as_ref()
                                        .map(ProviderFallbackRecord::attribution),
                                );
                            } else {
                                record_successful_provider_fallback(None);
                                record_accepted_attempt(entry, current_model, None);
                            }
                            record_refusal_rescue(&refusal_seen, model, served_model);
                            return Ok(resp);
                        }
                        Err(e) => {
                            if let Some(recoverable) =
                                record_anthropic_incomplete_usage(&e, &mut rejected_attempt_usage)
                            {
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    retry_limit + 1,
                                    "anthropic_incomplete",
                                    None,
                                );
                                if !recoverable {
                                    return Err(reliable_terminal_error_with_cause(
                                        Some(entry.candidate_name()),
                                        failures,
                                        rejected_attempt_usage,
                                        false,
                                        Some(e),
                                    ));
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                final_cause_is_semantic_empty = false;
                                break;
                            }
                            remember_refusal(&mut refusal_seen, &mut rejected_attempt_usage, &e);
                            if is_replayable_semantic_empty_error(&e) {
                                if attempt < retry_limit {
                                    self.backoff_after_empty_completion(
                                        &mut failures,
                                        provider_name,
                                        served_model,
                                        attempt,
                                        &mut backoff_ms,
                                    )
                                    .await;
                                    continue;
                                }
                                self.record_empty_completion_failure(
                                    &mut failures,
                                    provider_name,
                                    served_model,
                                    attempt,
                                    false,
                                );
                                final_cause_is_semantic_empty = true;
                                break;
                            }
                            final_cause_is_semantic_empty = false;
                            // Context window exceeded: truncate history and retry
                            if is_context_window_exceeded(&e)
                                && !is_non_retryable(&e)
                                && !context_truncated
                                && can_retry_after_context_trim(
                                    attempt,
                                    retry_limit,
                                    final_cause.as_ref(),
                                )
                            {
                                let diagnostic = provider_error_diagnostic(&e);
                                push_failure(
                                    &mut failures,
                                    attempt + 1,
                                    self.max_retries + 1,
                                    "context_window",
                                    Some(&diagnostic),
                                );
                                let dropped = truncate_for_context(&mut effective_messages);
                                if dropped > 0 {
                                    record_provider_context_truncation();
                                    context_truncated = true;
                                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": provider_name, "model": served_model, "dropped": dropped, "remaining": effective_messages.len()})), "Context window exceeded; truncated history and retrying");
                                    // Keep the actual failure and owner if no later attempt runs.
                                    final_cause = Some(e);
                                    final_cause_provider = Some(entry.candidate_name().to_string());
                                    continue; // Retry with truncated messages (counts as an attempt)
                                }
                                // No complete older turn can be removed safely.
                                let truncation_limit =
                                    context_truncation_limit(&effective_messages);
                                let context_error = context_failure_aggregate(
                                    &format!(
                                        "Request exceeds model context window and cannot be reduced without \
                                         breaking message/tool pairing ({truncation_limit}). Try using a model \
                                         with a larger context window, reducing the number of tools/skills, or \
                                         enabling compact_context in config."
                                    ),
                                    &failures,
                                );
                                return Err(reliable_terminal_error_with_cause(
                                    Some(entry.candidate_name()),
                                    failures,
                                    rejected_attempt_usage,
                                    false,
                                    Some(e),
                                )
                                .context(context_error));
                            }

                            let AttemptFailureSignals {
                                non_retryable,
                                typed_terminal,
                                rate_limited,
                                non_retryable_rate_limit,
                            } = attempt_failure_signals(&e);
                            let failure_reason = failure_reason(rate_limited, non_retryable);
                            let error_detail = compact_error_detail(&e);
                            let diagnostic = provider_error_diagnostic(&e);
                            last_error_detail = Some(error_detail.clone());
                            last_diagnostic = Some(diagnostic.clone());

                            push_failure(
                                &mut failures,
                                attempt + 1,
                                self.max_retries + 1,
                                failure_reason,
                                Some(&diagnostic),
                            );

                            if rate_limited
                                && !non_retryable_rate_limit
                                && let Some(new_key) = self.rotate_key()
                            {
                                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": provider_name, "error": error_detail})), &format!("Rate limited; key rotation selected key ending ...{} \
                                     but cannot apply (ModelProvider trait has no set_api_key). \
                                     Retrying with original key.", api_key_tail(new_key)));
                            }

                            if non_retryable {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_failure_attrs(
                                            provider_name,
                                            served_model,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "Non-retryable error, moving on"
                                );
                                if typed_terminal {
                                    terminal_provider_keys.insert(entry.cooldown_key.clone());
                                }
                                // A quota refusal that states its reset time
                                // keeps the provider out until then, not only
                                // for this call.
                                if rate_limited
                                    && self.model_providers.len() > 1
                                    && parse_stated_reset_ms(&e).is_some()
                                {
                                    self.cool_down_rate_limited_provider(entry, served_model, &e);
                                }
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if rate_limited
                                && self.cool_down_if_fallback_remains(
                                    model_slot + 1 < models.len(),
                                    entry_index,
                                    entry,
                                    served_model,
                                    &e,
                                    &terminal_provider_keys,
                                )
                            {
                                final_cause = Some(e);
                                final_cause_provider = Some(entry.candidate_name().to_string());
                                break;
                            }

                            if attempt < retry_limit {
                                let wait = self.compute_backoff(backoff_ms, &e);
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        provider_retry_attrs(
                                            provider_name,
                                            served_model,
                                            attempt + 1,
                                            wait,
                                            failure_reason,
                                            &error_detail,
                                            &diagnostic,
                                        )
                                    ),
                                    "ModelProvider call failed, retrying"
                                );
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                                backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
                            }
                            final_cause = Some(e);
                            final_cause_provider = Some(entry.candidate_name().to_string());
                        }
                    }
                }

                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(provider_exhausted_attrs(
                            provider_name,
                            served_model,
                            last_error_detail.as_deref(),
                            last_diagnostic.as_ref(),
                        )),
                    "Exhausted retries, trying next model_provider/model"
                );
            }
        }

        Err(provider_exhausted(reliable_terminal_error_with_cause(
            final_cause_provider
                .as_deref()
                .or_else(|| self.configured_provider_identity()),
            failures,
            rejected_attempt_usage,
            final_cause_is_semantic_empty,
            final_cause,
        )))
    }

    async fn chat(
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

    async fn chat_with_tool_round_policy(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> anyhow::Result<ChatResponse> {
        self.chat_inner(request, model, temperature, policy, None)
            .await
    }

    async fn chat_with_attempt_budget(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        budget: &zeroclaw_api::model_provider::GenerationAttemptBudget,
    ) -> anyhow::Result<ChatResponse> {
        self.chat_inner(request, model, temperature, policy, Some(budget))
            .await
    }

    fn supports_streaming(&self) -> bool {
        // A streaming-capable fallback may serve a turn whose selected
        // primary disclaims streaming, but effort routing narrows that set.
        // Capability discovery and dispatch must inspect the same candidates.
        self.model_providers
            .iter()
            .filter(|entry| Self::provider_allowed_for_turn(entry))
            .any(|entry| entry.provider().supports_streaming())
    }

    fn supports_streaming_tool_events(&self) -> bool {
        self.model_providers
            .iter()
            .filter(|entry| Self::provider_allowed_for_turn(entry))
            .any(|entry| entry.provider().supports_streaming_tool_events())
    }

    fn stream_chat(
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

    fn stream_chat_with_tool_round_policy(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        mark_current_dispatch_composite();
        commit_safeguard_fallback(None);
        let needs_tool_events = request.tools.is_some_and(|tools| !tools.is_empty());

        for (entry_index, entry) in self.model_providers.iter().enumerate() {
            if !Self::provider_allowed_for_turn(entry) {
                Self::log_provider_policy_skip(entry);
                continue;
            }
            let provider_name = entry.display_name.as_str();
            let model_provider = entry.provider();
            if !model_provider.supports_streaming() || !options.enabled {
                continue;
            }

            if needs_tool_events && !model_provider.supports_streaming_tool_events() {
                continue;
            }

            if self.provider_should_skip_for_cooldown(entry) {
                self.log_cooldown_skip(provider_name, entry.served_model(model));
                continue;
            }

            let current_model = self
                .model_chain(model)
                .first()
                .copied()
                .unwrap_or(model)
                .to_string();
            let served_model = entry.served_model(&current_model).to_string();
            let streamed_candidate = entry.candidate_name().to_string();
            let fallback_record = ProviderFallbackRecord::new_if_true_fallback(
                self.model_providers
                    .first()
                    .map(|entry| entry.display_name.as_str())
                    .unwrap_or(""),
                model,
                provider_name,
                &served_model,
                entry_index != 0,
                self.model_providers
                    .first()
                    .map(|entry| entry.candidate_name())
                    .unwrap_or(""),
                entry.candidate_name(),
            );
            let req = ChatRequest {
                messages: request.messages,
                tools: request.tools,
                thinking_level: request.thinking_level,
                thinking: request.thinking,
            };
            let stream = stream_with_exact_dispatch_route(
                entry.cooldown_key.clone(),
                served_model.clone(),
                ProviderDispatch::from_ref(model_provider).stream_chat_with_tool_round_policy(
                    req,
                    &served_model,
                    temperature,
                    options,
                    policy,
                ),
            );
            let stream = stream
                .map(move |mut event| {
                    if let Err(StreamError::ModelRefusal(ref mut refusal)) = event {
                        refusal.attempted_candidate = Some(streamed_candidate.clone());
                        refusal.attempted_candidate_index = Some(entry_index);
                    }
                    event
                })
                .boxed();
            let stream = stream_with_recovery_identity(
                stream,
                Arc::clone(&self.recovery_owner),
                0,
                entry_index,
                entry.cooldown_key.clone(),
                entry.candidate_name().to_string(),
            );
            let stream = cap_route_stream(
                CapRouteStep::Reliable {
                    owner: self.cap_route_owner.clone(),
                    model_slot: 0,
                    entry_index,
                    requested: model.to_owned(),
                    current: current_model,
                    served: served_model.clone(),
                    candidate: entry.candidate_name().to_owned(),
                    sole: self.model_chain(model).len() == 1 && self.eligible_provider_count() == 1,
                },
                stream,
            );
            let accepted_route = AcceptedRoute::new(
                entry.cooldown_key.clone(),
                served_model.clone(),
                fallback_record
                    .as_ref()
                    .map(ProviderFallbackRecord::attribution),
            );
            // Usage is billing metadata, not stream acceptance. A provider can
            // report usage and then fail before Final; recording the fallback
            // at Usage would leak a route that never produced an accepted
            // completion to legacy direct callers.
            return stream_with_success_recording(
                stream,
                fallback_record,
                accepted_route,
                |event| matches!(event, StreamEvent::Final),
            );
        }

        let message = if needs_tool_events {
            "No model_provider supports streaming tool events".to_string()
        } else {
            "No model_provider supports streaming".to_string()
        };
        stream_as_dispatch_composite(
            stream::once(async move { Err(super::traits::StreamError::ModelProvider(message)) })
                .boxed(),
        )
    }

    fn stream_chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
        mark_current_dispatch_composite();
        // Try each model_provider/model combination for streaming
        // For streaming, we use the first model_provider that supports it and has streaming enabled
        for (provider_index, entry) in self.model_providers.iter().enumerate() {
            if !Self::provider_allowed_for_turn(entry) {
                Self::log_provider_policy_skip(entry);
                continue;
            }
            let provider_name = entry.display_name.as_str();
            let model_provider = entry.provider();
            if !model_provider.supports_streaming() || !options.enabled {
                continue;
            }

            if self.provider_should_skip_for_cooldown(entry) {
                self.log_cooldown_skip(provider_name, entry.served_model(model));
                continue;
            }

            // Clone model_provider data for the stream
            // Try the first model in the chain for streaming
            let current_model = match self.model_chain(model).first() {
                Some(m) => (*m).to_string(),
                None => model.to_string(),
            };
            let served_model = entry.served_model(&current_model).to_string();
            let fallback_record = ProviderFallbackRecord::new_if_true_fallback(
                self.model_providers
                    .first()
                    .map(|entry| entry.display_name.as_str())
                    .unwrap_or(""),
                model,
                provider_name,
                &served_model,
                provider_index != 0,
                self.model_providers
                    .first()
                    .map(|entry| entry.candidate_name())
                    .unwrap_or(""),
                entry.candidate_name(),
            );

            // For streaming, we attempt once and propagate errors
            // The caller can retry the entire request if needed
            let stream = stream_with_exact_dispatch_route(
                entry.cooldown_key.clone(),
                served_model.clone(),
                ProviderDispatch::from_ref(model_provider).stream_chat_with_system(
                    system_prompt,
                    message,
                    &served_model,
                    temperature,
                    options,
                ),
            );
            let accepted_route = AcceptedRoute::new(
                entry.cooldown_key.clone(),
                served_model.clone(),
                fallback_record
                    .as_ref()
                    .map(ProviderFallbackRecord::attribution),
            );

            return stream_with_success_recording(
                stream,
                fallback_record,
                accepted_route,
                |chunk| chunk.is_final,
            );
        }

        // No streaming support available
        stream_as_dispatch_composite(
            stream::once(async move {
                Err(super::traits::StreamError::ModelProvider(
                    "No model_provider supports streaming".to_string(),
                ))
            })
            .boxed(),
        )
    }

    fn stream_chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
        options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
        mark_current_dispatch_composite();
        // Try each model_provider/model combination for streaming with history.
        // Mirrors stream_chat_with_system but delegates to the underlying
        // model_provider's stream_chat_with_history, preserving the full conversation.
        for (provider_index, entry) in self.model_providers.iter().enumerate() {
            if !Self::provider_allowed_for_turn(entry) {
                Self::log_provider_policy_skip(entry);
                continue;
            }
            let provider_name = entry.display_name.as_str();
            let model_provider = entry.provider();
            if !model_provider.supports_streaming() || !options.enabled {
                continue;
            }

            if self.provider_should_skip_for_cooldown(entry) {
                self.log_cooldown_skip(provider_name, entry.served_model(model));
                continue;
            }

            let current_model = match self.model_chain(model).first() {
                Some(m) => (*m).to_string(),
                None => model.to_string(),
            };
            let served_model = entry.served_model(&current_model).to_string();
            let fallback_record = ProviderFallbackRecord::new_if_true_fallback(
                self.model_providers
                    .first()
                    .map(|entry| entry.display_name.as_str())
                    .unwrap_or(""),
                model,
                provider_name,
                &served_model,
                provider_index != 0,
                self.model_providers
                    .first()
                    .map(|entry| entry.candidate_name())
                    .unwrap_or(""),
                entry.candidate_name(),
            );

            let stream = stream_with_exact_dispatch_route(
                entry.cooldown_key.clone(),
                served_model.clone(),
                ProviderDispatch::from_ref(model_provider).stream_chat_with_history(
                    messages,
                    &served_model,
                    temperature,
                    options,
                ),
            );
            let accepted_route = AcceptedRoute::new(
                entry.cooldown_key.clone(),
                served_model.clone(),
                fallback_record
                    .as_ref()
                    .map(ProviderFallbackRecord::attribution),
            );

            return stream_with_success_recording(
                stream,
                fallback_record,
                accepted_route,
                |chunk| chunk.is_final,
            );
        }

        // No streaming support available
        stream_as_dispatch_composite(
            stream::once(async move {
                Err(super::traits::StreamError::ModelProvider(
                    "No model_provider supports streaming".to_string(),
                ))
            })
            .boxed(),
        )
    }
}

impl ::zeroclaw_api::attribution::Attributable for ReliableModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        match self.model_providers.first() {
            Some(entry) => ::zeroclaw_api::attribution::Attributable::role(entry.provider()),
            None => ::zeroclaw_api::attribution::Role::System,
        }
    }

    fn alias(&self) -> &str {
        // Delegate to the primary inner provider for the same reason
        // as `role()`. Falls back to the wrapper's own configured alias
        // when no inner provider is registered.
        match self.model_providers.first() {
            Some(entry) => ::zeroclaw_api::attribution::Attributable::alias(entry.provider()),
            None => &self.alias,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::AnthropicModelProvider;
    use crate::router::{Route, RouterModelProvider};
    use futures_util::StreamExt;
    use std::sync::Arc;
    use zeroclaw_api::tool::ToolSpec;

    #[test]
    fn accumulate_usage_keeps_optional_carriers_only_when_every_attempt_reports() {
        let mut total = None;
        accumulate_usage(
            &mut total,
            Some(&TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(2),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                reasoning_tokens: Some(30),
                provider_total_tokens: Some(50),
                provider_cost_usd: Some(0.01),
            }),
        );
        accumulate_usage(
            &mut total,
            Some(&TokenUsage {
                input_tokens: Some(5),
                output_tokens: Some(1),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                reasoning_tokens: Some(0),
                provider_total_tokens: Some(12),
                provider_cost_usd: Some(0.0),
            }),
        );
        let combined = total.as_ref().expect("combined usage");
        assert_eq!(combined.input_tokens, Some(15));
        assert_eq!(combined.reasoning_tokens, Some(30));
        assert_eq!(combined.provider_total_tokens, Some(62));
        assert_eq!(combined.provider_cost_usd, Some(0.01));

        accumulate_usage(
            &mut total,
            Some(&TokenUsage {
                input_tokens: Some(1),
                output_tokens: Some(1),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                reasoning_tokens: None,
                provider_total_tokens: None,
                provider_cost_usd: None,
            }),
        );
        let combined = total.expect("combined usage after mixed report");
        assert_eq!(combined.input_tokens, Some(16));
        assert_eq!(combined.reasoning_tokens, None);
        assert_eq!(combined.provider_total_tokens, None);
        assert_eq!(combined.provider_cost_usd, None);
    }

    struct PolicyProbeProvider {
        fail: bool,
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for PolicyProbeProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                anyhow::bail!("provider unavailable");
            }
            Ok("cloud response".into())
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                stream::once(async { Err(StreamError::ModelProvider("stream unavailable".into())) })
                    .boxed()
            } else {
                stream::iter(vec![Ok(StreamChunk::final_chunk())]).boxed()
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for PolicyProbeProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "PolicyProbeProvider"
        }
    }

    fn effort_policy_probe_provider() -> (
        ReliableModelProvider,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let local_stream = Arc::new(AtomicUsize::new(0));
        let local_chat = Arc::new(AtomicUsize::new(0));
        let cloud_stream = Arc::new(AtomicUsize::new(0));
        let cloud_chat = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "effort",
            vec![
                (
                    "ollama.local".into(),
                    Box::new(PolicyProbeProvider {
                        fail: true,
                        stream_calls: Arc::clone(&local_stream),
                        chat_calls: Arc::clone(&local_chat),
                    }),
                ),
                (
                    "openai.backup".into(),
                    Box::new(PolicyProbeProvider {
                        fail: false,
                        stream_calls: Arc::clone(&cloud_stream),
                        chat_calls: Arc::clone(&cloud_chat),
                    }),
                ),
            ],
            0,
            1,
        );
        (provider, local_stream, local_chat, cloud_stream, cloud_chat)
    }

    #[tokio::test]
    async fn effort_policy_blocks_cloud_fallback_and_stream_recovery() {
        let (provider, local_stream, local_chat, cloud_stream, cloud_chat) =
            effort_policy_probe_provider();
        let allowed = Arc::new(HashSet::from(["ollama.local".to_string()]));
        let messages = vec![ChatMessage::user("private prompt")];

        scope_provider_attempt_allowlist(Some(allowed), async {
            let mut stream = provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "local-model",
                None,
                StreamOptions::new(true),
            );
            assert!(stream.next().await.unwrap().is_err());
            assert!(
                provider
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "local-model",
                        None,
                    )
                    .await
                    .is_err()
            );
        })
        .await;

        assert_eq!(local_stream.load(Ordering::SeqCst), 1);
        assert_eq!(local_chat.load(Ordering::SeqCst), 1);
        assert_eq!(cloud_stream.load(Ordering::SeqCst), 0);
        assert_eq!(
            cloud_chat.load(Ordering::SeqCst),
            0,
            "a local decision must not disclose the prompt through fallback"
        );

        assert_eq!(
            provider
                .chat_with_system(None, "ordinary prompt", "local-model", None)
                .await
                .expect("unrestricted reliability still reaches fallback"),
            "cloud response"
        );
        assert_eq!(cloud_chat.load(Ordering::SeqCst), 1);
    }

    fn drain_captured_events(
        rx: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn assert_captured_model(
        events: &[serde_json::Value],
        message: &str,
        provider: &str,
        served_model: &str,
    ) {
        let matching: Vec<_> = events
            .iter()
            .filter(|event| {
                event.get("message").and_then(|value| value.as_str()) == Some(message)
                    && event
                        .get("attributes")
                        .and_then(|attrs| attrs.get("model_provider"))
                        .and_then(|value| value.as_str())
                        == Some(provider)
            })
            .collect();
        assert!(
            !matching.is_empty(),
            "missing structured log for {provider}: {message}"
        );

        for event in matching {
            let attrs = event
                .get("attributes")
                .expect("structured log must include attributes");
            assert_eq!(
                attrs.get("model").and_then(|value| value.as_str()),
                Some(served_model),
                "wrong model attribution in {message}: {attrs}"
            );
        }
    }

    struct MockModelProvider {
        calls: Arc<AtomicUsize>,
        fail_until_attempt: usize,
        response: &'static str,
        error: &'static str,
    }

    #[async_trait]
    impl ModelProvider for MockModelProvider {
        fn has_stable_request_identity(&self, _model: &str) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= self.fail_until_attempt {
                anyhow::bail!(self.error);
            }
            Ok(self.response.to_string())
        }

        async fn chat_with_history(
            &self,
            _messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= self.fail_until_attempt {
                anyhow::bail!(self.error);
            }
            Ok(self.response.to_string())
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for MockModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "MockModelProvider"
        }
    }

    struct MarkerErrorProvider {
        calls: Arc<AtomicUsize>,
        error: &'static str,
    }

    impl MarkerErrorProvider {
        fn failure(&self) -> anyhow::Error {
            self.calls.fetch_add(1, Ordering::SeqCst);
            anyhow::Error::new(crate::traits::NonRetryableProviderError::new(self.error))
        }
    }

    enum RefusalThenFailureMode {
        Refusal,
        Failure,
    }

    struct RefusalThenFailureStub {
        mode: RefusalThenFailureMode,
    }

    struct CredentialProxy {
        _guard: crate::RuntimeProxyTestGuard,
        connections: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl CredentialProxy {
        async fn start() -> Self {
            let guard = crate::RuntimeProxyTestGuard::acquire().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            zeroclaw_config::schema::set_runtime_proxy_config(
                zeroclaw_config::schema::ProxyConfig {
                    enabled: true,
                    all_proxy: Some(format!("http://{address}")),
                    no_proxy: vec!["127.0.0.1".into(), "localhost".into(), "::1".into()],
                    scope: zeroclaw_config::schema::ProxyScope::Services,
                    services: vec!["model_provider.anthropic".into()],
                    ..Default::default()
                },
            );
            let connections = Arc::new(AtomicUsize::new(0));
            let accepted = Arc::clone(&connections);
            let server = ::zeroclaw_spawn::spawn!(async move {
                while let Ok((connection, _)) = listener.accept().await {
                    accepted.fetch_add(1, Ordering::SeqCst);
                    drop(connection);
                }
            });
            Self {
                _guard: guard,
                connections,
                server,
            }
        }
    }

    impl Drop for CredentialProxy {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn credential_binding_fixture(
        recorded_provider: &str,
        recorded_name: &str,
    ) -> (tempfile::TempDir, crate::auth::AuthService) {
        let state = tempfile::tempdir().unwrap();
        let profiles = serde_json::json!({"profiles":{"anthropic:sub_alias":{
            "model_provider":recorded_provider,
            "profile_name":recorded_name,
            "kind":"token",
            "token":"sk-ant-oat01-synthetic-fixture",
            "metadata":{"auth_kind":"authorization"}
        }}});
        std::fs::write(
            state.path().join("auth-profiles.json"),
            serde_json::to_vec(&profiles).unwrap(),
        )
        .unwrap();
        let auth = crate::auth::AuthService::new(state.path(), false);
        (state, auth)
    }

    fn credential_binding_entry(
        auth: &crate::auth::AuthService,
        alias: &str,
        model: &str,
    ) -> ReliableModelProviderEntry {
        ReliableModelProviderEntry::new_pinned(
            "anthropic.sub_alias",
            "anthropic.sub_alias",
            alias,
            model,
            Box::new(
                crate::anthropic::AnthropicModelProvider::builder(alias)
                    .auth_profile(auth.clone())
                    .build(),
            ),
        )
    }

    #[tokio::test]
    async fn identity_rejection_is_one_non_retryable_accounted_attempt() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            2,
            1000,
        );
        let messages = [ChatMessage::user("hello")];
        let started = std::time::Instant::now();
        let outcome = ProviderDispatch::from_ref(&provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "m1",
                None,
            )
            .await;
        let error = outcome.result.err().expect("invalid binding must fail");
        assert_eq!(outcome.accounting.attempts().len(), 1, "{error:#}");
        assert!(has_typed_non_retryable_marker(&error), "{error:#}");
        assert!(error.chain().any(|cause| matches!(
            cause.downcast_ref::<crate::auth::ExactProfileRejection>(),
            Some(crate::auth::ExactProfileRejection::NameMismatch { .. })
        )));
        assert!(matches!(
            outcome.accounting.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        ));
        assert_eq!(
            outcome.accounting.accounting_state(),
            crate::dispatch::CallAccountingState::Complete
        );
        assert!(outcome.accounting.rejected_attempts().is_empty());
        assert_eq!(
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                .expect("terminal diagnostic must survive the exhaustion wrapper")
                .kind(),
            ReliableProviderTerminalFailureKind::CredentialsMissing
        );
        assert!(started.elapsed() < Duration::from_millis(1000));
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_excludes_same_alias_pinned_models() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                credential_binding_entry(&auth, "sub_alias", "m1"),
                credential_binding_entry(&auth, "sub_alias", "m2"),
            ],
            2,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        assert!(
            scope
                .scope(
                    ProviderDispatch::from_ref(&provider)
                        .chat_with_system(None, "hello", "m1", None)
                )
                .await
                .is_err()
        );
        let report = scope.take();
        assert_eq!(report.attempts().len(), 1);
        assert_eq!(report.attempts()[0].model(), "m1");
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_stream_recovery_preserves_terminal_cause_without_replay() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            2,
            1,
        );
        let messages = [ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(async {
                let mut stream = ProviderDispatch::from_ref(&provider).stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "m1",
                    None,
                    StreamOptions::new(true),
                );
                let error = stream.next().await.unwrap().unwrap_err();
                assert!(matches!(&error, StreamError::ModelProviderSource(_)));
                let error = runtime_stream_error_wrap(error);
                scope.record_stream_recovery_failure(&error);
                drop(stream);
                ProviderDispatch::from_ref(&provider)
                    .chat_with_system(None, "hello", "m1", None)
                    .await
                    .unwrap_err()
            })
            .await;
        let report = scope.take();
        assert_eq!(report.attempts().len(), 1, "{error:#}");
        assert!(has_typed_non_retryable_marker(&error), "{error:#}");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<crate::auth::ExactProfileRejection>())
        );
        assert_eq!(
            report.accounting_state(),
            crate::dispatch::CallAccountingState::Complete
        );
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_stream_recovery_attributes_allowed_fallback() {
        let proxy = CredentialProxy::start().await;
        for allow_later_failure in [false, true] {
            let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
            let primary_calls = Arc::new(AtomicUsize::new(0));
            let later_calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new_with_entries(
                "test",
                vec![
                    credential_fallback_entry(Arc::clone(&primary_calls)),
                    ReliableModelProviderEntry::new_with_candidate(
                        "OAuth display",
                        "oauth-cooldown-key",
                        "anthropic.allowed",
                        Box::new(
                            crate::anthropic::AnthropicModelProvider::builder("sub_alias")
                                .auth_profile(auth)
                                .build(),
                        ),
                    ),
                    ReliableModelProviderEntry::new(
                        "later",
                        "stub.later",
                        Box::new(MockModelProvider {
                            calls: Arc::clone(&later_calls),
                            fail_until_attempt: usize::MAX,
                            response: "unused",
                            error: "500 later actual failure",
                        }),
                    ),
                ],
                0,
                1,
            );
            let mut allowed = HashSet::from(["anthropic.allowed".to_string()]);
            if allow_later_failure {
                allowed.insert("later".to_string());
            }
            let messages = [ChatMessage::user("hello")];
            let scope = crate::dispatch::AccountedChatScope::new();
            let error = scope
                .scope(scope_provider_attempt_allowlist(
                    Some(Arc::new(allowed)),
                    async {
                        let mut stream = ProviderDispatch::from_ref(&provider).stream_chat(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking_level: None,
                                thinking: None,
                            },
                            "m1",
                            None,
                            StreamOptions::new(true),
                        );
                        let error =
                            runtime_stream_error_wrap(stream.next().await.unwrap().unwrap_err());
                        scope.record_stream_recovery_failure(&error);
                        drop(stream);
                        ProviderDispatch::from_ref(&provider)
                            .chat_with_tool_round_policy(
                                ChatRequest {
                                    messages: &messages,
                                    tools: None,
                                    thinking_level: None,
                                    thinking: None,
                                },
                                "m1",
                                None,
                                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                            )
                            .await
                            .unwrap_err()
                    },
                ))
                .await;
            let terminal = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                .expect("the terminal envelope retains the actual cause and identity");
            let report = scope.take();
            assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                later_calls.load(Ordering::SeqCst),
                usize::from(allow_later_failure)
            );
            assert_eq!(
                report.attempts().len(),
                1 + usize::from(allow_later_failure)
            );
            assert_eq!(report.attempts()[0].provider_ref(), "oauth-cooldown-key");
            assert!(matches!(
                report.attempts()[0].outcome(),
                crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
            ));
            assert!(report.accepted_route().is_none());
            if allow_later_failure {
                assert_eq!(terminal.provider(), Some("later"));
                assert!(!has_typed_non_retryable_marker(&error));
                assert!(
                    error
                        .chain()
                        .last()
                        .unwrap()
                        .to_string()
                        .contains("later actual failure")
                );
            } else {
                assert_eq!(terminal.provider(), Some("anthropic.allowed"));
                assert_eq!(
                    terminal.kind(),
                    ReliableProviderTerminalFailureKind::CredentialsMissing
                );
                assert!(has_typed_non_retryable_marker(&error));
                assert!(
                    error
                        .chain()
                        .any(|cause| cause.is::<crate::auth::ExactProfileRejection>())
                );
                assert_eq!(
                    report.accounting_state(),
                    crate::dispatch::CallAccountingState::Complete
                );
            }
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn warmup_rejection_does_not_classify_enclosing_chat() {
        // Warmup has no dispatch lease; its rejection cannot finalize the
        // enclosing custom provider's successful, billable chat leaf.
        struct WarmupDuringChat(crate::anthropic::AnthropicModelProvider);

        #[async_trait]
        impl ModelProvider for WarmupDuringChat {
            async fn chat_with_system(
                &self,
                _system: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("fixture requires structured chat")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                let error = ProviderDispatch::from_ref(&self.0)
                    .warmup()
                    .await
                    .unwrap_err();
                assert!(has_typed_non_retryable_marker(&error));
                Ok(ChatResponse {
                    text: Some("valid response".into()),
                    tool_calls: Vec::new(),
                    usage: Some(TokenUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        ..Default::default()
                    }),
                    reasoning_content: None,
                })
            }
        }

        impl zeroclaw_api::attribution::Attributable for WarmupDuringChat {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Attributable::role(&self.0)
            }

            fn alias(&self) -> &str {
                "warmup-parent"
            }
        }

        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let provider = WarmupDuringChat(
            crate::anthropic::AnthropicModelProvider::builder("sub_alias")
                .auth_profile(auth)
                .build(),
        );
        let messages = [ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "m1",
                None,
            )
            .await;
        assert_eq!(
            outcome.result.unwrap().response.text.as_deref(),
            Some("valid response")
        );
        assert_eq!(outcome.accounting.attempts().len(), 1);
        assert_eq!(
            outcome.accounting.attempts()[0].provider_ref(),
            "warmup-parent"
        );
        assert!(matches!(
            outcome.accounting.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::Complete(usage)
                if usage.input_tokens == Some(10) && usage.output_tokens == Some(5)
        ));
        assert_eq!(
            outcome.accounting.accounting_state(),
            crate::dispatch::CallAccountingState::Complete
        );
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_covers_padded_selector_and_wrong_provider() {
        let proxy = CredentialProxy::start().await;
        for (recorded_provider, recorded_name, alias) in [
            ("anthropic", "other_name", "sub_alias"),
            ("other", "sub_alias", "sub_alias"),
            ("anthropic", "sub_alias", " sub_alias "),
        ] {
            let (_state, auth) = credential_binding_fixture(recorded_provider, recorded_name);
            let provider = ReliableModelProvider::new_with_entries(
                "test",
                vec![credential_binding_entry(&auth, alias, "m1")],
                2,
                1,
            );
            let scope = crate::dispatch::AccountedChatScope::new();
            let error = scope
                .scope(
                    ProviderDispatch::from_ref(&provider)
                        .chat_with_system(None, "hello", "m1", None),
                )
                .await
                .unwrap_err();
            assert!(has_typed_non_retryable_marker(&error), "{alias}: {error:#}");
            assert_eq!(scope.take().attempts().len(), 1);
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[derive(Clone, Copy, Debug)]
    enum CredentialFailureMethod {
        System,
        History,
        Tools,
        Policy,
    }

    impl CredentialFailureMethod {
        async fn invoke(self, provider: &ReliableModelProvider) -> anyhow::Result<String> {
            let messages = [ChatMessage::user("hello")];
            match self {
                Self::System => provider.chat_with_system(None, "hello", "m1", None).await,
                Self::History => provider.chat_with_history(&messages, "m1", None).await,
                Self::Tools => provider
                    .chat_with_tools(&messages, &[], "m1", None)
                    .await
                    .map(|response| response.text.unwrap_or_default()),
                Self::Policy => provider
                    .chat_with_tool_round_policy(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "m1",
                        None,
                        zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                    )
                    .await
                    .map(|response| response.text.unwrap_or_default()),
            }
        }
    }

    #[derive(Debug)]
    struct GenericNestedCause {
        code: u8,
    }

    impl std::fmt::Display for GenericNestedCause {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "synthetic nested cause {}", self.code)
        }
    }

    impl std::error::Error for GenericNestedCause {}

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RecordingCallback {
        Source,
        Display,
        Drop,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RecordingLockState {
        Available,
        Held,
        NoScope,
    }

    type RecordingObservations = Arc<ParkingMutex<Vec<(RecordingCallback, RecordingLockState)>>>;

    // Observe foreign callbacks without blocking, even on the unfixed path.
    #[derive(Debug)]
    struct RecordingProbeError {
        observations: RecordingObservations,
        inner: Option<StreamError>,
    }

    impl RecordingProbeError {
        fn observe(&self, callback: RecordingCallback) {
            let state = match RELIABLE_CALL_ACCOUNTING
                .try_with(|accounting| accounting.try_lock().is_some())
            {
                Ok(true) => RecordingLockState::Available,
                Ok(false) => RecordingLockState::Held,
                Err(_) => RecordingLockState::NoScope,
            };
            self.observations.lock().push((callback, state));
        }
    }

    impl std::fmt::Display for RecordingProbeError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.observe(RecordingCallback::Display);
            formatter.write_str("synthetic recording probe")
        }
    }

    impl std::error::Error for RecordingProbeError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.observe(RecordingCallback::Source);
            self.inner
                .as_ref()
                .map(|error| error as &(dyn std::error::Error + 'static))
        }
    }

    impl Drop for RecordingProbeError {
        fn drop(&mut self) {
            self.observe(RecordingCallback::Drop);
        }
    }

    struct RecordingProbeProvider {
        observations: RecordingObservations,
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
        refusal: bool,
    }

    impl ::zeroclaw_api::attribution::Attributable for RecordingProbeProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "recording-probe"
        }
    }

    #[async_trait]
    impl ModelProvider for RecordingProbeProvider {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("500 unexpected recording-probe replay")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            let observations = Arc::clone(&self.observations);
            let stream_calls = Arc::clone(&self.stream_calls);
            let refusal = self.refusal;
            let model = model.to_owned();
            Box::pin(stream::once(async move {
                stream_calls.fetch_add(1, Ordering::SeqCst);
                let inner = refusal.then(|| {
                    StreamError::ModelRefusal(Box::new(AnthropicRefusalError {
                        requested_model: model,
                        category: Some("synthetic".into()),
                        usage: Some(Box::new(four_case_usage(5, 1))),
                        attempted_candidate: None,
                        attempted_candidate_index: None,
                    }))
                });
                Err(StreamError::ModelProviderSource(Box::new(
                    crate::traits::NonRetryableProviderError::with_source(
                        "synthetic recording failure",
                        RecordingProbeError {
                            observations,
                            inner,
                        },
                    ),
                )))
            }))
        }
    }

    fn recording_probe_error(
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> anyhow::Error {
        runtime_stream_error_wrap(crate::traits::share_typed_stream_source(
            StreamError::ModelProviderSource(Box::new(
                crate::traits::NonRetryableProviderError::with_source(
                    "synthetic recording failure",
                    source,
                ),
            )),
        ))
    }

    #[tokio::test]
    async fn four_case_record_callbacks_run_outside_accounting_lock() {
        for refusal in [false, true] {
            let observations = Arc::new(ParkingMutex::new(Vec::new()));
            let stream_calls = Arc::new(AtomicUsize::new(0));
            let chat_calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![(
                    "lock.primary".into(),
                    Box::new(RecordingProbeProvider {
                        observations: Arc::clone(&observations),
                        stream_calls: Arc::clone(&stream_calls),
                        chat_calls: Arc::clone(&chat_calls),
                        refusal,
                    }),
                )],
                2,
                1,
            );
            let scope = crate::dispatch::AccountedChatScope::new();
            let (result, record_window) = scope
                .scope(async {
                    let dispatch = ProviderDispatch::from_ref(&provider);
                    let messages = [ChatMessage::user("synthetic question")];
                    let request = ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    };
                    let mut stream =
                        dispatch.stream_chat(request, "m1", None, StreamOptions::new(true));
                    let error =
                        runtime_stream_error_wrap(stream.next().await.unwrap().unwrap_err());
                    let start = observations.lock().len();
                    scope.record_stream_recovery_failure(&error);
                    let record_window = observations.lock()[start..].to_vec();
                    let seed =
                        refusal.then(|| crate::model_refusal_from_error(&error).unwrap().clone());
                    if let Some(seed) = &seed {
                        scope.record_stream_interruption_usage(
                            seed.usage.as_deref().unwrap().clone(),
                        );
                    }
                    drop(stream);
                    let result = if let Some(seed) = seed {
                        dispatch
                            .chat_after_stream_refusal_with_tool_round_policy(
                                request,
                                "m1",
                                None,
                                seed,
                                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                            )
                            .await
                    } else {
                        dispatch
                            .chat_with_tool_round_policy(
                                request,
                                "m1",
                                None,
                                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                            )
                            .await
                    };
                    (result, record_window)
                })
                .await;
            let report = scope.take();
            assert!(
                record_window
                    .iter()
                    .any(|(callback, _)| *callback == RecordingCallback::Display)
            );
            assert!(
                record_window
                    .iter()
                    .all(|(_, state)| *state == RecordingLockState::Available),
                "{record_window:?}"
            );
            assert!(
                observations
                    .lock()
                    .iter()
                    .all(|(_, state)| *state != RecordingLockState::Held)
            );
            let error = result.unwrap_err();
            assert!(has_typed_non_retryable_marker(&error));
            assert!(error.chain().any(|cause| cause.is::<RecordingProbeError>()));
            assert_four_case_owner(&error, "lock.primary");
            assert_eq!(report.attempts().len(), 1);
            assert_eq!(stream_calls.load(Ordering::SeqCst), 1);
            assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
            if refusal {
                let usage = crate::rejected_attempt_usage_from_error(&error).unwrap();
                assert_eq!(usage.input_tokens, Some(5));
                assert_eq!(usage.output_tokens, Some(1));
                assert_eq!(usage.cached_input_tokens, None);
                assert_eq!(usage.cache_creation_input_tokens, None);
                assert_eq!(
                    crate::model_refusal_from_error(&error)
                        .unwrap()
                        .category
                        .as_deref(),
                    Some("synthetic")
                );
            } else {
                assert!(matches!(
                    report.attempts()[0].outcome(),
                    crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: None }
                ));
            }
        }
    }

    #[tokio::test]
    async fn four_case_replaced_recorded_cause_drops_outside_accounting_lock() {
        let observations = Arc::new(ParkingMutex::new(Vec::new()));
        let scope = crate::dispatch::AccountedChatScope::new();
        scope
            .scope(async {
                let first = recording_probe_error(RecordingProbeError {
                    observations: Arc::clone(&observations),
                    inner: None,
                });
                assert!(
                    first
                        .chain()
                        .any(|cause| cause.is::<crate::traits::SharedProviderError>())
                );
                let first_diagnostic = provider_error_diagnostic(&first);
                scope.record_stream_recovery_failure(&first);
                drop(first);
                assert!(
                    !observations
                        .lock()
                        .iter()
                        .any(|(callback, _)| *callback == RecordingCallback::Drop)
                );
                let start = observations.lock().len();
                let second = recording_probe_error(GenericNestedCause { code: 7 })
                    .context("synthetic provider timeout");
                let second_diagnostic = provider_error_diagnostic(&second);
                assert_ne!(first_diagnostic, second_diagnostic);
                scope.record_stream_recovery_failure(&second);
                let drops: Vec<_> = observations.lock()[start..]
                    .iter()
                    .copied()
                    .filter(|(callback, _)| *callback == RecordingCallback::Drop)
                    .collect();
                assert_eq!(
                    drops,
                    vec![(RecordingCallback::Drop, RecordingLockState::Available)]
                );
                let (_, cause) = stream_recovery_terminal_cause().unwrap();
                assert_eq!(
                    cause
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<GenericNestedCause>())
                        .unwrap()
                        .code,
                    7
                );
                assert!(!cause.chain().any(|cause| cause.is::<RecordingProbeError>()));
                assert_eq!(
                    stream_recovery_failure_diagnostic().unwrap().1,
                    second_diagnostic
                );
            })
            .await;
        let _ = scope.take();
        assert!(
            observations
                .lock()
                .iter()
                .all(|(_, state)| *state != RecordingLockState::Held)
        );
    }

    #[test]
    fn four_case_record_without_scope_renders_no_diagnostic() {
        assert!(!has_reliable_call_accounting());
        let observations = Arc::new(ParkingMutex::new(Vec::new()));
        let error = recording_probe_error(RecordingProbeError {
            observations: Arc::clone(&observations),
            inner: None,
        });
        let start = observations.lock().len();
        crate::dispatch::AccountedChatScope::new().record_stream_recovery_failure(&error);
        let window = observations.lock()[start..].to_vec();
        assert!(
            !window
                .iter()
                .any(|(callback, _)| *callback == RecordingCallback::Display)
        );
        assert!(
            window
                .iter()
                .any(|(callback, _)| *callback == RecordingCallback::Source)
        );
        assert!(
            window
                .iter()
                .all(|(_, state)| *state == RecordingLockState::NoScope)
        );
    }

    struct GenericTypedStreamProvider {
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
        typed: bool,
    }

    fn generic_fixture_stream_error(typed: bool) -> StreamError {
        let source: Box<dyn std::error::Error + Send + Sync> = if typed {
            Box::new(crate::traits::NonRetryableProviderError::with_source(
                "synthetic generic terminal",
                GenericNestedCause { code: 7 },
            ))
        } else {
            Box::new(GenericNestedCause { code: 9 })
        };
        StreamError::ModelProviderSource(source)
    }

    impl ::zeroclaw_api::attribution::Attributable for GenericTypedStreamProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "generic"
        }
    }

    #[async_trait]
    impl ModelProvider for GenericTypedStreamProvider {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("500 generic buffered failure")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> futures_util::stream::BoxStream<'static, crate::traits::StreamResult<StreamEvent>>
        {
            let stream_calls = Arc::clone(&self.stream_calls);
            let typed = self.typed;
            Box::pin(futures_util::stream::once(async move {
                stream_calls.fetch_add(1, Ordering::SeqCst);
                Err(generic_fixture_stream_error(typed))
            }))
        }

        fn stream_chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
            let stream_calls = Arc::clone(&self.stream_calls);
            let typed = self.typed;
            Box::pin(stream::once(async move {
                stream_calls.fetch_add(1, Ordering::SeqCst);
                Err(generic_fixture_stream_error(typed))
            }))
        }
    }

    struct GenericRecoveryObservation {
        result: anyhow::Result<String>,
        shared: bool,
        top_nested_code: Option<u8>,
        initial_display: String,
    }

    async fn generic_stream_recovery(
        provider: &ReliableModelProvider,
        scope: &crate::dispatch::AccountedChatScope,
        method: CredentialFailureMethod,
    ) -> GenericRecoveryObservation {
        generic_stream_recovery_with_messages(
            provider,
            scope,
            method,
            &[ChatMessage::user("hello")],
        )
        .await
    }

    async fn generic_stream_recovery_with_messages(
        provider: &ReliableModelProvider,
        scope: &crate::dispatch::AccountedChatScope,
        method: CredentialFailureMethod,
        messages: &[ChatMessage],
    ) -> GenericRecoveryObservation {
        scope
            .scope(async {
                let dispatch = ProviderDispatch::from_ref(provider);
                let mut stream = dispatch.stream_chat(
                    ChatRequest {
                        messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "m1",
                    None,
                    StreamOptions::new(true),
                );
                let error = stream.next().await.unwrap().unwrap_err();
                let StreamError::ModelProviderSource(source) = &error else {
                    panic!("unexpected stream variant: {error:?}")
                };
                let shared = source.is::<crate::traits::SharedProviderError>();
                let initial_display = error.to_string();
                let top_nested_code = source
                    .downcast_ref::<GenericNestedCause>()
                    .map(|cause| cause.code);
                let error = runtime_stream_error_wrap(error);
                scope.record_stream_recovery_failure(&error);
                drop(stream);
                let result = match method {
                    CredentialFailureMethod::System => {
                        dispatch.chat_with_system(None, "hello", "m1", None).await
                    }
                    CredentialFailureMethod::History => {
                        dispatch.chat_with_history(messages, "m1", None).await
                    }
                    CredentialFailureMethod::Tools => dispatch
                        .chat_with_tools(messages, &[], "m1", None)
                        .await
                        .map(|r| r.text.unwrap_or_default()),
                    CredentialFailureMethod::Policy => dispatch
                        .chat_with_tool_round_policy(
                            ChatRequest {
                                messages,
                                tools: None,
                                thinking_level: None,
                                thinking: None,
                            },
                            "m1",
                            None,
                            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                        )
                        .await
                        .map(|r| r.text.unwrap_or_default()),
                };
                GenericRecoveryObservation {
                    result,
                    shared,
                    top_nested_code,
                    initial_display,
                }
            })
            .await
    }

    #[derive(Clone, Copy)]
    enum FourCaseEmpty {
        Typed,
        Unmarked,
        WithUsage,
    }

    struct FourCaseEmptyProvider {
        calls: Arc<AtomicUsize>,
        result: FourCaseEmpty,
    }

    impl ::zeroclaw_api::attribution::Attributable for FourCaseEmptyProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "four-case-empty"
        }
    }

    impl FourCaseEmptyProvider {
        fn response(&self) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.result {
                FourCaseEmpty::Typed => Err(anyhow::Error::new(
                    crate::traits::NonRetryableProviderError::with_source(
                        "completed, do not repeat",
                        zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion,
                    ),
                )),
                FourCaseEmpty::Unmarked => Err(anyhow::Error::new(
                    zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion,
                )),
                FourCaseEmpty::WithUsage => Ok(ChatResponse {
                    text: None,
                    tool_calls: Vec::new(),
                    usage: Some(four_case_usage(3, 2)),
                    reasoning_content: None,
                }),
            }
        }
    }

    #[async_trait]
    impl ModelProvider for FourCaseEmptyProvider {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.response().map(|r| r.text.unwrap_or_default())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.response()
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.response()
        }
    }

    fn four_case_usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..TokenUsage::default()
        }
    }

    fn four_case_buffered(calls: &Arc<AtomicUsize>, succeeds: bool) -> Box<dyn ModelProvider> {
        Box::new(MockModelProvider {
            calls: Arc::clone(calls),
            fail_until_attempt: if succeeds { 0 } else { usize::MAX },
            response: "four-case success",
            error: "500 actual A failure",
        })
    }

    fn assert_four_case_owner(error: &anyhow::Error, provider: &str) {
        assert_eq!(
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                .unwrap()
                .provider(),
            Some(provider),
            "{error:#}"
        );
    }

    const FOUR_CASE_METHODS: [CredentialFailureMethod; 4] = [
        CredentialFailureMethod::System,
        CredentialFailureMethod::History,
        CredentialFailureMethod::Tools,
        CredentialFailureMethod::Policy,
    ];
    const FOUR_CASE_STRUCTURED_METHODS: [CredentialFailureMethod; 2] = [
        CredentialFailureMethod::Tools,
        CredentialFailureMethod::Policy,
    ];

    #[tokio::test]
    async fn four_case_typed_empty_never_retries_same_entry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "typed.empty".into(),
                Box::new(FourCaseEmptyProvider {
                    calls: Arc::clone(&calls),
                    result: FourCaseEmpty::Typed,
                }),
            )],
            1,
            1,
        );
        for (index, method) in FOUR_CASE_METHODS.into_iter().enumerate() {
            let error = method.invoke(&provider).await.unwrap_err();
            assert_eq!(
                calls.load(Ordering::SeqCst),
                index + 1,
                "{method:?}: {error:#}"
            );
            assert!(has_typed_non_retryable_marker(&error));
            assert!(is_semantic_empty_completion_error(&error));
            assert_four_case_owner(&error, "typed.empty");
            assert!(!provider.provider_cooldown_active("typed.empty"));
        }
    }

    #[tokio::test]
    async fn four_case_typed_empty_excludes_same_key_not_distinct_fallback() {
        for method in FOUR_CASE_METHODS {
            let x = Arc::new(AtomicUsize::new(0));
            let s = Arc::new(AtomicUsize::new(0));
            let b = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new_pinned_for_test(
                "test",
                vec![
                    (
                        "typed.alias",
                        "typed.alias",
                        "m1",
                        Arc::new(FourCaseEmptyProvider {
                            calls: Arc::clone(&x),
                            result: FourCaseEmpty::Typed,
                        }) as Arc<dyn ModelProvider>,
                    ),
                    (
                        "typed.alias",
                        "typed.alias",
                        "m2",
                        Arc::from(four_case_buffered(&s, true)),
                    ),
                    (
                        "stub.b",
                        "stub.b",
                        "m1",
                        Arc::from(four_case_buffered(&b, true)),
                    ),
                ],
                0,
                1,
            );
            assert_eq!(method.invoke(&provider).await.unwrap(), "four-case success");
            assert_eq!(s.load(Ordering::SeqCst), 0, "{method:?}: same key replayed");
            assert_eq!(x.load(Ordering::SeqCst), 1);
            assert_eq!(b.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn four_case_typed_empty_retains_prior_rejected_usage() {
        for method in FOUR_CASE_STRUCTURED_METHODS {
            let e = Arc::new(AtomicUsize::new(0));
            let x = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "stub.e".into(),
                        Box::new(FourCaseEmptyProvider {
                            calls: Arc::clone(&e),
                            result: FourCaseEmpty::WithUsage,
                        }) as Box<dyn ModelProvider>,
                    ),
                    (
                        "typed.x".into(),
                        Box::new(FourCaseEmptyProvider {
                            calls: Arc::clone(&x),
                            result: FourCaseEmpty::Typed,
                        }),
                    ),
                ],
                0,
                1,
            );
            let error = method.invoke(&provider).await.unwrap_err();
            assert!(
                has_typed_non_retryable_marker(&error),
                "{method:?}: {error:#}"
            );
            assert!(is_semantic_empty_completion_error(&error));
            assert_four_case_owner(&error, "typed.x");
            let usage = crate::rejected_attempt_usage_from_error(&error).unwrap();
            assert_eq!(usage.input_tokens, Some(3));
            assert_eq!(usage.output_tokens, Some(2));
            assert_eq!(e.load(Ordering::SeqCst), 1);
            assert_eq!(x.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn four_case_empty_controls_preserve_later_failure_and_unmarked_retry() {
        for method in FOUR_CASE_METHODS {
            let x = Arc::new(AtomicUsize::new(0));
            let l = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "typed.x".into(),
                        Box::new(FourCaseEmptyProvider {
                            calls: x,
                            result: FourCaseEmpty::Typed,
                        }) as Box<dyn ModelProvider>,
                    ),
                    ("stub.l".into(), four_case_buffered(&l, false)),
                ],
                0,
                1,
            );
            let error = method.invoke(&provider).await.unwrap_err();
            assert_four_case_owner(&error, "stub.l");
            assert!(!has_typed_non_retryable_marker(&error));
            assert_eq!(l.load(Ordering::SeqCst), 1);
            assert!(
                error
                    .chain()
                    .last()
                    .unwrap()
                    .to_string()
                    .contains("actual A failure")
            );
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![(
                    "empty".into(),
                    Box::new(FourCaseEmptyProvider {
                        calls: Arc::clone(&calls),
                        result: FourCaseEmpty::Unmarked,
                    }),
                )],
                1,
                1,
            );
            let error = method.invoke(&provider).await.unwrap_err();
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert!(
                error
                    .chain()
                    .any(|c| c.is::<ReliableSemanticEmptyCompletion>())
            );
            assert!(!has_typed_non_retryable_marker(&error));
        }
    }

    struct FourCaseNestedRefusalProvider {
        streams: Arc<AtomicUsize>,
        chats: Arc<AtomicUsize>,
        transparent: bool,
    }

    impl ::zeroclaw_api::attribution::Attributable for FourCaseNestedRefusalProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "four-case-refusal"
        }
    }

    #[async_trait]
    impl ModelProvider for FourCaseNestedRefusalProvider {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.chats.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("500 unexpected refusal replay")
        }
        fn supports_streaming(&self) -> bool {
            true
        }
        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            let streams = Arc::clone(&self.streams);
            let model = model.to_string();
            let transparent = self.transparent;
            Box::pin(stream::once(async move {
                streams.fetch_add(1, Ordering::SeqCst);
                let refusal = AnthropicRefusalError {
                    requested_model: model,
                    category: Some("synthetic".into()),
                    usage: Some(Box::new(four_case_usage(5, 1))),
                    attempted_candidate: None,
                    attempted_candidate_index: None,
                };
                let cause = if transparent {
                    crate::traits::NonRetryableProviderError::with_source(
                        "synthetic nested refusal",
                        StreamError::ModelRefusal(Box::new(refusal)),
                    )
                } else {
                    crate::traits::NonRetryableProviderError::with_source(
                        "synthetic nested refusal",
                        refusal,
                    )
                };
                Err(StreamError::ModelProviderSource(Box::new(cause)))
            }))
        }
    }

    async fn four_case_refusal_recovery(
        provider: &Arc<ReliableModelProvider>,
        scope: &crate::dispatch::AccountedChatScope,
        owned: bool,
        explicit_policy: bool,
    ) -> anyhow::Result<ChatResponse> {
        four_case_refusal_recovery_with_messages(
            provider,
            scope,
            owned,
            explicit_policy,
            true,
            &[ChatMessage::user("hello")],
        )
        .await
    }

    async fn four_case_refusal_recovery_with_messages(
        provider: &Arc<ReliableModelProvider>,
        scope: &crate::dispatch::AccountedChatScope,
        owned: bool,
        explicit_policy: bool,
        seed: bool,
        messages: &[ChatMessage],
    ) -> anyhow::Result<ChatResponse> {
        scope
            .scope(async {
                macro_rules! recover {
                    ($dispatch:expr) => {{
                        let dispatch = $dispatch;
                        let request = ChatRequest {
                            messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        };
                        let mut stream =
                            dispatch.stream_chat(request, "m1", None, StreamOptions::new(true));
                        let error =
                            runtime_stream_error_wrap(stream.next().await.unwrap().unwrap_err());
                        scope.record_stream_recovery_failure(&error);
                        let refusal = crate::model_refusal_from_error(&error).unwrap().clone();
                        scope.record_stream_interruption_usage(
                            refusal.usage.as_deref().unwrap().clone(),
                        );
                        drop(stream);
                        let request = ChatRequest {
                            messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        };
                        if !seed {
                            dispatch
                                .chat_with_tool_round_policy(
                                    request,
                                    "m1",
                                    None,
                                    zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                                )
                                .await
                        } else if explicit_policy {
                            dispatch
                                .chat_after_stream_refusal_with_tool_round_policy(
                                    request,
                                    "m1",
                                    None,
                                    refusal,
                                    zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                                )
                                .await
                        } else {
                            dispatch
                                .chat_after_stream_refusal(request, "m1", None, refusal)
                                .await
                        }
                    }};
                }
                if owned {
                    let provider: Arc<dyn ModelProvider> =
                        Arc::clone(provider) as Arc<dyn ModelProvider>;
                    recover!(ProviderDispatch::new(provider))
                } else {
                    recover!(ProviderDispatch::from_ref(provider.as_ref()))
                }
            })
            .await
    }

    #[tokio::test]
    async fn four_case_nested_refusal_retains_original_cause_all_dispatch_forms() {
        for owned in [false, true] {
            for explicit_policy in [false, true] {
                let streams = Arc::new(AtomicUsize::new(0));
                let chats = Arc::new(AtomicUsize::new(0));
                let provider = Arc::new(ReliableModelProvider::new(
                    "test",
                    vec![(
                        "refusal.primary".into(),
                        Box::new(FourCaseNestedRefusalProvider {
                            streams: Arc::clone(&streams),
                            chats: Arc::clone(&chats),
                            transparent: false,
                        }),
                    )],
                    2,
                    1,
                ));
                let scope = crate::dispatch::AccountedChatScope::new();
                let error = four_case_refusal_recovery(&provider, &scope, owned, explicit_policy)
                    .await
                    .unwrap_err();
                assert!(
                    has_typed_non_retryable_marker(&error),
                    "owned={owned} policy={explicit_policy}: {error:#}"
                );
                let refusal = crate::model_refusal_from_error(&error).unwrap();
                assert_eq!(refusal.category.as_deref(), Some("synthetic"));
                assert_four_case_owner(&error, "refusal.primary");
                let usage = crate::rejected_attempt_usage_from_error(&error).unwrap();
                assert_eq!(usage.input_tokens, Some(5));
                assert_eq!(usage.output_tokens, Some(1));
                assert_eq!(scope.take().attempts().len(), 1);
                assert_eq!(streams.load(Ordering::SeqCst), 1);
                assert_eq!(chats.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test]
    async fn four_case_refusal_missing_metadata_preserves_healthy_predecessor() {
        for owned in [false, true] {
            let healthy = Arc::new(AtomicUsize::new(0));
            let chats = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(ReliableModelProvider::new(
                "test",
                vec![
                    ("refusal.healthy".into(), four_case_buffered(&healthy, true)),
                    (
                        "refusal.failed".into(),
                        Box::new(FourCaseNestedRefusalProvider {
                            streams: Arc::new(AtomicUsize::new(0)),
                            chats: Arc::clone(&chats),
                            transparent: false,
                        }),
                    ),
                ],
                0,
                1,
            ));
            let scope = crate::dispatch::AccountedChatScope::new();
            assert_eq!(
                four_case_refusal_recovery(&provider, &scope, owned, true)
                    .await
                    .unwrap()
                    .text
                    .as_deref(),
                Some("four-case success")
            );
            assert_eq!(healthy.load(Ordering::SeqCst), 1);
            assert_eq!(chats.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn four_case_refusal_later_actual_failure_supersedes_original() {
        for owned in [false, true] {
            let later = Arc::new(AtomicUsize::new(0));
            let chats = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "refusal.failed".into(),
                        Box::new(FourCaseNestedRefusalProvider {
                            streams: Arc::new(AtomicUsize::new(0)),
                            chats: Arc::clone(&chats),
                            transparent: false,
                        }) as Box<dyn ModelProvider>,
                    ),
                    ("refusal.later".into(), four_case_buffered(&later, false)),
                ],
                0,
                1,
            ));
            let scope = crate::dispatch::AccountedChatScope::new();
            let error = four_case_refusal_recovery(&provider, &scope, owned, true)
                .await
                .unwrap_err();
            assert_four_case_owner(&error, "refusal.later");
            assert!(!has_typed_non_retryable_marker(&error));
            assert_eq!(later.load(Ordering::SeqCst), 1);
            assert_eq!(chats.load(Ordering::SeqCst), 0);
            let usage = crate::rejected_attempt_usage_from_error(&error).unwrap();
            assert_eq!(usage.input_tokens, Some(5));
            assert_eq!(usage.output_tokens, Some(1));
        }
    }

    fn four_case_refusal_fixture(
        transparent: bool,
        streams: &Arc<AtomicUsize>,
        chats: &Arc<AtomicUsize>,
    ) -> Box<dyn ModelProvider> {
        Box::new(FourCaseNestedRefusalProvider {
            streams: Arc::clone(streams),
            chats: Arc::clone(chats),
            transparent,
        })
    }

    fn assert_four_case_refusal_usage(error: &anyhow::Error) {
        let usage = crate::rejected_attempt_usage_from_error(error).unwrap();
        assert_eq!(usage.input_tokens, Some(5));
        assert_eq!(usage.output_tokens, Some(1));
    }

    #[tokio::test]
    async fn four_case_transparent_refusal_retains_original_cause_all_dispatch_forms() {
        for owned in [false, true] {
            for explicit_policy in [false, true] {
                let streams = Arc::new(AtomicUsize::new(0));
                let chats = Arc::new(AtomicUsize::new(0));
                let provider = Arc::new(ReliableModelProvider::new(
                    "test",
                    vec![(
                        "refusal.primary".into(),
                        four_case_refusal_fixture(true, &streams, &chats),
                    )],
                    2,
                    1,
                ));
                let scope = crate::dispatch::AccountedChatScope::new();
                let error = four_case_refusal_recovery(&provider, &scope, owned, explicit_policy)
                    .await
                    .unwrap_err();
                assert!(has_typed_non_retryable_marker(&error), "{error:#}");
                assert_four_case_owner(&error, "refusal.primary");
                assert_eq!(
                    crate::model_refusal_from_error(&error)
                        .unwrap()
                        .category
                        .as_deref(),
                    Some("synthetic")
                );
                assert!(error.chain().any(|cause| matches!(
                    cause.downcast_ref::<StreamError>(),
                    Some(StreamError::ModelRefusal(_))
                )));
                assert!(
                    !error
                        .chain()
                        .any(|cause| cause.is::<AnthropicRefusalError>())
                );
                assert_four_case_refusal_usage(&error);
                assert_eq!(scope.take().attempts().len(), 1);
                assert_eq!(streams.load(Ordering::SeqCst), 1);
                assert_eq!(chats.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test]
    async fn four_case_transparent_refusal_fallback_controls() {
        for owned in [false, true] {
            for healthy_first in [false, true] {
                let streams = Arc::new(AtomicUsize::new(0));
                let chats = Arc::new(AtomicUsize::new(0));
                let other = Arc::new(AtomicUsize::new(0));
                let mut entries = vec![(
                    "refusal.failed".into(),
                    four_case_refusal_fixture(true, &streams, &chats),
                )];
                let buffered = (
                    if healthy_first {
                        "refusal.healthy"
                    } else {
                        "refusal.later"
                    }
                    .into(),
                    four_case_buffered(&other, healthy_first),
                );
                if healthy_first {
                    entries.insert(0, buffered);
                } else {
                    entries.push(buffered);
                }
                let provider = Arc::new(ReliableModelProvider::new("test", entries, 0, 1));
                let scope = crate::dispatch::AccountedChatScope::new();
                let result = four_case_refusal_recovery(&provider, &scope, owned, true).await;
                if healthy_first {
                    assert_eq!(result.unwrap().text.as_deref(), Some("four-case success"));
                } else {
                    let error = result.unwrap_err();
                    assert_four_case_owner(&error, "refusal.later");
                    assert!(!has_typed_non_retryable_marker(&error));
                    assert_four_case_refusal_usage(&error);
                }
                assert_eq!(other.load(Ordering::SeqCst), 1);
                assert_eq!(chats.load(Ordering::SeqCst), 0);
            }
            let streams = Arc::new(AtomicUsize::new(0));
            let chats = Arc::new(AtomicUsize::new(0));
            let sibling = Arc::new(AtomicUsize::new(0));
            let fallback = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(ReliableModelProvider::new_pinned_for_test(
                "test",
                vec![
                    (
                        "refusal.alias",
                        "refusal.alias",
                        "m1",
                        Arc::from(four_case_refusal_fixture(true, &streams, &chats)),
                    ),
                    (
                        "refusal.alias",
                        "refusal.alias",
                        "m2",
                        Arc::from(four_case_buffered(&sibling, true)),
                    ),
                    (
                        "stub.b",
                        "stub.b",
                        "m1",
                        Arc::from(four_case_buffered(&fallback, true)),
                    ),
                ],
                0,
                1,
            ));
            let scope = crate::dispatch::AccountedChatScope::new();
            assert_eq!(
                four_case_refusal_recovery(&provider, &scope, owned, true)
                    .await
                    .unwrap()
                    .text
                    .as_deref(),
                Some("four-case success")
            );
            assert_eq!(fallback.load(Ordering::SeqCst), 1);
            assert_eq!(sibling.load(Ordering::SeqCst), 0);
            assert_eq!(chats.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn four_case_refusal_without_seed_keeps_recorded_cause() {
        for transparent in [false, true] {
            for owned in [false, true] {
                let streams = Arc::new(AtomicUsize::new(0));
                let chats = Arc::new(AtomicUsize::new(0));
                let provider = Arc::new(ReliableModelProvider::new(
                    "test",
                    vec![(
                        "refusal.primary".into(),
                        four_case_refusal_fixture(transparent, &streams, &chats),
                    )],
                    2,
                    1,
                ));
                let scope = crate::dispatch::AccountedChatScope::new();
                let error = four_case_refusal_recovery_with_messages(
                    &provider,
                    &scope,
                    owned,
                    true,
                    false,
                    &[ChatMessage::user("hello")],
                )
                .await
                .unwrap_err();
                assert!(has_typed_non_retryable_marker(&error), "{error:#}");
                assert_four_case_owner(&error, "refusal.primary");
                assert!(crate::model_refusal_from_error(&error).is_some());
                if crate::rejected_attempt_usage_from_error(&error).is_some() {
                    assert_four_case_refusal_usage(&error);
                }
                assert_eq!(chats.load(Ordering::SeqCst), 0);
                assert_eq!(scope.take().attempts().len(), 1);
            }
        }
    }

    fn four_case_context_messages() -> [ChatMessage; 3] {
        [
            ChatMessage::user("old question"),
            ChatMessage::assistant("old answer"),
            ChatMessage::user("current question"),
        ]
    }

    fn four_case_overflow(calls: &Arc<AtomicUsize>) -> Box<dyn ModelProvider> {
        Box::new(ContextOverflowMock {
            calls: Arc::clone(calls),
            fail_until_attempt: usize::MAX,
            post_context_error: None,
            message_counts: parking_lot::Mutex::new(Vec::new()),
        })
    }

    #[tokio::test]
    async fn four_case_context_overflow_after_typed_stream_keeps_actual_cause() {
        for method in [
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let streams = Arc::new(AtomicUsize::new(0));
            let chats = Arc::new(AtomicUsize::new(0));
            let ctx = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "attr.g".into(),
                        Box::new(GenericTypedStreamProvider {
                            stream_calls: Arc::clone(&streams),
                            chat_calls: Arc::clone(&chats),
                            typed: true,
                        }) as Box<dyn ModelProvider>,
                    ),
                    ("ctx.b".into(), four_case_overflow(&ctx)),
                ],
                0,
                1,
            );
            let scope = crate::dispatch::AccountedChatScope::new();
            let (error, truncated) = scope_provider_fallback(async {
                let error = generic_stream_recovery_with_messages(
                    &provider,
                    &scope,
                    method,
                    &four_case_context_messages(),
                )
                .await
                .result
                .unwrap_err();
                (error, take_last_provider_context_truncation())
            })
            .await;
            assert_four_case_owner(&error, "ctx.b");
            assert!(!has_typed_non_retryable_marker(&error));
            assert!(!error.chain().any(|cause| cause.is::<GenericNestedCause>()));
            assert!(is_context_window_exceeded(&error));
            assert_eq!(
                error
                    .chain()
                    .find_map(|c| c.downcast_ref::<ReliableProviderTerminalFailure>())
                    .unwrap()
                    .kind(),
                ReliableProviderTerminalFailureKind::ContextWindow
            );
            assert!(error.to_string().contains("context_window"));
            assert!(!error.to_string().contains("8968 tokens"));
            assert!(truncated);
            assert_eq!(ctx.load(Ordering::SeqCst), 1);
            assert_eq!(streams.load(Ordering::SeqCst), 1);
            assert_eq!(chats.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn four_case_context_overflow_after_refusal_keeps_actual_cause() {
        for transparent in [false, true] {
            for owned in [false, true] {
                let streams = Arc::new(AtomicUsize::new(0));
                let chats = Arc::new(AtomicUsize::new(0));
                let ctx = Arc::new(AtomicUsize::new(0));
                let provider = Arc::new(ReliableModelProvider::new(
                    "test",
                    vec![
                        (
                            "refusal.primary".into(),
                            four_case_refusal_fixture(transparent, &streams, &chats),
                        ),
                        ("ctx.b".into(), four_case_overflow(&ctx)),
                    ],
                    0,
                    1,
                ));
                let scope = crate::dispatch::AccountedChatScope::new();
                let error = four_case_refusal_recovery_with_messages(
                    &provider,
                    &scope,
                    owned,
                    true,
                    true,
                    &four_case_context_messages(),
                )
                .await
                .unwrap_err();
                assert_four_case_owner(&error, "ctx.b");
                assert!(!has_typed_non_retryable_marker(&error));
                assert!(crate::model_refusal_from_error(&error).is_none());
                assert_four_case_refusal_usage(&error);
                assert!(is_context_window_exceeded(&error));
                assert_eq!(ctx.load(Ordering::SeqCst), 1);
                assert_eq!(chats.load(Ordering::SeqCst), 0);
            }
        }
    }

    async fn four_case_context_call(
        provider: &ReliableModelProvider,
        method: CredentialFailureMethod,
        messages: &[ChatMessage],
    ) -> anyhow::Result<String> {
        match method {
            CredentialFailureMethod::System => {
                provider
                    .chat_with_system(None, "current question", "m1", None)
                    .await
            }
            CredentialFailureMethod::History => {
                provider.chat_with_history(messages, "m1", None).await
            }
            CredentialFailureMethod::Tools => provider
                .chat_with_tools(messages, &[], "m1", None)
                .await
                .map(|r| r.text.unwrap_or_default()),
            CredentialFailureMethod::Policy => provider
                .chat(
                    ChatRequest {
                        messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "m1",
                    None,
                )
                .await
                .map(|r| r.text.unwrap_or_default()),
        }
    }

    #[tokio::test]
    async fn four_case_context_overflow_plain_zero_budget_keeps_actual_cause() {
        for method in [
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = all_non_stream_context_overflow_provider(Arc::clone(&calls));
            let error = four_case_context_call(&provider, method, &four_case_context_messages())
                .await
                .unwrap_err();
            assert_four_case_owner(&error, "local");
            assert_eq!(
                error
                    .chain()
                    .find_map(|c| c.downcast_ref::<ReliableProviderTerminalFailure>())
                    .unwrap()
                    .kind(),
                ReliableProviderTerminalFailureKind::ContextWindow
            );
            assert!(is_context_window_exceeded(&error));
            assert_single_safe_context_failure(error, &calls);
        }
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                ("plain.a".into(), four_case_buffered(&first, false)),
                ("plain.b".into(), four_case_overflow(&second)),
            ],
            0,
            1,
        );
        let error = four_case_context_call(
            &provider,
            CredentialFailureMethod::History,
            &four_case_context_messages(),
        )
        .await
        .unwrap_err();
        assert_four_case_owner(&error, "plain.b");
        assert!(is_context_window_exceeded(&error));
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 1);
    }

    struct FourCaseObservedContext {
        inner: ContextOverflowMock,
        histories: Arc<ParkingMutex<Vec<Vec<ChatMessage>>>>,
    }

    impl ::zeroclaw_api::attribution::Attributable for FourCaseObservedContext {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            self.inner.role()
        }
        fn alias(&self) -> &str {
            "four-case-context"
        }
    }

    #[async_trait]
    impl ModelProvider for FourCaseObservedContext {
        async fn chat_with_system(
            &self,
            system: Option<&str>,
            message: &str,
            model: &str,
            temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.inner
                .chat_with_system(system, message, model, temperature)
                .await
        }
        async fn chat_with_history(
            &self,
            messages: &[ChatMessage],
            model: &str,
            temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.histories.lock().push(messages.to_vec());
            self.inner
                .chat_with_history(messages, model, temperature)
                .await
        }
        async fn chat(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.histories.lock().push(request.messages.to_vec());
            self.inner.chat(request, model, temperature).await
        }
    }

    #[tokio::test]
    async fn four_case_context_overflow_controls() {
        for method in [
            CredentialFailureMethod::History,
            CredentialFailureMethod::Policy,
        ] {
            for scenario in 0..3 {
                let streams = Arc::new(AtomicUsize::new(0));
                let chats = Arc::new(AtomicUsize::new(0));
                let calls = Arc::new(AtomicUsize::new(0));
                let histories = Arc::new(ParkingMutex::new(Vec::new()));
                let later_calls = Arc::new(AtomicUsize::new(0));
                let later_histories = Arc::new(ParkingMutex::new(Vec::new()));
                let mut entries = vec![
                    (
                        "attr.g".into(),
                        Box::new(GenericTypedStreamProvider {
                            stream_calls: streams,
                            chat_calls: chats,
                            typed: true,
                        }) as Box<dyn ModelProvider>,
                    ),
                    (
                        "ctx.b".into(),
                        Box::new(FourCaseObservedContext {
                            inner: ContextOverflowMock {
                                calls: Arc::clone(&calls),
                                fail_until_attempt: if scenario == 0 { usize::MAX } else { 1 },
                                post_context_error: if scenario == 2 {
                                    Some("500 later actual failure")
                                } else {
                                    None
                                },
                                message_counts: ParkingMutex::new(Vec::new()),
                            },
                            histories: Arc::clone(&histories),
                        }) as Box<dyn ModelProvider>,
                    ),
                ];
                if scenario == 0 {
                    entries.push((
                        "ctx.c".into(),
                        Box::new(FourCaseObservedContext {
                            inner: ContextOverflowMock {
                                calls: Arc::clone(&later_calls),
                                fail_until_attempt: 0,
                                post_context_error: None,
                                message_counts: ParkingMutex::new(Vec::new()),
                            },
                            histories: Arc::clone(&later_histories),
                        }),
                    ));
                }
                let provider = ReliableModelProvider::new(
                    "test",
                    entries,
                    if scenario == 0 { 0 } else { 1 },
                    1,
                );
                let scope = crate::dispatch::AccountedChatScope::new();
                let (result, truncated, fallback) = scope_provider_fallback(async {
                    let result = generic_stream_recovery_with_messages(
                        &provider,
                        &scope,
                        method,
                        &four_case_context_messages(),
                    )
                    .await
                    .result;
                    (
                        result,
                        take_last_provider_context_truncation(),
                        take_last_provider_fallback_attribution(),
                    )
                })
                .await;
                if scenario == 2 {
                    let error = result.unwrap_err();
                    assert_four_case_owner(&error, "ctx.b");
                    assert!(
                        error
                            .chain()
                            .last()
                            .unwrap()
                            .to_string()
                            .contains("500 later actual failure")
                    );
                    assert!(!is_context_window_exceeded(&error));
                } else {
                    assert_eq!(result.unwrap(), "recovered after truncation");
                }
                assert!(truncated);
                if scenario == 0 {
                    assert_eq!(calls.load(Ordering::SeqCst), 1);
                    assert_eq!(later_calls.load(Ordering::SeqCst), 1);
                    assert!(later_histories.lock()[0].len() < histories.lock()[0].len());
                    assert_eq!(
                        later_histories.lock()[0].last().unwrap().content,
                        "current question"
                    );
                    assert_eq!(fallback.unwrap().actual_candidate, "ctx.c");
                } else {
                    assert_eq!(calls.load(Ordering::SeqCst), 2);
                    let histories = histories.lock();
                    assert!(histories[1].len() < histories[0].len());
                }
            }
        }
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::Policy,
        ] {
            let ctx = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "attr.g".into(),
                        Box::new(GenericTypedStreamProvider {
                            stream_calls: Arc::new(AtomicUsize::new(0)),
                            chat_calls: Arc::new(AtomicUsize::new(0)),
                            typed: true,
                        }) as Box<dyn ModelProvider>,
                    ),
                    ("ctx.b".into(), four_case_overflow(&ctx)),
                ],
                0,
                1,
            );
            let scope = crate::dispatch::AccountedChatScope::new();
            let error = generic_stream_recovery_with_messages(
                &provider,
                &scope,
                method,
                &[ChatMessage::user("current question")],
            )
            .await
            .result
            .unwrap_err();
            assert_four_case_owner(&error, "ctx.b");
            assert_eq!(ctx.load(Ordering::SeqCst), 1);
            assert!(error.to_string().contains(
                if matches!(method, CredentialFailureMethod::System) {
                    "Request exceeds model context window."
                } else {
                    "cannot be reduced without breaking message/tool pairing"
                }
            ));
        }
    }

    async fn four_case_attribution(method: CredentialFailureMethod, typed: bool) {
        let a = Arc::new(AtomicUsize::new(0));
        let g = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                ("attr.a".into(), four_case_buffered(&a, false)),
                (
                    "attr.g".into(),
                    Box::new(GenericTypedStreamProvider {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&g),
                        typed,
                    }),
                ),
            ],
            0,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = generic_stream_recovery(&provider, &scope, method)
            .await
            .result
            .unwrap_err();
        assert_four_case_owner(&error, "attr.a");
        assert_eq!(a.load(Ordering::SeqCst), 1);
        assert_eq!(g.load(Ordering::SeqCst), 0);
        assert!(
            error
                .chain()
                .last()
                .unwrap()
                .to_string()
                .contains("actual A failure")
        );
        assert!(!has_typed_non_retryable_marker(&error));
    }

    #[tokio::test]
    async fn four_case_cause_owner_pair_typed_system_history() {
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::History,
        ] {
            four_case_attribution(method, true).await;
        }
    }

    #[tokio::test]
    async fn four_case_cause_owner_pair_typed_tools_policy() {
        for method in FOUR_CASE_STRUCTURED_METHODS {
            four_case_attribution(method, true).await;
        }
    }

    #[tokio::test]
    async fn four_case_cause_owner_pair_untyped_tools_policy() {
        for method in FOUR_CASE_STRUCTURED_METHODS {
            four_case_attribution(method, false).await;
        }
    }

    #[tokio::test]
    async fn four_case_attribution_success_and_diagnostic_only_controls() {
        for method in FOUR_CASE_STRUCTURED_METHODS {
            for cooldown in [false, true] {
                let a = Arc::new(AtomicUsize::new(0));
                let g = Arc::new(AtomicUsize::new(0));
                let provider = ReliableModelProvider::new(
                    "test",
                    vec![
                        ("attr.b".into(), four_case_buffered(&a, true)),
                        (
                            "attr.g".into(),
                            Box::new(GenericTypedStreamProvider {
                                stream_calls: Arc::new(AtomicUsize::new(0)),
                                chat_calls: Arc::clone(&g),
                                typed: false,
                            }),
                        ),
                    ],
                    0,
                    1,
                );
                if cooldown {
                    provider.set_rate_limit_cooldown(
                        "attr.b",
                        &anyhow::Error::msg("429 retry-after: 60"),
                    );
                }
                let scope = crate::dispatch::AccountedChatScope::new();
                let result = generic_stream_recovery(&provider, &scope, method)
                    .await
                    .result;
                if cooldown {
                    assert_four_case_owner(&result.unwrap_err(), "attr.g");
                    assert_eq!(a.load(Ordering::SeqCst), 0);
                } else {
                    assert_eq!(result.unwrap(), "four-case success");
                    assert_eq!(a.load(Ordering::SeqCst), 1);
                }
                assert_eq!(g.load(Ordering::SeqCst), 0);
            }
        }
    }

    async fn four_case_nested_owner(
        inner_has_a: bool,
        outer_has_z: bool,
        a_succeeds: bool,
        method: CredentialFailureMethod,
    ) {
        let a = Arc::new(AtomicUsize::new(0));
        let g = Arc::new(AtomicUsize::new(0));
        let z = Arc::new(AtomicUsize::new(0));
        let mut inner_entries = Vec::new();
        if inner_has_a {
            inner_entries.push(("inner.a".into(), four_case_buffered(&a, a_succeeds)));
        }
        inner_entries.push((
            "inner.g".into(),
            Box::new(GenericTypedStreamProvider {
                stream_calls: Arc::new(AtomicUsize::new(0)),
                chat_calls: Arc::clone(&g),
                typed: true,
            }) as Box<dyn ModelProvider>,
        ));
        let inner = ReliableModelProvider::new("inner", inner_entries, 0, 1);
        let mut outer_entries = vec![(
            "outer.inner".into(),
            Box::new(inner) as Box<dyn ModelProvider>,
        )];
        if outer_has_z {
            outer_entries.push(("outer.z".into(), four_case_buffered(&z, true)));
        }
        let outer = ReliableModelProvider::new("outer", outer_entries, 0, 1);
        let scope = crate::dispatch::AccountedChatScope::new();
        let result = generic_stream_recovery(&outer, &scope, method).await.result;
        if outer_has_z {
            assert_eq!(result.unwrap(), "four-case success");
            assert_eq!(z.load(Ordering::SeqCst), 1);
            assert_eq!(a.load(Ordering::SeqCst), 0);
        } else {
            if a_succeeds {
                assert_eq!(result.unwrap(), "four-case success");
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .chain()
                        .last()
                        .unwrap()
                        .to_string()
                        .contains("actual A failure")
                );
            }
            assert_eq!(a.load(Ordering::SeqCst), 1);
        }
        assert_eq!(g.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn four_case_nested_owner_skips_only_its_failed_composite() {
        for method in FOUR_CASE_STRUCTURED_METHODS {
            four_case_nested_owner(true, true, false, method).await;
        }
    }

    #[tokio::test]
    async fn four_case_nested_owner_sole_outer_and_coincident_index_controls() {
        for method in FOUR_CASE_STRUCTURED_METHODS {
            four_case_nested_owner(true, false, false, method).await;
            four_case_nested_owner(true, false, true, method).await;
            four_case_nested_owner(false, true, false, method).await;
        }
    }

    fn assert_generic_terminal_cause(error: &anyhow::Error, provider: &str) {
        assert_eq!(
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                .unwrap()
                .provider(),
            Some(provider)
        );
        assert!(has_typed_non_retryable_marker(error), "{error:#}");
        assert_eq!(
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<GenericNestedCause>())
                .unwrap()
                .code,
            7
        );
    }

    #[tokio::test]
    async fn generic_typed_stream_cause_survives_all_buffered_entrypoints_without_replay() {
        let stream_calls = Arc::new(AtomicUsize::new(0));
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "generic.primary".into(),
                Box::new(GenericTypedStreamProvider {
                    stream_calls: Arc::clone(&stream_calls),
                    chat_calls: Arc::clone(&chat_calls),
                    typed: true,
                }),
            )],
            2,
            1,
        );
        let mut observations = Vec::new();
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let scope = crate::dispatch::AccountedChatScope::new();
            observations.push(generic_stream_recovery(&provider, &scope, method).await);
            let report = scope.take();
            assert_eq!(report.attempts().len(), 1);
            assert!(matches!(
                report.attempts()[0].outcome(),
                crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: None }
            ));
        }
        assert_eq!(stream_calls.load(Ordering::SeqCst), 4);
        assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
        assert!(!provider.provider_cooldown_active("generic.primary"));
        // Check the lost final cause before asserting its internal representation.
        for observation in observations {
            assert_generic_terminal_cause(&observation.result.unwrap_err(), "generic.primary");
            assert!(observation.shared);
            assert_eq!(
                observation.initial_display,
                "ModelProvider error: synthetic generic terminal"
            );
        }
    }

    #[tokio::test]
    async fn generic_typed_stream_cause_attributes_allowed_candidate() {
        let mut observations = Vec::new();
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let denied_calls = Arc::new(AtomicUsize::new(0));
            let stream_calls = Arc::new(AtomicUsize::new(0));
            let chat_calls = Arc::new(AtomicUsize::new(0));
            let later_calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "generic.denied".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::clone(&denied_calls),
                            fail_until_attempt: 0,
                            response: "denied",
                            error: "unused",
                        }),
                    ),
                    (
                        "generic.allowed".into(),
                        Box::new(GenericTypedStreamProvider {
                            stream_calls: Arc::clone(&stream_calls),
                            chat_calls: Arc::clone(&chat_calls),
                            typed: true,
                        }),
                    ),
                    (
                        "generic.later".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::clone(&later_calls),
                            fail_until_attempt: usize::MAX,
                            response: "unused",
                            error: "500 later actual failure",
                        }),
                    ),
                ],
                0,
                1,
            );
            let scope = crate::dispatch::AccountedChatScope::new();
            let observation = scope_provider_attempt_allowlist(
                Some(Arc::new(HashSet::from(["generic.allowed".to_string()]))),
                generic_stream_recovery(&provider, &scope, method),
            )
            .await;
            assert_eq!(denied_calls.load(Ordering::SeqCst), 0);
            assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
            assert_eq!(later_calls.load(Ordering::SeqCst), 0);
            assert_eq!(stream_calls.load(Ordering::SeqCst), 1);
            assert_eq!(scope.take().attempts().len(), 1);
            observations.push(observation);
        }
        for observation in observations {
            assert_generic_terminal_cause(&observation.result.unwrap_err(), "generic.allowed");
        }
    }

    #[tokio::test]
    async fn generic_typed_stream_cause_yields_to_later_allowed_failure() {
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let later_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "generic.denied".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "denied",
                        error: "unused",
                    }),
                ),
                (
                    "generic.allowed".into(),
                    Box::new(GenericTypedStreamProvider {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&chat_calls),
                        typed: true,
                    }),
                ),
                (
                    "generic.later".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&later_calls),
                        fail_until_attempt: usize::MAX,
                        response: "unused",
                        error: "500 later actual failure",
                    }),
                ),
            ],
            0,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        let observation = scope_provider_attempt_allowlist(
            Some(Arc::new(HashSet::from([
                "generic.allowed".to_string(),
                "generic.later".to_string(),
            ]))),
            generic_stream_recovery(&provider, &scope, CredentialFailureMethod::Policy),
        )
        .await;
        let error = observation.result.unwrap_err();
        assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(later_calls.load(Ordering::SeqCst), 1);
        assert!(!has_typed_non_retryable_marker(&error));
        assert_eq!(
            error.chain().last().unwrap().to_string(),
            "500 later actual failure"
        );
        assert_eq!(
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                .unwrap()
                .provider(),
            Some("generic.later")
        );
    }

    #[tokio::test]
    async fn generic_typed_stream_cause_excludes_same_alias_but_preserves_distinct_fallback() {
        for (response, failure, retries, expected_calls) in [
            ("backup", false, 2, 1),
            ("unused", true, 1, 2),
            ("", false, 0, 1),
        ] {
            let generic_calls = Arc::new(AtomicUsize::new(0));
            let backup_calls = Arc::new(AtomicUsize::new(0));
            let entries = ["m1", "m2"]
                .into_iter()
                .map(|model| {
                    ReliableModelProviderEntry::new_dispatch_observed_pinned(
                        "generic",
                        "generic.alias",
                        model,
                        Box::new(GenericTypedStreamProvider {
                            stream_calls: Arc::new(AtomicUsize::new(0)),
                            chat_calls: Arc::clone(&generic_calls),
                            typed: true,
                        }),
                    )
                })
                .chain(std::iter::once(ReliableModelProviderEntry::new(
                    "stub.b",
                    "stub.b",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&backup_calls),
                        fail_until_attempt: if failure { usize::MAX } else { 0 },
                        response,
                        error: "500 backup actual failure",
                    }),
                )))
                .collect();
            let provider = ReliableModelProvider::new_with_entries("test", entries, retries, 1);
            let scope = crate::dispatch::AccountedChatScope::new();
            let (result, fallback) = scope_provider_fallback(async {
                let result =
                    generic_stream_recovery(&provider, &scope, CredentialFailureMethod::Policy)
                        .await
                        .result;
                (result, take_last_provider_fallback_attribution())
            })
            .await;
            assert_eq!(generic_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backup_calls.load(Ordering::SeqCst), expected_calls);
            if !failure && !response.is_empty() {
                assert_eq!(result.unwrap(), "backup");
                assert_eq!(fallback.unwrap().actual_candidate, "stub.b");
            } else {
                let error = result.unwrap_err();
                assert!(!has_typed_non_retryable_marker(&error));
                if failure {
                    assert_eq!(
                        error
                            .chain()
                            .find_map(
                                |cause| cause.downcast_ref::<ReliableProviderTerminalFailure>()
                            )
                            .unwrap()
                            .provider(),
                        Some("stub.b")
                    );
                    assert_eq!(
                        error.chain().last().unwrap().to_string(),
                        "500 backup actual failure"
                    );
                } else {
                    assert!(
                        error
                            .chain()
                            .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>())
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn generic_typed_stream_cause_leaves_untyped_recovery_budget_unchanged() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "generic".into(),
                Box::new(GenericTypedStreamProvider {
                    stream_calls: Arc::new(AtomicUsize::new(0)),
                    chat_calls: Arc::clone(&calls),
                    typed: false,
                }),
            )],
            1,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        let observation =
            generic_stream_recovery(&provider, &scope, CredentialFailureMethod::Policy).await;
        assert!(!observation.shared);
        assert_eq!(observation.top_nested_code, Some(9));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!has_typed_non_retryable_marker(
            &observation.result.unwrap_err()
        ));
    }

    #[tokio::test]
    async fn generic_typed_stream_cause_dispatch_egress_is_shared_once_and_lazy() {
        fn assert_one_carrier(error: StreamError) {
            let StreamError::ModelProviderSource(source) = error else {
                panic!("variant changed")
            };
            assert!(source.is::<crate::traits::SharedProviderError>());
            assert_eq!(
                std::iter::successors(
                    Some(source.as_ref() as &(dyn std::error::Error + 'static)),
                    |cause| { (*cause).source() }
                )
                .filter(|cause| cause.is::<crate::traits::SharedProviderError>())
                .count(),
                1
            );
            assert_eq!(
                source
                    .source()
                    .unwrap()
                    .downcast_ref::<crate::traits::NonRetryableProviderError>()
                    .unwrap()
                    .to_string(),
                "synthetic generic terminal"
            );
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(GenericTypedStreamProvider {
            stream_calls: Arc::clone(&calls),
            chat_calls: Arc::new(AtomicUsize::new(0)),
            typed: true,
        });
        let messages = [ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
        scope
            .scope(async {
                let unpolled = ProviderDispatch::from_ref(&*provider).stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "m1",
                    None,
                    StreamOptions::new(true),
                );
                drop(unpolled);
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(scope.take().attempts().is_empty());
        let owned = ProviderDispatch::new(provider.clone());
        let borrowed = ProviderDispatch::from_ref(&*provider);
        for mut stream in [
            owned.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "m1",
                None,
                StreamOptions::new(true),
            ),
            borrowed.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "m1",
                None,
                StreamOptions::new(true),
            ),
        ] {
            assert_one_carrier(stream.next().await.unwrap().unwrap_err());
        }
        for mut stream in [
            owned.stream_chat_with_system(None, "hello", "m1", None, StreamOptions::new(true)),
            borrowed.stream_chat_with_system(None, "hello", "m1", None, StreamOptions::new(true)),
            owned.stream_chat_with_history(&messages, "m1", None, StreamOptions::new(true)),
            borrowed.stream_chat_with_history(&messages, "m1", None, StreamOptions::new(true)),
        ] {
            assert_one_carrier(stream.next().await.unwrap().unwrap_err());
        }
        let reliable = ReliableModelProvider::new(
            "test",
            vec![(
                "generic".into(),
                Box::new(GenericTypedStreamProvider {
                    stream_calls: Arc::clone(&calls),
                    chat_calls: Arc::new(AtomicUsize::new(0)),
                    typed: true,
                }),
            )],
            2,
            1,
        );
        let mut stream = ProviderDispatch::from_ref(&reliable).stream_chat(
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking_level: None,
                thinking: None,
            },
            "m1",
            None,
            StreamOptions::new(true),
        );
        assert_one_carrier(stream.next().await.unwrap().unwrap_err());
        assert_eq!(calls.load(Ordering::SeqCst), 7);
    }

    fn credential_fallback_entry(calls: Arc<AtomicUsize>) -> ReliableModelProviderEntry {
        ReliableModelProviderEntry::new(
            "backup",
            "stub.backup",
            Box::new(MockModelProvider {
                calls,
                fail_until_attempt: 0,
                response: "backup",
                error: "unused",
            }),
        )
    }

    struct CredentialFallbackWithUsage {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for CredentialFallbackWithUsage {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("backup".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: Some("backup".into()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    impl zeroclaw_api::attribution::Attributable for CredentialFallbackWithUsage {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "usage-backup"
        }
    }

    #[tokio::test]
    async fn identity_rejection_distinct_fallback_retains_usage_and_serving_route() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                credential_binding_entry(&auth, "sub_alias", "m1"),
                ReliableModelProviderEntry::new(
                    "backup",
                    "stub.backup",
                    Box::new(CredentialFallbackWithUsage {
                        calls: Arc::clone(&calls),
                    }),
                ),
            ],
            2,
            1,
        );
        let messages = [ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "m1",
                None,
            )
            .await;
        assert_eq!(
            outcome.result.unwrap().response.text.as_deref(),
            Some("backup")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let report = outcome.accounting;
        assert_eq!(report.attempts().len(), 2);
        assert!(matches!(
            report.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        ));
        assert!(matches!(
            report.attempts()[1].outcome(),
            crate::dispatch::AttemptUsageOutcome::Complete(_)
        ));
        assert!(report.rejected_attempts().is_empty());
        let route = report.accepted_route().unwrap();
        assert_eq!(route.provider_ref(), "stub.backup");
        assert!(route.fallback().is_some());
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_stream_skips_same_alias_models_through_router() {
        let proxy = CredentialProxy::start().await;
        for routed in [false, true] {
            let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
            let calls = Arc::new(AtomicUsize::new(0));
            let reliable = ReliableModelProvider::new_with_entries(
                "test",
                vec![
                    credential_binding_entry(&auth, "sub_alias", "m1"),
                    credential_binding_entry(&auth, "sub_alias", "m2"),
                    ReliableModelProviderEntry::new(
                        "backup",
                        "stub.backup",
                        Box::new(CredentialFallbackWithUsage {
                            calls: Arc::clone(&calls),
                        }),
                    ),
                ],
                2,
                1,
            );
            let provider: Box<dyn ModelProvider> = if routed {
                Box::new(RouterModelProvider::new(
                    "router",
                    vec![("reliable".into(), Box::new(reliable))],
                    vec![(
                        "route".into(),
                        Route {
                            provider_name: "reliable".into(),
                            model: "m1".into(),
                        },
                    )],
                    "m1".into(),
                ))
            } else {
                Box::new(reliable)
            };
            let messages = [ChatMessage::user("hello")];
            let scope = crate::dispatch::AccountedChatScope::new();
            let response = scope
                .scope(async {
                    let mut stream = ProviderDispatch::from_ref(&*provider).stream_chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "m1",
                        None,
                        StreamOptions::new(true),
                    );
                    let error = stream.next().await.unwrap().unwrap_err();
                    scope.record_stream_recovery_failure(&runtime_stream_error_wrap(error));
                    drop(stream);
                    ProviderDispatch::from_ref(&*provider)
                        .chat(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking_level: None,
                                thinking: None,
                            },
                            "m1",
                            None,
                        )
                        .await
                        .unwrap()
                })
                .await;
            scope.mark_logical_success();
            assert_eq!(response.text.as_deref(), Some("backup"));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let report = scope.take();
            assert_eq!(report.attempts().len(), 2, "routed={routed}");
            assert!(matches!(
                report.attempts()[0].outcome(),
                crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
            ));
            assert_eq!(
                report.accepted_route().unwrap().provider_ref(),
                "stub.backup"
            );
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn nested_sole_profile_rejection_keeps_first_polled_leaf_identity() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let inner = ReliableModelProvider::new_with_entries(
            "inner",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            0,
            1,
        );
        let outer =
            ReliableModelProvider::new("outer", vec![("wrap".into(), Box::new(inner))], 0, 1);
        for method in FOUR_CASE_METHODS {
            let scope = crate::dispatch::AccountedChatScope::new();
            let error = scope
                .scope(recover_nested_profile_rejection(&outer, &scope, method))
                .await;
            assert_four_case_owner(&error, "anthropic.sub_alias");
            assert!(
                has_typed_non_retryable_marker(&error),
                "{method:?}: {error:#}"
            );
            assert!(is_exact_profile_rejection(&error), "{method:?}: {error:#}");
            let report = scope.take();
            let [attempt] = report.attempts() else {
                panic!("expected only the rejected stream attempt for {method:?}: {report:?}");
            };
            assert!(matches!(
                attempt.outcome(),
                crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
            ));
            assert!(report.rejected_attempts().is_empty());
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn nested_profile_rejection_later_distinct_failure_replaces_identity() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        for later_is_nested in [false, true] {
            let later_calls = Arc::new(AtomicUsize::new(0));
            let mut inner_entries = vec![credential_binding_entry(&auth, "sub_alias", "m1")];
            if later_is_nested {
                inner_entries.push(ReliableModelProviderEntry::new(
                    "typed.y",
                    "typed.y",
                    Box::new(MarkerErrorProvider {
                        calls: Arc::clone(&later_calls),
                        error: "synthetic typed.y later failure",
                    }),
                ));
            }
            let inner = ReliableModelProvider::new_with_entries("inner", inner_entries, 0, 1);
            let mut outer_entries = vec![ReliableModelProviderEntry::new(
                "wrap",
                "wrap",
                Box::new(inner),
            )];
            if !later_is_nested {
                outer_entries.push(ReliableModelProviderEntry::new(
                    "later.fail",
                    "later.fail",
                    native_limit_fixture(NativeLimitFixtureReply::Failure, [0; 4], &later_calls),
                ));
            }
            let outer = ReliableModelProvider::new_with_entries("outer", outer_entries, 0, 1);
            let scope = crate::dispatch::AccountedChatScope::new();
            let error = scope
                .scope(recover_nested_profile_rejection(
                    &outer,
                    &scope,
                    CredentialFailureMethod::History,
                ))
                .await;
            if later_is_nested {
                let terminal = error
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                    .unwrap();
                assert_ne!(
                    terminal.provider(),
                    Some("anthropic.sub_alias"),
                    "{error:#}"
                );
                assert!(
                    error
                        .chain()
                        .any(|cause| cause.to_string() == "synthetic typed.y later failure")
                );
            } else {
                assert_four_case_owner(&error, "later.fail");
            }
            assert!(!is_exact_profile_rejection(&error), "{error:#}");
            assert_eq!(later_calls.load(Ordering::SeqCst), 1);
            assert_eq!(scope.take().attempts().len(), 2);
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    async fn recover_nested_profile_rejection(
        outer: &ReliableModelProvider,
        scope: &crate::dispatch::AccountedChatScope,
        method: CredentialFailureMethod,
    ) -> anyhow::Error {
        let messages = [ChatMessage::user("hello")];
        let mut stream = ProviderDispatch::from_ref(outer).stream_chat(
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking: None,
                thinking_level: None,
            },
            "m1",
            None,
            StreamOptions::new(true),
        );
        let error = runtime_stream_error_wrap(stream.next().await.unwrap().unwrap_err());
        assert!(is_exact_profile_rejection(&error), "{error:#}");
        scope.record_stream_recovery_failure(&error);
        assert!(scope.direct_stream_profile_rejection(&error).is_none());
        drop(stream);
        method.invoke(outer).await.unwrap_err()
    }

    #[tokio::test]
    async fn identity_rejection_static_credentials_do_not_read_profile_store() {
        let proxy = CredentialProxy::start().await;
        let (state, _auth) = credential_binding_fixture("anthropic", "other_name");
        let before = std::fs::read(state.path().join("auth-profiles.json")).unwrap();
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "anthropic.sub_alias".into(),
                Box::new(
                    crate::anthropic::AnthropicModelProvider::builder("sub_alias")
                        .credential(Some("sk-ant-oat01-synthetic-inline"))
                        .build(),
                ),
            )],
            0,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(
                ProviderDispatch::from_ref(&provider).chat_with_system(None, "hello", "m1", None),
            )
            .await
            .unwrap_err();
        assert!(
            !error
                .chain()
                .any(|cause| cause.is::<crate::auth::ExactProfileRejection>())
        );
        assert!(proxy.connections.load(Ordering::SeqCst) > 0);
        assert_eq!(
            std::fs::read(state.path().join("auth-profiles.json")).unwrap(),
            before
        );
        assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 1);
        assert!(!matches!(
            scope.take().attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        ));
    }

    #[tokio::test]
    async fn identity_rejection_rate_text_never_rotates_keys_or_cools_alias() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        let proxy = CredentialProxy::start().await;
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let (_state, auth) = credential_binding_fixture("anthropic", "burst-429-rate");
            let backup_calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new_with_entries(
                "test",
                vec![
                    credential_binding_entry(&auth, "sub_alias", "m1"),
                    credential_fallback_entry(Arc::clone(&backup_calls)),
                ],
                2,
                1,
            )
            .with_api_keys(vec!["synthetic-first".into(), "synthetic-second".into()]);
            let scope = crate::dispatch::AccountedChatScope::new();
            assert_eq!(
                scope.scope(method.invoke(&provider)).await.unwrap(),
                "backup"
            );
            assert!(
                !provider.provider_cooldown_active("anthropic.sub_alias"),
                "{method:?}"
            );
            assert_eq!(provider.rotate_key(), Some("synthetic-first"), "{method:?}");
            assert_eq!(scope.take().attempts().len(), 2, "{method:?}");
            assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
            let next = crate::dispatch::AccountedChatScope::new();
            assert_eq!(
                next.scope(method.invoke(&provider)).await.unwrap(),
                "backup"
            );
            let next_report = next.take();
            assert_eq!(next_report.attempts().len(), 2, "{method:?}");
            assert!(matches!(
                next_report.attempts()[0].outcome(),
                crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
            ));
            assert_eq!(backup_calls.load(Ordering::SeqCst), 2);
            let events = drain_captured_events(&mut rx);
            assert!(
                events
                    .iter()
                    .any(|event| event["message"] == "Non-retryable error, moving on")
            );
            assert!(!events.iter().any(|event| {
                event["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("key rotation"))
            }));
        }
        zeroclaw_log::clear_broadcast_hook();
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_generic_marker_overrides_rate_limit_state_in_all_methods() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new_with_entries(
                "test",
                vec![
                    ReliableModelProviderEntry::new(
                        "marked",
                        "stub.marked",
                        Box::new(MarkerErrorProvider {
                            calls: Arc::clone(&calls),
                            error: "upstream 429 rate limit \"resets_in_seconds\": 3600",
                        }),
                    ),
                    credential_fallback_entry(Arc::new(AtomicUsize::new(0))),
                ],
                2,
                1,
            )
            .with_api_keys(vec!["synthetic-first".into(), "synthetic-second".into()]);
            assert_eq!(method.invoke(&provider).await.unwrap(), "backup");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(
                !provider.provider_cooldown_active("stub.marked"),
                "{method:?}"
            );
            assert_eq!(provider.rotate_key(), Some("synthetic-first"), "{method:?}");
            let events = drain_captured_events(&mut rx);
            assert!(
                events
                    .iter()
                    .any(|event| event["message"] == "Non-retryable error, moving on")
            );
            assert!(!events.iter().any(|event| {
                event["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("key rotation"))
            }));
        }
        zeroclaw_log::clear_broadcast_hook();
    }

    #[tokio::test]
    async fn identity_rejection_untyped_rate_limit_still_rotates_and_logs_in_all_methods() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![(
                    "stub.rate".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&calls),
                        fail_until_attempt: 1,
                        response: "backup",
                        error: "429 Too Many Requests",
                    }),
                )],
                1,
                1,
            )
            .with_api_keys(vec!["synthetic-first".into(), "synthetic-second".into()]);
            assert_eq!(method.invoke(&provider).await.unwrap(), "backup");
            assert_eq!(calls.load(Ordering::SeqCst), 2, "{method:?}");
            assert_eq!(
                provider.rotate_key(),
                Some("synthetic-second"),
                "{method:?}"
            );
            let events = drain_captured_events(&mut rx);
            assert!(
                events.iter().any(|event| event["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("key rotation"))),
                "{method:?}"
            );
        }
        zeroclaw_log::clear_broadcast_hook();
    }

    #[tokio::test]
    async fn identity_rejection_terminal_summary_uses_non_retryable_reason_in_all_methods() {
        let proxy = CredentialProxy::start().await;
        for method in [
            CredentialFailureMethod::System,
            CredentialFailureMethod::History,
            CredentialFailureMethod::Tools,
            CredentialFailureMethod::Policy,
        ] {
            let (_state, auth) = credential_binding_fixture("anthropic", "burst-429-rate");
            for entry in [
                credential_binding_entry(&auth, "sub_alias", "m1"),
                ReliableModelProviderEntry::new(
                    "marked",
                    "stub.marked",
                    Box::new(MarkerErrorProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        error: "upstream 429 rate limit \"resets_in_seconds\": 3600",
                    }),
                ),
            ] {
                let provider = ReliableModelProvider::new_with_entries("test", vec![entry], 2, 1);
                let error = method.invoke(&provider).await.unwrap_err();
                let detail = error.to_string();
                assert!(detail.contains("non_retryable"), "{method:?}: {detail}");
                assert!(
                    !detail.contains("rate_limited_non_retryable"),
                    "{method:?}: {detail}"
                );
            }
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_correction_on_fresh_call_reaches_nonforwarding_proxy() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            2,
            1,
        );
        let first = crate::dispatch::AccountedChatScope::new();
        let error = first
            .scope(
                ProviderDispatch::from_ref(&provider).chat_with_system(None, "hello", "m1", None),
            )
            .await
            .unwrap_err();
        assert!(has_typed_non_retryable_marker(&error));
        assert_eq!(first.take().attempts().len(), 1);
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);

        auth.store_model_provider_token(
            "anthropic",
            "sub_alias",
            "sk-ant-oat01-synthetic-fixture",
            HashMap::from([("auth_kind".into(), "authorization".into())]),
            false,
        )
        .await
        .unwrap();
        let second = crate::dispatch::AccountedChatScope::new();
        let error = second
            .scope(
                ProviderDispatch::from_ref(&provider).chat_with_system(None, "hello", "m1", None),
            )
            .await
            .unwrap_err();
        assert!(
            !error
                .chain()
                .any(|cause| cause.is::<crate::auth::ExactProfileRejection>()),
            "{error:#}"
        );
        assert!(
            proxy.connections.load(Ordering::SeqCst) > 0,
            "valid credentials must reach the proxy positive control"
        );
        assert!(second.take().attempts().iter().all(|attempt| !matches!(
            attempt.outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        )));
        assert!(
            auth.load_profiles()
                .await
                .unwrap()
                .active_profiles
                .is_empty()
        );
    }

    #[tokio::test]
    async fn identity_rejection_unpolled_stream_has_no_attempt_or_profile_effect() {
        let proxy = CredentialProxy::start().await;
        let (state, auth) = credential_binding_fixture("anthropic", "other_name");
        let before = std::fs::read(state.path().join("auth-profiles.json")).unwrap();
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            2,
            1,
        );
        let messages = [ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
        scope
            .scope(async {
                drop(ProviderDispatch::from_ref(&provider).stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "m1",
                    None,
                    StreamOptions::new(true),
                ));
            })
            .await;
        assert!(scope.take().attempts().is_empty());
        assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(state.path().join("auth-profiles.json")).unwrap(),
            before
        );
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_does_not_select_an_active_unrelated_profile() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        auth.store_model_provider_token(
            "anthropic",
            "unrelated",
            "sk-ant-oat01-synthetic-active",
            HashMap::from([("auth_kind".into(), "authorization".into())]),
            true,
        )
        .await
        .unwrap();
        let active = auth.load_profiles().await.unwrap().active_profiles;
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            2,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(
                ProviderDispatch::from_ref(&provider).chat_with_system(None, "hello", "m1", None),
            )
            .await
            .unwrap_err();
        assert!(has_typed_non_retryable_marker(&error));
        assert_eq!(scope.take().attempts().len(), 1);
        assert_eq!(auth.load_profiles().await.unwrap().active_profiles, active);
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn bounded_identity_rejection_preserves_attempt_budget_without_replay() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            2,
            1,
        );
        let messages = [ChatMessage::user("hello")];
        let budget = zeroclaw_api::model_provider::GenerationAttemptBudget::new(2);
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(
                ProviderDispatch::from_ref(&provider).chat_with_attempt_budget(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "m1",
                    None,
                    zeroclaw_api::model_provider::ToolRoundPolicy::Single,
                    &budget,
                ),
            )
            .await
            .unwrap_err();
        assert!(is_exact_profile_rejection(&error));
        assert_eq!(budget.remaining(), 2);
        let report = scope.take();
        assert_eq!(report.attempts().len(), 1);
        assert!(matches!(
            report.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        ));
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_missing_profile_keeps_retry_budget_but_known_presend_outcome() {
        let proxy = CredentialProxy::start().await;
        let state = tempfile::tempdir().unwrap();
        let auth = crate::auth::AuthService::new(state.path(), false);
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![credential_binding_entry(&auth, "sub_alias", "m1")],
            2,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(
                ProviderDispatch::from_ref(&provider).chat_with_system(None, "hello", "m1", None),
            )
            .await
            .unwrap_err();
        assert!(!has_typed_non_retryable_marker(&error));
        let report = scope.take();
        assert_eq!(report.attempts().len(), 3);
        assert!(report.attempts().iter().all(|attempt| matches!(
            attempt.outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        )));
        let terminal = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
            .unwrap();
        assert_eq!(
            terminal.kind(),
            ReliableProviderTerminalFailureKind::CredentialsMissing
        );
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_diagnostic_precedes_name_text_and_scrubs_secret_like_names() {
        let proxy = CredentialProxy::start().await;
        for name in [
            "timeout",
            "dns",
            "api error (401",
            "sk-ant-synthetic-000000000000000000000000000000000000",
        ] {
            let (_state, auth) = credential_binding_fixture("anthropic", name);
            let provider = ReliableModelProvider::new_with_entries(
                "test",
                vec![credential_binding_entry(&auth, "sub_alias", "m1")],
                2,
                1,
            );
            let scope = crate::dispatch::AccountedChatScope::new();
            let error = scope
                .scope(
                    ProviderDispatch::from_ref(&provider)
                        .chat_with_system(None, "hello", "m1", None),
                )
                .await
                .unwrap_err();
            let diagnostic = provider_error_diagnostic(&error);
            assert_eq!(
                (diagnostic.kind, diagnostic.phase),
                ("credentials_missing", "configuration")
            );
            assert!(format!("{error:#}").contains("sub_alias"));
            if name.starts_with("sk-ant-") {
                assert!(!format!("{error:#}").contains(name));
            }
            assert_eq!(scope.take().attempts().len(), 1);
            let stream_scope = crate::dispatch::AccountedChatScope::new();
            let stream_error = stream_scope
                .scope(async {
                    let dispatch = ProviderDispatch::from_ref(&provider);
                    let messages = [ChatMessage::user("hello")];
                    let mut stream = dispatch.stream_chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "m1",
                        None,
                        StreamOptions::new(true),
                    );
                    let error = stream.next().await.unwrap().unwrap_err();
                    assert!(matches!(&error, StreamError::ModelProviderSource(_)));
                    runtime_stream_error_wrap(error)
                })
                .await;
            assert!(has_typed_non_retryable_marker(&stream_error));
            assert_eq!(
                provider_error_diagnostic(&stream_error).kind,
                "credentials_missing"
            );
            if name.starts_with("sk-ant-") {
                assert!(!format!("{stream_error:#}").contains(name));
            }
            assert_eq!(stream_scope.take().attempts().len(), 1);
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn identity_rejection_later_actual_failure_remains_final_cause() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                credential_binding_entry(&auth, "sub_alias", "m1"),
                ReliableModelProviderEntry::new(
                    "backup",
                    "stub.backup",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&calls),
                        fail_until_attempt: usize::MAX,
                        response: "unused",
                        error: "500 later actual failure",
                    }),
                ),
            ],
            1,
            1,
        );
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(
                ProviderDispatch::from_ref(&provider).chat_with_system(None, "hello", "m1", None),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .chain()
                .last()
                .unwrap()
                .to_string()
                .contains("later actual failure")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let report = scope.take();
        assert_eq!(report.attempts().len(), 3);
        assert!(matches!(
            report.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        ));
        assert!(report.attempts()[1..].iter().all(|attempt| matches!(
            attempt.outcome(),
            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: None }
        )));
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    impl RefusalThenFailureStub {
        fn outcome(&self, model: &str) -> anyhow::Result<ChatResponse> {
            match self.mode {
                RefusalThenFailureMode::Refusal => Err(anyhow::Error::new(AnthropicRefusalError {
                    requested_model: model.to_string(),
                    category: Some("test-category".to_string()),
                    usage: Some(Box::new(TokenUsage {
                        input_tokens: Some(7),
                        output_tokens: Some(3),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    })),
                    attempted_candidate: None,
                    attempted_candidate_index: None,
                })),
                RefusalThenFailureMode::Failure => {
                    anyhow::bail!("500 later provider failure")
                }
            }
        }
    }

    #[async_trait]
    impl ModelProvider for MarkerErrorProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Err(self.failure())
        }

        async fn chat_with_history(
            &self,
            _messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Err(self.failure())
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for MarkerErrorProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "MarkerErrorProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for RefusalThenFailureStub {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.outcome(model)
                .map(|response| response.text.unwrap_or_default())
        }

        async fn chat_with_history(
            &self,
            _messages: &[ChatMessage],
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.outcome(model)
                .map(|response| response.text.unwrap_or_default())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.outcome(model)
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.outcome(model)
        }

        fn supports_native_tools(&self) -> bool {
            true
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for RefusalThenFailureStub {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "RefusalThenFailureStub"
        }
    }

    fn refusal_then_failure_reliable() -> ReliableModelProvider {
        ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new_pinned(
                    "anthropic",
                    "anthropic.primary",
                    "anthropic-primary",
                    "claude-primary",
                    Box::new(RefusalThenFailureStub {
                        mode: RefusalThenFailureMode::Refusal,
                    }),
                ),
                ReliableModelProviderEntry::new_pinned(
                    "other",
                    "other.fallback",
                    "other-fallback",
                    "fallback-model",
                    Box::new(RefusalThenFailureStub {
                        mode: RefusalThenFailureMode::Failure,
                    }),
                ),
            ],
            0,
            1,
        )
    }

    fn assert_later_failure_keeps_refusal_usage(error: &anyhow::Error) {
        assert!(format!("{error:#}").contains("500 later provider failure"));
        assert!(
            !error
                .chain()
                .any(|cause| cause.is::<AnthropicRefusalError>()),
            "the earlier refusal must not replace the later terminal cause: {error:#}"
        );
        let usage = crate::rejected_attempt_usage_from_error(error)
            .expect("the earlier refusal's billed usage must survive");
        assert_eq!(usage.input_tokens, Some(7));
        assert_eq!(usage.output_tokens, Some(3));
    }

    #[tokio::test]
    async fn later_provider_failure_supersedes_refusal_across_all_call_forms() {
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![serde_json::json!({"name": "noop"})];

        let error = refusal_then_failure_reliable()
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "claude-primary",
                Some(0.0),
            )
            .await
            .expect_err("chat must report the later failure");
        assert_later_failure_keeps_refusal_usage(&error);

        let error = refusal_then_failure_reliable()
            .chat_with_tools(&messages, &tools, "claude-primary", Some(0.0))
            .await
            .expect_err("chat_with_tools must report the later failure");
        assert_later_failure_keeps_refusal_usage(&error);

        let error = refusal_then_failure_reliable()
            .chat_with_history(&messages, "claude-primary", Some(0.0))
            .await
            .expect_err("chat_with_history must report the later failure");
        assert_later_failure_keeps_refusal_usage(&error);

        let error = refusal_then_failure_reliable()
            .chat_with_system(None, "hello", "claude-primary", Some(0.0))
            .await
            .expect_err("chat_with_system must report the later failure");
        assert_later_failure_keeps_refusal_usage(&error);
    }

    #[tokio::test]
    async fn transient_error_hint_finds_refusal_beneath_reliable_envelopes() {
        let exhausted_refusal = ReliableModelProvider::new_with_entries(
            "test",
            vec![ReliableModelProviderEntry::new_pinned(
                "anthropic",
                "anthropic.primary",
                "anthropic-primary",
                "claude-primary",
                Box::new(RefusalThenFailureStub {
                    mode: RefusalThenFailureMode::Refusal,
                }),
            )],
            0,
            1,
        );
        let error = exhausted_refusal
            .chat_with_system(None, "hello", "claude-primary", Some(0.0))
            .await
            .expect_err("a single refusing candidate exhausts the chain");
        assert!(
            error.downcast_ref::<AnthropicRefusalError>().is_none(),
            "the refusal must sit beneath the rejected-usage envelope: {error:#}"
        );
        assert!(crate::model_refusal_from_error(&error).is_some());
        assert!(
            transient_error_hint(&error).is_some_and(|hint| hint.contains("safety system")),
            "an exhausted refusal must select the safety-specific hint"
        );

        let error = refusal_then_failure_reliable()
            .chat_with_system(None, "hello", "claude-primary", Some(0.0))
            .await
            .expect_err("the later failure is terminal");
        assert!(crate::model_refusal_from_error(&error).is_none());
        assert!(
            transient_error_hint(&error).is_none_or(|hint| !hint.contains("safety system")),
            "a later non-refusal failure keeps the generic guidance"
        );
    }

    /// Leaf stub for an ordinary transport failure that precedes a fallback.
    struct UnavailableStub;

    #[async_trait]
    impl ModelProvider for UnavailableStub {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("503 service unavailable")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            anyhow::bail!("503 service unavailable")
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for UnavailableStub {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "UnavailableStub"
        }
    }

    /// Leaf stub whose accepted attempt was served by its own server-side
    /// fallback, recorded the way the native Anthropic client records it.
    struct ServerFallbackStub {
        served_model: &'static str,
    }

    impl ServerFallbackStub {
        fn serve(&self, requested_model: &str) -> String {
            commit_safeguard_fallback(Some(SafeguardFallbackNotice {
                kind: SafeguardFallbackKind::ServerSide,
                requested_model: requested_model.to_string(),
                served_model: self.served_model.to_string(),
                category: None,
            }));
            "served by fallback".to_string()
        }
    }

    #[async_trait]
    impl ModelProvider for ServerFallbackStub {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(self.serve(model))
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some(self.serve(model)),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for ServerFallbackStub {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "ServerFallbackStub"
        }
    }

    /// Primary model A on a pinned entry, a separate pinned client fallback
    /// entry using model B, and B's request served by its server fallback C.
    fn pinned_server_fallback_reliable(primary: Box<dyn ModelProvider>) -> ReliableModelProvider {
        ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new_pinned(
                    "anthropic",
                    "anthropic.primary",
                    "anthropic-primary",
                    "model-a",
                    primary,
                ),
                ReliableModelProviderEntry::new_pinned(
                    "anthropic",
                    "anthropic.fallback",
                    "anthropic-fallback",
                    "model-b",
                    Box::new(ServerFallbackStub {
                        served_model: "model-c",
                    }),
                ),
            ],
            0,
            1,
        )
    }

    async fn accepted_route_records(
        provider: &ReliableModelProvider,
    ) -> (
        anyhow::Result<String>,
        Option<ProviderFallbackInfo>,
        Option<SafeguardFallbackNotice>,
    ) {
        crate::scope_safeguard_fallback(scope_provider_fallback(async {
            let response = provider
                .chat_with_system(None, "hello", "model-a", Some(0.0))
                .await;
            (
                response,
                take_last_provider_fallback(),
                take_last_safeguard_fallback(),
            )
        }))
        .await
    }

    #[tokio::test]
    async fn ordinary_failure_then_pinned_server_fallback_keeps_both_route_legs() {
        let provider = pinned_server_fallback_reliable(Box::new(UnavailableStub));
        let (response, fallback, notice) = accepted_route_records(&provider).await;

        assert_eq!(response.unwrap(), "served by fallback");
        let fallback = fallback.expect("the ordinary A to B recovery is recorded");
        assert_eq!(fallback.requested_model, "model-a");
        assert_eq!(fallback.actual_model, "model-b");
        let notice = notice.expect("the server-side B to C switch is recorded");
        assert_eq!(
            notice.kind,
            SafeguardFallbackKind::ServerSide,
            "an ordinary failure must not be described as a refusal-triggered client recovery"
        );
        assert_eq!(notice.requested_model, "model-b");
        assert_eq!(notice.served_model, "model-c");

        let visible = crate::visible_provider_fallback(Some(&fallback), Some(&notice))
            .expect("the A to B leg is the only record naming the original request");
        assert_eq!(visible.requested_model, "model-a");
        assert_eq!(visible.actual_model, "model-b");
    }

    #[tokio::test]
    async fn refusal_then_pinned_server_fallback_composes_one_client_and_server_notice() {
        let provider = pinned_server_fallback_reliable(Box::new(RefusalThenFailureStub {
            mode: RefusalThenFailureMode::Refusal,
        }));
        let (response, fallback, notice) = accepted_route_records(&provider).await;

        assert_eq!(response.unwrap(), "served by fallback");
        let fallback = fallback.expect("the client recovery is still recorded");
        assert_eq!(fallback.requested_model, "model-a");
        let notice = notice.expect("refusal recovery composes the accepted route");
        assert_eq!(notice.kind, SafeguardFallbackKind::ClientAndServer);
        assert_eq!(notice.requested_model, "model-a");
        assert_eq!(notice.served_model, "model-c");
        assert_eq!(notice.category.as_deref(), Some("test-category"));
        assert!(
            crate::visible_provider_fallback(Some(&fallback), Some(&notice)).is_none(),
            "the composed notice already names the original request"
        );
    }

    /// Mock that records which model was used for each call.
    struct ModelAwareMock {
        calls: Arc<AtomicUsize>,
        models_seen: parking_lot::Mutex<Vec<String>>,
        fail_models: Vec<&'static str>,
        response: &'static str,
    }

    #[async_trait]
    impl ModelProvider for ModelAwareMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.models_seen.lock().push(model.to_string());
            if self.fail_models.contains(&model) {
                anyhow::bail!("500 model {} unavailable", model);
            }
            Ok(self.response.to_string())
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for ModelAwareMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "ModelAwareMock"
        }
    }

    // ── Existing tests (preserved) ──

    #[tokio::test]
    async fn succeeds_without_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "boom",
                }),
            )],
            2,
            1,
        );

        let result = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retries_then_recovers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 1,
                    response: "recovered",
                    error: "temporary",
                }),
            )],
            2,
            1,
        );

        let result = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn falls_back_after_retries_exhausted() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "primary down",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "from fallback",
                        error: "fallback down",
                    }),
                ),
            ],
            1,
            1,
        );

        let result = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "from fallback");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn request_identity_is_unstable_when_provider_failover_is_possible() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: calls.clone(),
                        fail_until_attempt: 0,
                        response: "primary",
                        error: "unused",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls,
                        fail_until_attempt: 0,
                        response: "fallback",
                        error: "unused",
                    }),
                ),
            ],
            0,
            1,
        );

        assert!(!model_provider.has_stable_request_identity("model"));
    }

    #[test]
    fn request_identity_is_unstable_when_model_fallback_is_configured() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "primary",
                    error: "unused",
                }),
            )],
            0,
            1,
        )
        .with_model_fallbacks(HashMap::from([(
            "model".to_string(),
            vec!["fallback-model".to_string()],
        )]));

        assert!(!model_provider.has_stable_request_identity("model"));
    }

    #[test]
    fn single_provider_request_identity_remains_stable() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "primary",
                    error: "unused",
                }),
            )],
            0,
            1,
        );

        assert!(model_provider.has_stable_request_identity("model"));
    }

    #[test]
    fn pinned_request_identity_is_stable_only_without_a_model_remap() {
        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![ReliableModelProviderEntry::new_pinned(
                "primary",
                "primary.default",
                "primary.default",
                "pinned-model",
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "primary",
                    error: "unused",
                }),
            )],
            0,
            1,
        );

        assert!(model_provider.has_stable_request_identity("pinned-model"));
        assert!(!model_provider.has_stable_request_identity("requested-model"));
    }

    /// A `fallback_models` downgrade uses model-PINNED entries on one
    /// provider: the model swap happens inside `ModelPinnedProvider`, so the
    /// failover loop must read the entry's pinned model to record the
    /// downgrade. Regression test for the case where the requested model's
    /// entry fails and a sibling entry pinned to another model serves the
    /// turn: the recorded fallback must name the SERVED model.
    #[tokio::test]
    async fn pinned_model_fallback_records_served_model() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new_with_entries(
            "mock",
            vec![
                ReliableModelProviderEntry::new_pinned(
                    "openai",
                    "openai.mock",
                    "mock",
                    "model-primary",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "primary model down",
                    }),
                ),
                ReliableModelProviderEntry::new_pinned(
                    "openai",
                    "openai.mock",
                    "mock",
                    "model-served",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "from pinned fallback",
                        error: "unused",
                    }),
                ),
            ],
            0,
            1,
        );

        let (result, fallback) = scope_provider_fallback(async {
            let result = model_provider
                .simple_chat("hello", "model-primary", Some(0.0))
                .await;
            (result, take_last_provider_fallback())
        })
        .await;

        assert_eq!(result.unwrap(), "from pinned fallback");
        let fallback = fallback.expect("pinned-model downgrade must be recorded");
        assert_eq!(fallback.requested_model, "model-primary");
        assert_eq!(
            fallback.actual_model, "model-served",
            "the record must carry the model the pinned entry actually served"
        );
        assert_eq!(fallback.requested_provider, fallback.actual_provider);
    }

    /// The requested model served by its own pinned entry (attempt 0, first
    /// entry) is not a fallback — nothing may be recorded.
    #[tokio::test]
    async fn pinned_primary_success_records_nothing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "mock",
            vec![ReliableModelProviderEntry::new_pinned(
                "openai",
                "openai.mock",
                "mock",
                "model-primary",
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "unused",
                }),
            )],
            0,
            1,
        );

        let (result, fallback) = scope_provider_fallback(async {
            let result = model_provider
                .simple_chat("hello", "model-primary", Some(0.0))
                .await;
            (result, take_last_provider_fallback())
        })
        .await;

        assert_eq!(result.unwrap(), "ok");
        assert!(
            fallback.is_none(),
            "primary pinned entry serving the requested model is not a fallback"
        );
    }

    /// A pinned entry's physical model belongs in operator diagnostics while
    /// the terminal aggregate remains bounded and free of route identity.
    #[tokio::test]
    async fn pinned_empty_completion_logs_served_model_but_aggregate_stays_safe() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "mock",
            vec![ReliableModelProviderEntry::new_pinned(
                "gemini",
                "gemini.mock",
                "mock",
                "gemini-3-flash",
                Box::new(EmptyThenTextMock {
                    calls: Arc::clone(&calls),
                    empty_until_attempt: usize::MAX,
                    response: "never",
                }),
            )],
            1,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let err = model_provider
            .chat(request, "deepseek-v4-flash", Some(0.0))
            .await
            .expect_err("a pinned entry stuck on empty completions must not succeed");
        let events = drain_captured_events(&mut rx);
        zeroclaw_log::clear_broadcast_hook();

        let text = err.to_string();
        assert!(text.contains("event 1 (retry 1/2): empty_response"));
        assert!(
            !text.contains("gemini"),
            "aggregate leaked provider identity: {text}"
        );
        assert!(
            !text.contains("gemini-3-flash") && !text.contains("deepseek-v4-flash"),
            "aggregate leaked model identity: {text}"
        );
        assert_captured_model(
            &events,
            "Empty completion; retrying",
            "gemini",
            "gemini-3-flash",
        );
        assert_captured_model(
            &events,
            "Empty completion; retries exhausted",
            "gemini",
            "gemini-3-flash",
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn pinned_retry_and_exhaustion_logs_use_served_model() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "mock",
            vec![ReliableModelProviderEntry::new_pinned(
                "gemini",
                "gemini.mock",
                "mock",
                "gemini-3-flash",
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "temporary provider outage",
                }),
            )],
            1,
            1,
        );

        let err = model_provider
            .chat_with_system(None, "hello", "deepseek-v4-flash", Some(0.0))
            .await
            .expect_err("a pinned entry stuck on a retryable error must not succeed");
        let events = drain_captured_events(&mut rx);
        zeroclaw_log::clear_broadcast_hook();

        let text = err.to_string();
        assert!(
            !text.contains("gemini")
                && !text.contains("gemini-3-flash")
                && !text.contains("deepseek-v4-flash")
                && !text.contains("temporary provider outage"),
            "aggregate leaked physical attempt details: {text}"
        );
        assert_captured_model(
            &events,
            "ModelProvider call failed, retrying",
            "gemini",
            "gemini-3-flash",
        );
        assert_captured_model(
            &events,
            "Exhausted retries, trying next model_provider/model",
            "gemini",
            "gemini-3-flash",
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn pinned_non_retryable_log_uses_served_model() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "mock",
            vec![ReliableModelProviderEntry::new_pinned(
                "gemini",
                "gemini.mock",
                "mock",
                "gemini-3-flash",
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "HTTP 400 invalid request",
                }),
            )],
            2,
            1,
        );

        let err = model_provider
            .chat_with_system(None, "hello", "deepseek-v4-flash", Some(0.0))
            .await
            .expect_err("a pinned entry with a non-retryable error must fail");
        let events = drain_captured_events(&mut rx);
        zeroclaw_log::clear_broadcast_hook();

        let text = err.to_string();
        assert!(!text.contains("HTTP 400 invalid request"));
        assert!(!text.contains("gemini-3-flash"));
        assert_captured_model(
            &events,
            "Non-retryable error, moving on",
            "gemini",
            "gemini-3-flash",
        );
        assert_captured_model(
            &events,
            "Exhausted retries, trying next model_provider/model",
            "gemini",
            "gemini-3-flash",
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pinned_context_truncation_log_uses_served_model() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "mock",
            vec![ReliableModelProviderEntry::new_pinned(
                "gemini",
                "gemini.mock",
                "mock",
                "gemini-3-flash",
                Box::new(ContextOverflowMock {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 1,
                    post_context_error: None,
                    message_counts: parking_lot::Mutex::new(Vec::new()),
                }),
            )],
            1,
            1,
        );
        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("old request"),
            ChatMessage::assistant("old response"),
            ChatMessage::user("current request"),
        ];

        let result = model_provider
            .chat_with_history(&messages, "deepseek-v4-flash", Some(0.0))
            .await
            .expect("the truncated retry should recover");
        let events = drain_captured_events(&mut rx);
        zeroclaw_log::clear_broadcast_hook();

        assert_eq!(result, "recovered after truncation");
        assert_captured_model(
            &events,
            "Context window exceeded; truncated history and retrying",
            "gemini",
            "gemini-3-flash",
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn pinned_rate_limit_and_cooldown_logs_use_each_served_model() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let rate_limited_calls = Arc::new(AtomicUsize::new(0));
        let skipped_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "mock",
            vec![
                ReliableModelProviderEntry::new_pinned(
                    "gemini",
                    "gemini.mock",
                    "mock",
                    "gemini-3-flash",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&rate_limited_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "HTTP 429 Too Many Requests, Retry-After: 30",
                    }),
                ),
                ReliableModelProviderEntry::new_pinned(
                    "gemini",
                    "gemini.mock",
                    "mock",
                    "gemini-2-flash",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&skipped_calls),
                        fail_until_attempt: 0,
                        response: "should be skipped",
                        error: "unused",
                    }),
                ),
                ReliableModelProviderEntry::new_pinned(
                    "anthropic",
                    "anthropic.mock",
                    "mock",
                    "claude-fallback",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "recovered",
                        error: "unused",
                    }),
                ),
            ],
            1,
            1,
        );

        let result = model_provider
            .simple_chat("hello", "deepseek-v4-flash", Some(0.0))
            .await
            .expect("the downstream fallback should recover");
        let events = drain_captured_events(&mut rx);
        zeroclaw_log::clear_broadcast_hook();

        assert_eq!(result, "recovered");
        assert_captured_model(
            &events,
            "ModelProvider rate-limited; trying next provider",
            "gemini",
            "gemini-3-flash",
        );
        assert_captured_model(
            &events,
            "Skipping model_provider during rate-limit cooldown",
            "gemini",
            "gemini-2-flash",
        );
        assert_eq!(rate_limited_calls.load(Ordering::SeqCst), 1);
        assert_eq!(skipped_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    /// Returns an empty completion (blank `chat_with_system` text, which the
    /// default `chat`/`chat_with_tools`/`chat_with_history` impls surface as a
    /// blank `ChatResponse`) for the first `empty_until_attempt` calls, then a
    /// non-empty response. Counts total calls so tests can assert re-rolls.
    struct EmptyThenTextMock {
        calls: Arc<AtomicUsize>,
        empty_until_attempt: usize,
        response: &'static str,
    }

    struct UsageEmptyThenTextMock {
        calls: Arc<AtomicUsize>,
    }

    struct UsagePersistentEmptyMock {
        calls: Arc<AtomicUsize>,
    }

    struct ContextWindowErrorMock;

    struct TerminalUsageErrorMock;

    #[derive(Debug)]
    struct ContextWindowTypedError;

    impl std::fmt::Display for ContextWindowTypedError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("input exceeds the context window")
        }
    }

    impl std::error::Error for ContextWindowTypedError {}

    #[derive(Debug)]
    struct TerminalProviderTypedError;

    impl std::fmt::Display for TerminalProviderTypedError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("typed terminal provider failure")
        }
    }

    impl std::error::Error for TerminalProviderTypedError {}

    fn terminal_usage_error() -> anyhow::Error {
        anyhow::Error::new(ReliableRejectedCompletionUsage {
            usage: TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            },
            failures: FailureEvents::default(),
            terminal_cause: Some(anyhow::Error::new(TerminalProviderTypedError)),
            includes_native_limit: false,
        })
    }

    struct ThinkOnlyThenTextMock {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for EmptyThenTextMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= self.empty_until_attempt {
                Ok(String::new())
            } else {
                Ok(self.response.to_string())
            }
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for EmptyThenTextMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "EmptyThenTextMock"
        }
    }

    #[async_trait]
    impl ModelProvider for UsageEmptyThenTextMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: (attempt > 0).then(|| "recovered".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: (attempt > 0).then(|| "recovered".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for UsageEmptyThenTextMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "UsageEmptyThenTextMock"
        }
    }

    #[async_trait]
    impl ModelProvider for UsagePersistentEmptyMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: None,
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: None,
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for UsagePersistentEmptyMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "UsagePersistentEmptyMock"
        }
    }

    #[async_trait]
    impl ModelProvider for ContextWindowErrorMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Err(anyhow::Error::new(ContextWindowTypedError))
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Err(anyhow::Error::new(ContextWindowTypedError))
        }
    }

    #[async_trait]
    impl ModelProvider for TerminalUsageErrorMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Err(terminal_usage_error())
        }

        async fn chat_with_history(
            &self,
            _messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Err(terminal_usage_error())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Err(terminal_usage_error())
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Err(terminal_usage_error())
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for TerminalUsageErrorMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "TerminalUsageErrorMock"
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ContextWindowErrorMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "ContextWindowErrorMock"
        }
    }

    #[async_trait]
    impl ModelProvider for ThinkOnlyThenTextMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(if attempt == 0 {
                "<think>internal reasoning</think>".to_string()
            } else {
                "recovered".to_string()
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ThinkOnlyThenTextMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "ThinkOnlyThenTextMock"
        }
    }

    fn persistent_empty_reliable(calls: Arc<AtomicUsize>) -> ReliableModelProvider {
        ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(EmptyThenTextMock {
                    calls,
                    empty_until_attempt: usize::MAX,
                    response: "never",
                }),
            )],
            0,
            1,
        )
    }

    fn semantic_empty_then_provider_error_reliable() -> ReliableModelProvider {
        ReliableModelProvider::new(
            "test",
            vec![
                (
                    "empty".into(),
                    Box::new(EmptyThenTextMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                        empty_until_attempt: usize::MAX,
                        response: "never",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "failure".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "upstream terminal provider failure",
                    }),
                ),
            ],
            0,
            1,
        )
    }

    #[tokio::test]
    async fn chat_retries_empty_completion_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(EmptyThenTextMock {
                    calls: Arc::clone(&calls),
                    empty_until_attempt: 1,
                    response: "recovered",
                }),
            )],
            3,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result.text.as_deref(), Some("recovered"));
        // One empty completion + one successful re-roll.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_retry_preserves_usage_from_rejected_empty_attempt() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(UsageEmptyThenTextMock {
                    calls: Arc::clone(&calls),
                }),
            )],
            1,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let response = model_provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await
            .expect("second attempt succeeds");

        let usage = response.usage.expect("combined usage is retained");
        assert_eq!(usage.input_tokens, Some(20));
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn accounted_chat_keeps_rejected_usage_out_of_accepted_response() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(UsageEmptyThenTextMock {
                    calls: Arc::clone(&calls),
                }),
            )],
            1,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let accounted = ProviderDispatch::from_ref(&model_provider)
            .chat_accounted(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await
            .expect("second attempt succeeds");

        let accepted = accounted.response.usage.expect("accepted usage");
        assert_eq!(accepted.input_tokens, Some(10));
        assert_eq!(accepted.output_tokens, Some(5));
        let rejected = accounted
            .rejected_attempt_usage
            .expect("rejected usage sidecar");
        assert_eq!(rejected.input_tokens, Some(10));
        assert_eq!(rejected.output_tokens, Some(5));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn accounted_chat_with_tools_keeps_rejected_usage_out_of_accepted_response() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(UsageEmptyThenTextMock {
                    calls: Arc::clone(&calls),
                }),
            )],
            1,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let accounted = ProviderDispatch::from_ref(&model_provider)
            .chat_with_tools_accounted(&messages, &[], "test", Some(0.0))
            .await
            .expect("second attempt succeeds");

        let accepted = accounted.response.usage.expect("accepted usage");
        assert_eq!(accepted.input_tokens, Some(10));
        assert_eq!(accepted.output_tokens, Some(5));
        let rejected = accounted
            .rejected_attempt_usage
            .expect("rejected usage sidecar");
        assert_eq!(rejected.input_tokens, Some(10));
        assert_eq!(rejected.output_tokens, Some(5));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn accounted_primary_success_exposes_configured_provider_ref_and_served_model() {
        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![ReliableModelProviderEntry::new_pinned(
                "primary-display",
                "openai.primary",
                "primary-alias",
                "served-model",
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "unused",
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&model_provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "requested-model",
                Some(0.0),
            )
            .await;

        assert!(outcome.result.is_ok());
        let route = outcome
            .accounting
            .accepted_route()
            .cloned()
            .expect("accepted Reliable call must retain its configured route");
        assert_eq!(route.provider_ref(), "openai.primary");
        assert_eq!(route.model(), "served-model");
        assert!(
            route.fallback().is_some(),
            "pinned model is a visible recovery"
        );
    }

    #[tokio::test]
    async fn accounted_failover_keeps_rejected_and_accepted_configured_routes_distinct() {
        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new_pinned(
                    "primary-display",
                    "openai.primary",
                    "primary-alias",
                    "model-a",
                    Box::new(UsagePersistentEmptyMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                ),
                ReliableModelProviderEntry::new_pinned(
                    "backup-display",
                    "anthropic.backup",
                    "backup-alias",
                    "model-b",
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "recovered",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&model_provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "requested-model",
                Some(0.0),
            )
            .await;

        assert_eq!(
            outcome
                .result
                .expect("backup response succeeds")
                .response
                .text
                .as_deref(),
            Some("recovered")
        );
        assert_eq!(outcome.accounting.rejected_attempts().len(), 1);
        let rejected = &outcome.accounting.rejected_attempts()[0];
        assert_eq!(rejected.provider_ref(), "openai.primary");
        assert_eq!(rejected.model(), "model-a");
        let accepted = outcome
            .accounting
            .accepted_route()
            .cloned()
            .expect("fallback must retain its actual configured route");
        assert_eq!(accepted.provider_ref(), "anthropic.backup");
        assert_eq!(accepted.model(), "model-b");
    }

    /// Physical attempts must retain their served model even when two pinned
    /// entries share the same configured provider alias. The route string is
    /// insufficient identity for billing a model downgrade.
    #[tokio::test]
    async fn accounted_same_configured_provider_keeps_pinned_models_distinct() {
        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new_pinned(
                    "shared-display",
                    "openai.shared",
                    "shared-alias",
                    "model-a",
                    Box::new(UsagePersistentEmptyMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                ),
                ReliableModelProviderEntry::new_pinned(
                    "shared-display",
                    "openai.shared",
                    "shared-alias",
                    "model-b",
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "recovered",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&model_provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "requested-model",
                Some(0.0),
            )
            .await;

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.accounting.rejected_attempts().len(), 1);
        let rejected = &outcome.accounting.rejected_attempts()[0];
        assert_eq!(rejected.provider_ref(), "openai.shared");
        assert_eq!(rejected.model(), "model-a");
        let accepted = outcome
            .accounting
            .accepted_route()
            .cloned()
            .expect("fallback must retain its actual pinned model");
        assert_eq!(accepted.provider_ref(), "openai.shared");
        assert_eq!(accepted.model(), "model-b");
    }

    #[tokio::test]
    async fn accounted_report_excludes_provider_error_and_response_content() {
        const ERROR_SENTINEL: &str = "S9470_PROVIDER_ERROR_BODY";
        const RESPONSE_SENTINEL: &str = "S9470_PROVIDER_RESPONSE_BODY";
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "unused",
                        error: ERROR_SENTINEL,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: RESPONSE_SENTINEL,
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("request text must not enter the report")];
        let outcome = ProviderDispatch::from_ref(&model_provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "model",
                Some(0.0),
            )
            .await;

        assert_eq!(
            outcome
                .result
                .expect("fallback response succeeds")
                .response
                .text
                .as_deref(),
            Some(RESPONSE_SENTINEL)
        );
        let report = format!("{:?}", outcome.accounting);
        for secret in [
            ERROR_SENTINEL,
            RESPONSE_SENTINEL,
            "request text must not enter the report",
        ] {
            assert!(
                !report.contains(secret),
                "accounting report leaked {secret}: {report}"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_accounted_calls_keep_attempt_reports_task_local() {
        let make_provider = |provider_ref: &str, served_model: &str| {
            ReliableModelProvider::new_with_entries(
                "test",
                vec![ReliableModelProviderEntry::new_pinned(
                    provider_ref,
                    provider_ref,
                    provider_ref,
                    served_model,
                    Box::new(UsageEmptyThenTextMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                )],
                1,
                1,
            )
        };
        let first = make_provider("openai.first", "model-first");
        let second = make_provider("anthropic.second", "model-second");
        let messages = vec![ChatMessage::user("hello")];
        let first_dispatch = ProviderDispatch::from_ref(&first);
        let second_dispatch = ProviderDispatch::from_ref(&second);

        let (first, second) = tokio::join!(
            first_dispatch.chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "requested-first",
                Some(0.0),
            ),
            second_dispatch.chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "requested-second",
                Some(0.0),
            ),
        );

        for (outcome, provider_ref, model) in [
            (first, "openai.first", "model-first"),
            (second, "anthropic.second", "model-second"),
        ] {
            assert!(outcome.result.is_ok());
            assert_eq!(outcome.accounting.rejected_attempts().len(), 1);
            let rejected = &outcome.accounting.rejected_attempts()[0];
            assert_eq!(rejected.provider_ref(), provider_ref);
            assert_eq!(rejected.model(), model);
            let accepted = outcome
                .accounting
                .accepted_route()
                .cloned()
                .expect("each task keeps its own accepted route");
            assert_eq!(accepted.provider_ref(), provider_ref);
            assert_eq!(accepted.model(), model);
        }
    }

    #[tokio::test]
    async fn accounted_chat_outcome_retains_rejected_attempts_on_error() {
        let messages = vec![ChatMessage::user("hello")];
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "empty".into(),
                    Box::new(UsagePersistentEmptyMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "failure".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "terminal provider failure",
                    }),
                ),
            ],
            0,
            1,
        );

        let outcome = ProviderDispatch::from_ref(&model_provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await;

        assert!(outcome.result.is_err());
        assert_eq!(outcome.accounting.rejected_attempts().len(), 1);
        let rejected = &outcome.accounting.rejected_attempts()[0];
        assert_eq!(rejected.provider_ref(), "empty");
        assert_eq!(rejected.model(), "test");
        assert_eq!(rejected.usage().input_tokens, Some(10));
        assert_eq!(rejected.usage().output_tokens, Some(5));
    }

    #[tokio::test]
    async fn terminal_error_usage_is_accounted_at_the_dispatch_boundary() {
        let messages = vec![ChatMessage::user("hello")];
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "configured.primary".into(),
                Box::new(TerminalUsageErrorMock) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );

        let outcome = ProviderDispatch::from_ref(&provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "served-model",
                Some(0.0),
            )
            .await;
        assert_terminal_usage_accounting(
            outcome.result.map(|response| response.response),
            outcome.accounting,
        );
    }

    #[tokio::test]
    async fn nested_reliable_terminal_usage_is_not_double_counted() {
        let messages = vec![ChatMessage::user("hello")];
        let inner = ReliableModelProvider::new(
            "inner",
            vec![
                (
                    "inner.first".into(),
                    Box::new(TerminalUsageErrorMock) as Box<dyn ModelProvider>,
                ),
                (
                    "inner.second".into(),
                    Box::new(TerminalUsageErrorMock) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let outer = ReliableModelProvider::new(
            "outer",
            vec![(
                "outer.wrapper".into(),
                Box::new(inner) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );

        let outcome = ProviderDispatch::from_ref(&outer)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "served-model",
                Some(0.0),
            )
            .await;

        assert!(outcome.result.is_err());
        let rejected = outcome.accounting.rejected_attempts();
        assert_eq!(rejected.len(), 2);
        assert_eq!(rejected[0].provider_ref(), "inner.first");
        assert_eq!(rejected[1].provider_ref(), "inner.second");
        for attempt in rejected {
            assert_eq!(attempt.model(), "served-model");
            assert_eq!(attempt.usage().input_tokens, Some(10));
            assert_eq!(attempt.usage().output_tokens, Some(5));
        }
    }

    #[tokio::test]
    async fn reliable_then_router_reports_the_router_selected_leaf() {
        let router = RouterModelProvider::new(
            "router",
            vec![(
                "configured.leaf".to_string(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "unused",
                }) as Box<dyn ModelProvider>,
            )],
            vec![(
                "fast".to_string(),
                Route {
                    provider_name: "configured.leaf".to_string(),
                    model: "served-model".to_string(),
                },
            )],
            "default-model".to_string(),
        );
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![(
                "outer-wrapper".into(),
                Box::new(router) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&reliable)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "hint:fast",
                None,
            )
            .await;

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.accounting.attempts().len(), 1);
        let leaf = &outcome.accounting.attempts()[0];
        assert_eq!(
            (leaf.provider_ref(), leaf.model()),
            ("configured.leaf", "served-model")
        );
        assert!(matches!(
            leaf.outcome(),
            crate::dispatch::AttemptUsageOutcome::Missing
        ));
        assert_eq!(
            outcome
                .accounting
                .accepted_route()
                .map(|route| (route.provider_ref(), route.model())),
            Some(("configured.leaf", "served-model"))
        );
    }

    #[tokio::test]
    async fn router_then_reliable_reports_the_reliable_physical_leaf_on_error() {
        let reliable = ReliableModelProvider::new(
            "inner-reliable",
            vec![(
                "inner.actual".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "expected failure",
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let router = RouterModelProvider::new(
            "router",
            vec![(
                "router-child".to_string(),
                Box::new(reliable) as Box<dyn ModelProvider>,
            )],
            vec![(
                "fast".to_string(),
                Route {
                    provider_name: "router-child".to_string(),
                    model: "served-model".to_string(),
                },
            )],
            "default-model".to_string(),
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&router)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "hint:fast",
                None,
            )
            .await;

        assert!(outcome.result.is_err());
        assert_eq!(outcome.accounting.attempts().len(), 1);
        let leaf = &outcome.accounting.attempts()[0];
        assert_eq!(
            (leaf.provider_ref(), leaf.model()),
            ("inner.actual", "served-model")
        );
        assert!(matches!(
            leaf.outcome(),
            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
        assert!(outcome.accounting.accepted_route().is_none());
    }

    #[tokio::test]
    async fn reliable_then_router_failure_reports_the_router_physical_leaf() {
        let router = RouterModelProvider::new(
            "router",
            vec![(
                "configured.leaf".to_string(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "expected failure",
                }) as Box<dyn ModelProvider>,
            )],
            vec![(
                "fast".to_string(),
                Route {
                    provider_name: "configured.leaf".to_string(),
                    model: "served-model".to_string(),
                },
            )],
            "default-model".to_string(),
        );
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![(
                "outer-wrapper".into(),
                Box::new(router) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&reliable)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "hint:fast",
                None,
            )
            .await;

        assert!(outcome.result.is_err());
        assert_eq!(outcome.accounting.attempts().len(), 1);
        assert_eq!(
            (
                outcome.accounting.attempts()[0].provider_ref(),
                outcome.accounting.attempts()[0].model(),
            ),
            ("configured.leaf", "served-model")
        );
        assert!(outcome.accounting.accepted_route().is_none());
    }

    #[tokio::test]
    async fn router_then_reliable_success_reports_the_reliable_physical_leaf() {
        let reliable = ReliableModelProvider::new(
            "inner-reliable",
            vec![(
                "inner.actual".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "unused",
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let router = RouterModelProvider::new(
            "router",
            vec![(
                "router-child".to_string(),
                Box::new(reliable) as Box<dyn ModelProvider>,
            )],
            vec![(
                "fast".to_string(),
                Route {
                    provider_name: "router-child".to_string(),
                    model: "served-model".to_string(),
                },
            )],
            "default-model".to_string(),
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&router)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "hint:fast",
                None,
            )
            .await;

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.accounting.attempts().len(), 1);
        assert_eq!(
            (
                outcome.accounting.attempts()[0].provider_ref(),
                outcome.accounting.attempts()[0].model(),
            ),
            ("inner.actual", "served-model")
        );
        assert_eq!(
            outcome
                .accounting
                .accepted_route()
                .map(|route| (route.provider_ref(), route.model())),
            Some(("inner.actual", "served-model"))
        );
    }

    fn assert_terminal_usage_accounting<T: std::fmt::Debug>(
        result: anyhow::Result<T>,
        accounting: AccountedCallReport,
    ) {
        let error = result.expect_err("the terminal mock must fail");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<TerminalProviderTypedError>()),
            "the final typed cause must remain downcastable: {error:#}"
        );
        assert_eq!(accounting.rejected_attempts().len(), 1);
        let rejected = &accounting.rejected_attempts()[0];
        assert_eq!(rejected.provider_ref(), "configured.primary");
        assert_eq!(rejected.model(), "served-model");
        assert_eq!(rejected.usage().input_tokens, Some(10));
        assert_eq!(rejected.usage().output_tokens, Some(5));
    }

    #[tokio::test]
    async fn chat_exhausted_empty_completions_retain_rejected_usage() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(UsagePersistentEmptyMock {
                    calls: Arc::clone(&calls),
                }),
            )],
            1,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let error = model_provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await
            .expect_err("persistent semantic-empty responses must fail");

        let rejected = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableRejectedCompletionUsage>())
            .expect("rejected usage must survive exhaustion");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>()),
            "the final semantic-empty cause must remain typed alongside usage"
        );
        assert_eq!(rejected.usage.input_tokens, Some(20));
        assert_eq!(rejected.usage.output_tokens, Some(10));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn exhausted_semantic_empty_reliable_call_has_no_accepted_route() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(UsagePersistentEmptyMock {
                    calls: Arc::new(AtomicUsize::new(0)),
                }) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&model_provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await;

        assert!(outcome.result.is_err());
        assert!(outcome.accounting.accepted_route().is_none());
        assert_eq!(outcome.accounting.rejected_attempts().len(), 2);
    }

    #[tokio::test]
    async fn chat_preserves_rejected_usage_on_untruncatable_context_error() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "empty".into(),
                    Box::new(UsagePersistentEmptyMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                ),
                ("context".into(), Box::new(ContextWindowErrorMock)),
            ],
            0,
            1,
        );
        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("hello"),
        ];

        let error = model_provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await
            .expect_err("untruncatable context error must fail");

        assert!(
            error
                .to_string()
                .contains("without breaking message/tool pairing")
        );
        let rejected = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableRejectedCompletionUsage>())
            .expect("rejected usage must survive the early context exit");
        assert!(
            !error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>()),
            "a later context failure supersedes an earlier semantic-empty attempt"
        );
        assert_eq!(rejected.usage.input_tokens, Some(10));
        assert_eq!(rejected.usage.output_tokens, Some(5));
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ContextWindowTypedError>()),
            "the untruncatable context cause must remain downcastable: {error:#}"
        );
    }

    #[tokio::test]
    async fn chat_with_tools_preserves_rejected_usage_on_untruncatable_context_error() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "empty".into(),
                    Box::new(UsagePersistentEmptyMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                ),
                ("context".into(), Box::new(ContextWindowErrorMock)),
            ],
            0,
            1,
        );
        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("hello"),
        ];
        let tools = vec![serde_json::json!({"name": "noop"})];

        let error = model_provider
            .chat_with_tools(&messages, &tools, "test", Some(0.0))
            .await
            .expect_err("untruncatable context error must fail");

        assert!(
            error
                .to_string()
                .contains("without breaking message/tool pairing")
        );
        let rejected = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableRejectedCompletionUsage>())
            .expect("rejected usage must survive the early context exit");
        assert!(
            !error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>()),
            "a later context failure supersedes an earlier semantic-empty attempt"
        );
        assert_eq!(rejected.usage.input_tokens, Some(10));
        assert_eq!(rejected.usage.output_tokens, Some(5));
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ContextWindowTypedError>()),
            "the untruncatable context cause must remain downcastable: {error:#}"
        );
    }

    #[tokio::test]
    async fn chat_with_tools_retries_empty_completion_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(EmptyThenTextMock {
                    calls: Arc::clone(&calls),
                    empty_until_attempt: 1,
                    response: "recovered",
                }),
            )],
            3,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let result = model_provider
            .chat_with_tools(&messages, &[], "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result.text.as_deref(), Some("recovered"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_with_tools_retry_preserves_usage_from_rejected_empty_attempt() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(UsageEmptyThenTextMock {
                    calls: Arc::clone(&calls),
                }),
            )],
            1,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let response = model_provider
            .chat_with_tools(&messages, &[], "test", Some(0.0))
            .await
            .expect("second attempt succeeds");

        let usage = response.usage.expect("combined usage is retained");
        assert_eq!(usage.input_tokens, Some(20));
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_with_history_retries_empty_string_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(EmptyThenTextMock {
                    calls: Arc::clone(&calls),
                    empty_until_attempt: 1,
                    response: "recovered",
                }),
            )],
            3,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let result = model_provider
            .chat_with_history(&messages, "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_with_system_retries_think_only_text_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(ThinkOnlyThenTextMock {
                    calls: Arc::clone(&calls),
                }),
            )],
            1,
            1,
        );
        let result = model_provider
            .chat_with_system(None, "hello", "test", Some(0.0))
            .await
            .expect("think-only text must retry through the Reliable path");

        assert_eq!(result, "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_with_system_falls_back_after_think_only_text() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: 0,
                        response: "<think>internal reasoning</think>",
                        error: "unused",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "from fallback",
                        error: "unused",
                    }),
                ),
            ],
            0,
            1,
        );

        let result = model_provider
            .chat_with_system(None, "hello", "test", Some(0.0))
            .await
            .expect("think-only text must advance to provider fallback");

        assert_eq!(result, "from fallback");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn chat_with_system_retries_empty_string_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(EmptyThenTextMock {
                    calls: Arc::clone(&calls),
                    empty_until_attempt: 1,
                    response: "recovered",
                }),
            )],
            3,
            1,
        );

        // `simple_chat` routes through `ReliableModelProvider::chat_with_system`,
        // the path subagent delegation uses.
        let result = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_persistent_empty_returns_aggregated_error() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(EmptyThenTextMock {
                    calls: Arc::clone(&calls),
                    empty_until_attempt: usize::MAX, // always empty
                    response: "never",
                }),
            )],
            2,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let err = model_provider
            .chat(request, "test", Some(0.0))
            .await
            .expect_err("an exhausted empty completion must not be returned as success");
        assert!(
            err.to_string()
                .contains("All model providers/models failed")
        );
        assert!(err.to_string().contains("empty_response"));
        // Initial attempt + max_retries (2) re-rolls = 3 calls.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn every_reliable_chat_entrypoint_rejects_persistent_empty_completion() {
        let messages = vec![ChatMessage::user("hello")];

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = persistent_empty_reliable(Arc::clone(&calls));
        let error = provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await
            .expect_err("semantic-empty chat result must fail");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>())
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = persistent_empty_reliable(Arc::clone(&calls));
        let error = provider
            .chat_with_tools(&messages, &[], "test", Some(0.0))
            .await
            .expect_err("semantic-empty tool result must fail");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>())
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = persistent_empty_reliable(Arc::clone(&calls));
        let error = provider
            .chat_with_history(&messages, "test", Some(0.0))
            .await
            .expect_err("semantic-empty history result must fail");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>())
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = persistent_empty_reliable(Arc::clone(&calls));
        let error = provider
            .chat_with_system(None, "hello", "test", Some(0.0))
            .await
            .expect_err("semantic-empty system result must fail");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>())
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn every_reliable_chat_entrypoint_uses_the_later_provider_failure_cause() {
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![serde_json::json!({"name": "noop"})];

        let error = semantic_empty_then_provider_error_reliable()
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
            )
            .await
            .expect_err("the later provider failure must fail chat");
        assert_later_provider_failure_supersedes_semantic_empty(&error);

        let error = semantic_empty_then_provider_error_reliable()
            .chat_with_tools(&messages, &tools, "test", Some(0.0))
            .await
            .expect_err("the later provider failure must fail chat_with_tools");
        assert_later_provider_failure_supersedes_semantic_empty(&error);

        let error = semantic_empty_then_provider_error_reliable()
            .chat_with_history(&messages, "test", Some(0.0))
            .await
            .expect_err("the later provider failure must fail chat_with_history");
        assert_later_provider_failure_supersedes_semantic_empty(&error);

        let error = semantic_empty_then_provider_error_reliable()
            .chat_with_system(None, "hello", "test", Some(0.0))
            .await
            .expect_err("the later provider failure must fail chat_with_system");
        assert_later_provider_failure_supersedes_semantic_empty(&error);
    }

    fn assert_later_provider_failure_supersedes_semantic_empty(error: &anyhow::Error) {
        assert!(
            error
                .to_string()
                .contains("event 2 (retry 1/1): retryable; kind=provider_error"),
            "the final provider failure classification must be retained: {error:#}"
        );
        assert!(
            !error
                .to_string()
                .contains("upstream terminal provider failure"),
            "provider-controlled failure text must not reach the terminal summary: {error:#}"
        );
        assert!(
            !error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>()),
            "a later provider failure must supersede the semantic-empty marker: {error:#}"
        );
    }

    #[tokio::test]
    async fn later_provider_failure_keeps_rejected_usage_without_a_semantic_empty_marker() {
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![serde_json::json!({"name": "noop"})];

        let error = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "empty".into(),
                    Box::new(UsagePersistentEmptyMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "failure".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "upstream terminal provider failure",
                    }),
                ),
            ],
            0,
            1,
        )
        .chat(
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking_level: None,
                thinking: None,
            },
            "test",
            Some(0.0),
        )
        .await
        .expect_err("the later provider failure must fail chat");
        assert_later_provider_failure_supersedes_semantic_empty(&error);
        assert_rejected_usage_survives(&error);

        let error = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "empty".into(),
                    Box::new(UsagePersistentEmptyMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "failure".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "upstream terminal provider failure",
                    }),
                ),
            ],
            0,
            1,
        )
        .chat_with_tools(&messages, &tools, "test", Some(0.0))
        .await
        .expect_err("the later provider failure must fail chat_with_tools");
        assert_later_provider_failure_supersedes_semantic_empty(&error);
        assert_rejected_usage_survives(&error);
    }

    fn assert_rejected_usage_survives(error: &anyhow::Error) {
        let rejected = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableRejectedCompletionUsage>())
            .expect("rejected usage must survive the later provider failure");
        assert_eq!(rejected.usage.input_tokens, Some(10));
        assert_eq!(rejected.usage.output_tokens, Some(5));
    }

    #[tokio::test]
    async fn chat_persistent_empty_falls_back_to_next_provider() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(EmptyThenTextMock {
                        calls: Arc::clone(&primary_calls),
                        empty_until_attempt: usize::MAX,
                        response: "never",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(EmptyThenTextMock {
                        calls: Arc::clone(&fallback_calls),
                        empty_until_attempt: 0,
                        response: "recovered by fallback",
                    }),
                ),
            ],
            1,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "test", Some(0.0))
            .await
            .expect("fallback should recover an exhausted empty completion");

        assert_eq!(result.text.as_deref(), Some("recovered by fallback"));
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn chat_nonempty_response_is_not_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(EmptyThenTextMock {
                    calls: Arc::clone(&calls),
                    empty_until_attempt: 0, // never empty
                    response: "direct",
                }),
            )],
            3,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result.text.as_deref(), Some("direct"));
        // A non-empty response must not trigger any re-roll.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn returns_aggregated_error_when_all_providers_fail() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "p1".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "p1 error",
                    }),
                ),
                (
                    "p2".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "p2 error",
                    }),
                ),
            ],
            0,
            1,
        );

        let err = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .expect_err("all model_providers should fail");
        let msg = err.to_string();
        assert!(msg.contains("All model providers/models failed after 2 failure event(s)"));
        assert!(msg.contains("event 1 (retry 1/1): retryable"));
        assert!(msg.contains("event 2 (retry 1/1): retryable"));
        assert!(!msg.contains("p1 error"));
        assert!(!msg.contains("p2 error"));
        assert!(msg.contains("retryable"));
        assert_eq!(
            turn_stop(&err).expect("exhaustion must be typed").code,
            TurnStopCode::ProviderUnavailable
        );
    }

    #[tokio::test]
    async fn exhaustion_after_an_auth_failure_is_typed_as_auth() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "p1".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "401 Unauthorized: invalid api key",
                }),
            )],
            0,
            1,
        );

        let err = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .expect_err("the only model_provider fails");
        let stop = turn_stop(&err).expect("exhaustion must be typed");
        assert_eq!(stop.code, TurnStopCode::ProviderAuth);
        assert!(is_auth_error(&err), "typed auth must reach is_auth_error");
        // Tagging is invisible: the aggregate still says what it always said,
        // and still redacts the raw provider body.
        assert!(
            err.to_string()
                .contains("All model providers/models failed"),
            "got: {err}"
        );
        assert!(!err.to_string().contains("invalid api key"), "got: {err}");
    }

    #[test]
    fn a_typed_context_overflow_classifies_without_its_message() {
        let err = zeroclaw_api::turn_stop::tag(
            anyhow::Error::msg("upstream said something unhelpful"),
            TurnStop::fatal(TurnStopCode::ContextOverflow, "context overflow"),
        );
        assert!(is_context_window_exceeded(&err));
        assert!(!is_non_retryable(&err), "overflow stays retryable");
    }

    #[test]
    fn an_untyped_string_error_still_classifies_through_the_fallback() {
        let err = anyhow::Error::msg("prompt is too long for this model");
        assert!(turn_stop(&err).is_none(), "external errors stay untyped");
        assert!(is_context_window_exceeded(&err));
        assert!(!is_non_retryable(&err));
        assert!(is_auth_error(&anyhow::Error::msg("401 Unauthorized")));
    }

    #[tokio::test]
    async fn excessive_failure_events_are_bounded_without_provider_details() {
        const PROVIDER_COUNT: usize = 64;
        let providers: Vec<(String, Box<dyn ModelProvider>)> = (0..PROVIDER_COUNT)
            .map(|index| {
                (
                    format!("sensitive-provider-identity-{index}"),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "sensitive provider response body: secret-token",
                    }) as Box<dyn ModelProvider>,
                )
            })
            .collect();
        let model_provider = ReliableModelProvider::new("test", providers, 0, 1);

        let err = model_provider
            .simple_chat("hello", "sensitive-model-identity", Some(0.0))
            .await
            .expect_err("all model providers should fail");
        let msg = err.to_string();

        assert!(
            msg.len() <= MAX_FAILURE_AGGREGATE_BYTES,
            "aggregate was {} bytes",
            msg.len()
        );
        assert!(msg.contains("after 64 failure event(s)"));
        assert!(msg.contains("event 8 (retry 1/1): retryable"));
        assert!(!msg.contains("event 9 (retry 1/1): retryable"));
        assert!(msg.contains(&format!(
            "[{} additional failure event(s) omitted]",
            PROVIDER_COUNT - MAX_RETAINED_FAILURE_EVENTS
        )));
        assert!(!msg.contains("sensitive-provider-identity"));
        assert!(!msg.contains("sensitive-model-identity"));
        assert!(!msg.contains("sensitive provider response body"));
        assert!(!msg.contains("secret-token"));
    }

    #[test]
    fn an_unsigned_thinking_rejection_is_not_retried() {
        // The same history fails the same way on every attempt, streamed or not.
        let message = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.0.thinking.signature: Field required"}}"#;
        assert!(is_non_retryable(&anyhow::Error::msg(format!(
            "Anthropic API error (400 Bad Request): {message}"
        ))));
        assert!(is_non_retryable(&anyhow::Error::new(
            StreamError::HttpStatus {
                status: 400,
                message: message.to_string(),
            }
        )));
    }

    #[test]
    fn non_retryable_detects_common_patterns() {
        assert!(is_non_retryable(&anyhow::Error::msg("400 Bad Request")));
        assert!(is_non_retryable(&anyhow::Error::msg("401 Unauthorized")));
        assert!(is_non_retryable(&anyhow::Error::msg("403 Forbidden")));
        assert!(is_non_retryable(&anyhow::Error::msg("404 Not Found")));
        assert!(is_non_retryable(&anyhow::Error::msg(
            "invalid api key provided"
        )));
        assert!(is_non_retryable(&anyhow::Error::msg(
            "authentication failed"
        )));
        assert!(is_non_retryable(&anyhow::Error::msg(
            "model glm-4.7 not found"
        )));
        assert!(is_non_retryable(&anyhow::Error::msg(
            "unsupported model: glm-4.7"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "429 Too Many Requests"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "408 Request Timeout"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "500 Internal Server Error"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg("502 Bad Gateway")));
        assert!(!is_non_retryable(&anyhow::Error::msg("timeout")));
        assert!(!is_non_retryable(&anyhow::Error::msg("connection reset")));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "model overloaded, try again later"
        )));
        // Context window errors are now recoverable (not non-retryable)
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "OpenAI Codex stream error: Your input exceeds the context window of this model."
        )));
    }

    #[test]
    fn typed_non_retryable_marker_takes_precedence_over_retryable_heuristics() {
        let error = anyhow::Error::new(crate::traits::NonRetryableProviderError::new(
            "provider explicitly rejected retry",
        ))
        .context("429 Too Many Requests");
        assert!(is_non_retryable(&error));
    }

    #[test]
    fn terminal_provider_failure_outranks_overload_wording() {
        let is_terminal_provider_failure =
            |error: &anyhow::Error| attempt_failure_signals(error).non_retryable;
        // A typed provider decision is definitive even when its message
        // says "overloaded".
        let typed = anyhow::Error::new(crate::traits::NonRetryableProviderError::new(
            "backend overloaded, refusing further work",
        ));
        assert!(is_terminal_provider_failure(&typed));
        // A business-quota 429 that mentions overload keeps the rate-limit
        // policy, not the overload floor.
        assert!(is_terminal_provider_failure(&anyhow::Error::msg(
            "429 Too Many Requests: insufficient_quota, servers overloaded"
        )));
        // An auth failure with incidental 529 digits is not overloaded (a
        // parsed client status outranks wording), so the heuristic
        // non-retryable classification stands.
        assert!(is_terminal_provider_failure(&anyhow::Error::msg(
            "401 Unauthorized: request req_a529b"
        )));
        // An outer auth status stays terminal when the upstream body
        // quotes an overload status: the marker layer reads the
        // outermost status, and only status-shaped tokens count, so a
        // nested "529" (or a queue-depth "52931") never clears it.
        assert!(is_terminal_provider_failure(&anyhow::Error::msg(
            "Gemini CLI OAuth refresh failed (HTTP 401 Unauthorized): {\"error_description\":\"upstream API error (529 <unknown status code>)\"}"
        )));
        assert!(is_terminal_provider_failure(&anyhow::Error::msg(
            "Gemini CLI OAuth refresh failed (HTTP 401 Unauthorized): {\"error_description\":\"upstream API error (52931 queued requests)\"}"
        )));
        // A typed refusal is terminal (constructed offline, no live
        // response needed).
        let refusal = anyhow::Error::new(AnthropicRefusalError {
            requested_model: "test-model".to_string(),
            category: None,
            usage: None,
            attempted_candidate: None,
            attempted_candidate_index: None,
        });
        assert!(is_terminal_provider_failure(&refusal));
        // Overload wording alone is a transient shed: never terminal.
        assert!(!is_terminal_provider_failure(&anyhow::Error::msg(
            "Anthropic API error (529 <unknown status code>): overloaded"
        )));
        assert!(!is_terminal_provider_failure(&anyhow::Error::msg(
            "ModelProvider error: overloaded_error: Overloaded"
        )));
        assert!(!is_terminal_provider_failure(&anyhow::Error::msg(
            "503 Service Unavailable: OVERLOADED"
        )));
    }

    #[tokio::test]
    async fn reliable_provider_does_not_retry_a_typed_marker_with_retryable_text() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MarkerErrorProvider {
                    calls: Arc::clone(&calls),
                    error: "429 Too Many Requests",
                }),
            )],
            3,
            1,
        );

        provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .expect_err("typed provider failure should be terminal");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Overload wording inside a typed provider decision must not buy
    /// retries: the marker is definitive, so `chat` fires exactly once and
    /// the failure events record `non_retryable`.
    #[tokio::test(start_paused = true)]
    async fn chat_does_not_retry_typed_marker_with_overload_wording() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MarkerErrorProvider {
                    calls: Arc::clone(&calls),
                    error: "backend overloaded, refusing further work",
                }),
            )],
            2,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let err = provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                None,
            )
            .await
            .expect_err("typed provider failure is terminal despite overload wording");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            err.to_string().contains("non_retryable"),
            "failure events must record non_retryable: {err}"
        );
    }

    /// An auth failure whose message carries incidental 529 digits must not
    /// be reclassified as overload: one attempt, `non_retryable` reason.
    #[tokio::test]
    async fn chat_with_system_does_not_retry_auth_failure_with_incidental_529_digits() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "",
                    error: "401 Unauthorized: request req_a529b",
                }),
            )],
            2,
            1,
        );
        let err = provider
            .chat_with_system(None, "hello", "test", None)
            .await
            .expect_err("auth failure with incidental 529 digits must stay terminal");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            err.to_string().contains("non_retryable"),
            "failure events must record non_retryable: {err}"
        );
    }

    /// An outer auth status with an overload status quoted from the
    /// upstream body is terminal: the marker layer reads the outermost
    /// status, so the `chat_with_tools` arm fails fast instead of
    /// retrying the authentication failure against the same candidate.
    #[tokio::test(start_paused = true)]
    async fn chat_with_tools_does_not_retry_outer_auth_status_with_nested_529() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "",
                    error: "Gemini CLI OAuth refresh failed (HTTP 401 Unauthorized): {\"error_description\":\"upstream API error (529 <unknown status code>)\"}",
                }),
            )],
            2,
            1,
        );
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": {"name": "noop", "parameters": {}}
        })];
        let err = provider
            .chat_with_tools(&[], &tools, "test", None)
            .await
            .expect_err("outer auth status with nested 529 must stay terminal");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            err.to_string().contains("non_retryable"),
            "failure events must record non_retryable: {err}"
        );
    }

    /// A mixed quota/overload message is a business quota: one attempt on
    /// the first candidate, then failover. The rate-limit policy, not the
    /// overload floor, governs the message.
    #[tokio::test]
    async fn chat_mixed_quota_overload_message_advances_after_one_attempt() {
        let first_calls = Arc::new(AtomicUsize::new(0));
        let second_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "first".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&first_calls),
                        fail_until_attempt: usize::MAX,
                        response: "",
                        error: "429 Too Many Requests: insufficient_quota, servers overloaded",
                    }),
                ),
                (
                    "second".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&second_calls),
                        fail_until_attempt: 0,
                        response: "recovered",
                        error: "",
                    }),
                ),
            ],
            2,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let resp = provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                None,
            )
            .await
            .expect("second candidate recovers after the quota failure");
        assert_eq!(resp.text.as_deref(), Some("recovered"));
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(Ordering::SeqCst), 1);
    }

    /// Single-candidate pin for the mixed quota/overload message: with no
    /// second candidate the rate-limit cooldown failover branch is
    /// unreachable, so a classification that let overload wording clear
    /// the business-quota decision would retry here (three calls under
    /// `max_retries = 2`) instead of failing fast with the rate-limit
    /// terminal reason.
    #[tokio::test(start_paused = true)]
    async fn chat_mixed_quota_overload_message_is_terminal_on_single_candidate() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "only".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "",
                    error: "429 Too Many Requests: insufficient_quota, servers overloaded",
                }),
            )],
            2,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let err = provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                None,
            )
            .await
            .expect_err("mixed quota/overload message is terminal on a single candidate");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            err.to_string().contains("rate_limited_non_retryable"),
            "failure events must record rate_limited_non_retryable: {err}"
        );
    }

    #[tokio::test]
    async fn typed_context_marker_skips_other_pins_on_the_same_provider() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let primary: Arc<dyn ModelProvider> = Arc::new(MarkerErrorProvider {
            calls: Arc::clone(&primary_calls),
            error: "Your input exceeds the context window of this model",
        });
        let entries = vec![
            ReliableModelProviderEntry::new_pinned(
                "primary",
                "primary.physical",
                "primary",
                "primary-model",
                Box::new(Arc::clone(&primary)),
            ),
            ReliableModelProviderEntry::new_pinned(
                "primary",
                "primary.physical",
                "primary",
                "fallback-model-on-primary",
                Box::new(Arc::clone(&primary)),
            ),
            ReliableModelProviderEntry::new(
                "fallback",
                "fallback.physical",
                Box::new(MockModelProvider {
                    calls: Arc::clone(&fallback_calls),
                    fail_until_attempt: 0,
                    response: "fallback success",
                    error: "unused",
                }),
            ),
        ];
        let provider = ReliableModelProvider::new_with_entries("test", entries, 3, 1);

        let response = provider
            .simple_chat("hello", "requested-model", Some(0.0))
            .await
            .expect("typed rejection should skip sibling pins and reach a distinct provider");
        assert_eq!(response, "fallback success");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn auth_error_detects_common_patterns() {
        assert!(is_auth_error(&anyhow::Error::msg("401 Unauthorized")));
        assert!(is_auth_error(&anyhow::Error::msg("403 Forbidden")));
        assert!(is_auth_error(&anyhow::Error::msg("invalid api key")));
        assert!(is_auth_error(&anyhow::Error::msg("authentication failed")));
        assert!(is_auth_error(&anyhow::Error::msg("token expired")));
        assert!(!is_auth_error(&anyhow::Error::msg("400 Bad Request")));
        assert!(!is_auth_error(&anyhow::Error::msg("429 Too Many Requests")));
        assert!(!is_auth_error(&anyhow::Error::msg("timeout")));
        assert!(!is_auth_error(&anyhow::Error::msg("connection reset")));
    }

    #[test]
    fn provider_error_diagnostic_identifies_connect_timeout_endpoint() {
        let err = anyhow::Error::msg(
            "error sending request for url (https://api.deepseek.com/chat/completions): \
             client error (Connect): operation timed out",
        );

        let diagnostic = provider_error_diagnostic(&err);

        assert_eq!(diagnostic.kind, "connect_timeout");
        assert_eq!(diagnostic.phase, "tls_or_connect");
        assert_eq!(
            diagnostic.endpoint.as_deref(),
            Some("https://api.deepseek.com/chat/completions")
        );
        assert!(diagnostic.hint.contains("VPN"));
    }

    #[test]
    fn endpoint_from_error_text_strips_url_userinfo() {
        let endpoint = endpoint_from_error_text(
            "error sending request for url \
             (https://user:hunter2@inference.host/v1?token=hunter2#debug): timed out",
        );

        assert_eq!(endpoint.as_deref(), Some("https://inference.host/v1"));
    }

    #[test]
    fn sanitized_url_endpoint_scrubs_secret_like_path_segments() {
        let endpoint = sanitized_url_endpoint(
            reqwest::Url::parse(
                "https://user:hunter2@inference.host/v1/sk-secretvalue123/chat?token=hunter2#debug",
            )
            .expect("test URL parses"),
        );

        assert_eq!(endpoint, "https://inference.host/v1/[REDACTED]/chat");
        assert!(!endpoint.contains("secretvalue123"));
        assert!(!endpoint.contains("hunter2"));
    }

    #[test]
    fn endpoint_from_error_text_drops_unparseable_urls() {
        let endpoint = endpoint_from_error_text("error sending request to https://:not-a-url");

        assert_eq!(endpoint, None);
    }

    #[test]
    fn endpoint_from_error_text_preserves_ipv6_host_brackets() {
        let bare = endpoint_from_error_text("error sending request for url (http://[::1]): failed");
        let with_port = endpoint_from_error_text(
            "error sending request for url (http://[::1]:8080/v1): failed",
        );

        assert_eq!(bare.as_deref(), Some("http://[::1]/"));
        assert_eq!(with_port.as_deref(), Some("http://[::1]:8080/v1"));
    }

    #[test]
    fn provider_error_diagnostic_classifies_text_error_branches() {
        let cases = [
            (
                "input exceeds the context window of this model",
                "context_window",
                "request_validation",
                "larger-context model",
            ),
            (
                "missing api key for configured provider",
                "credentials_missing",
                "configuration",
                "configure provider credentials",
            ),
            (
                "Anthropic credentials not set. Run `zeroclaw quickstart` or `zeroclaw config set` to configure.",
                "credentials_missing",
                "configuration",
                "configure provider credentials",
            ),
            (
                "API error (401): missing API key",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                "API error (403): API key not set",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                "401 Unauthorized: invalid api key",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                // The outer adapter status classifies the diagnostic; a
                // 529 quoted from the upstream body is payload, not the
                // response status.
                "Gemini CLI OAuth refresh failed (HTTP 401 Unauthorized): {\"error_description\":\"upstream API error (529 <unknown status code>)\"}",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                "429 Too Many Requests",
                "rate_limited",
                "http_response",
                "quota",
            ),
            (
                "client error (Connect): operation timed out",
                "connect_timeout",
                "tls_or_connect",
                "VPN",
            ),
            (
                "request timed out while waiting for provider",
                "timeout",
                "request",
                "timed out",
            ),
            ("dns resolve failed for provider host", "dns", "dns", "DNS"),
            (
                "model gpt-missing does not exist",
                "model_not_found",
                "http_response",
                "model id",
            ),
            (
                "compatible API error (503 Service Unavailable): overload",
                "provider_server",
                "http_response",
                "server error",
            ),
            (
                "compatible API error (400 Bad Request): malformed request",
                "client_error",
                "http_response",
                "request shape",
            ),
            (
                "compatible API error (400 Bad Request): input exceeds the context window of this model",
                "context_window",
                "request_validation",
                "larger-context model",
            ),
            (
                "HTTP 503 Service Unavailable",
                "provider_server",
                "http_response",
                "server error",
            ),
            (
                "HTTP 404 Not Found",
                "model_not_found",
                "http_response",
                "model id",
            ),
            (
                "HTTP 400 Bad Request",
                "client_error",
                "http_response",
                "request shape",
            ),
            (
                "HTTP request failed: HTTP 503 Service Unavailable",
                "provider_server",
                "http_response",
                "server error",
            ),
            (
                "compatible API error (401 Unauthorized): invalid credentials",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                "compatible API error (403 Forbidden): invalid credentials",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                "compatible API error (429 Too Many Requests): retry later",
                "rate_limited",
                "http_response",
                "quota",
            ),
            (
                "ModelProvider error: 401 Unauthorized: invalid credentials",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                "ModelProvider error: 403 Forbidden: invalid credentials",
                "auth",
                "http_response",
                "credentials",
            ),
            (
                "ModelProvider error: 404 Not Found: unknown model",
                "model_not_found",
                "http_response",
                "model id",
            ),
            (
                "ModelProvider error: 429 Too Many Requests: retry later",
                "rate_limited",
                "http_response",
                "quota",
            ),
            (
                "ModelProvider error: 503 Service Unavailable: overload",
                "provider_server",
                "http_response",
                "server error",
            ),
            (
                "model_provider stream error: ModelProvider error: 404 Not Found: unknown model",
                "model_not_found",
                "http_response",
                "model id",
            ),
            (
                "model_provider stream error: JSON parse error: invalid type: string \"503 Service Unavailable\", expected a sequence at line 1 column 36",
                "provider_error",
                "unknown",
                "inspect provider error",
            ),
            (
                "provider returned an opaque transport error",
                "provider_error",
                "unknown",
                "inspect provider error",
            ),
        ];

        for (message, expected_kind, expected_phase, expected_hint) in cases {
            let diagnostic = provider_error_diagnostic(&anyhow::Error::msg(message));

            assert_eq!(diagnostic.kind, expected_kind, "{message}");
            assert_eq!(diagnostic.phase, expected_phase, "{message}");
            assert!(diagnostic.hint.contains(expected_hint), "{message}");
        }
    }

    #[test]
    fn stream_idle_timeout_classifies_separately_from_request_timeout() {
        let idle = anyhow::Error::msg(
            "no data from provider for 480s (stream idle timeout; raise timeout_secs above 480s to wait longer): error sending request for url (http://gateway.example/v1/chat/completions): operation timed out",
        );
        let diagnostic = provider_error_diagnostic(&idle);
        assert_eq!(diagnostic.kind, "stream_idle_timeout");
        assert_eq!(diagnostic.phase, "stream");
        assert_eq!(diagnostic.stream_idle_timeout_secs, Some(480));

        let failure = ReliableProviderTerminalFailure::from_error(&idle);
        assert_eq!(
            failure.kind(),
            ReliableProviderTerminalFailureKind::StreamIdleTimeout
        );
        assert_eq!(failure.stream_idle_timeout_secs(), Some(480));

        let request = anyhow::Error::msg("request timed out while waiting for provider");
        assert_eq!(provider_error_diagnostic(&request).kind, "timeout");
        assert_eq!(
            ReliableProviderTerminalFailure::from_error(&request).kind(),
            ReliableProviderTerminalFailureKind::Timeout
        );
        assert_eq!(
            ReliableProviderTerminalFailure::from_error(&request).stream_idle_timeout_secs(),
            None
        );

        let wrapped = anyhow::Error::new(crate::traits::StreamError::Http(
            "no data from provider for 300s (stream idle timeout; raise timeout_secs above 300s to wait longer): operation timed out"
                .to_string(),
        ))
        .context("model_provider stream error");
        let wrapped_failure = ReliableProviderTerminalFailure::from_error(&wrapped);
        assert_eq!(
            wrapped_failure.kind(),
            ReliableProviderTerminalFailureKind::StreamIdleTimeout
        );
        assert_eq!(wrapped_failure.stream_idle_timeout_secs(), Some(300));
    }

    #[test]
    fn provider_error_diagnostic_prioritizes_wrapped_structured_http_status() {
        for (status, expected_kind) in [
            (reqwest::StatusCode::UNAUTHORIZED, "auth"),
            (reqwest::StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
        ] {
            let response = reqwest::Response::from(
                axum::http::Response::builder()
                    .status(status)
                    .body(reqwest::Body::default())
                    .expect("test response should build"),
            );
            let error = anyhow::Error::new(
                response
                    .error_for_status()
                    .expect_err("error status should produce an error"),
            )
            .context("missing API key");

            let diagnostic = provider_error_diagnostic(&error);

            assert_eq!(diagnostic.kind, expected_kind, "{status}");
            assert_eq!(diagnostic.phase, "http_response", "{status}");
        }

        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(reqwest::StatusCode::BAD_REQUEST)
                .body(reqwest::Body::default())
                .expect("test response should build"),
        );
        let error = anyhow::Error::new(
            response
                .error_for_status()
                .expect_err("error status should produce an error"),
        )
        .context("input exceeds the context window of this model");

        let diagnostic = provider_error_diagnostic(&error);

        assert_eq!(diagnostic.kind, "context_window");
        assert_eq!(diagnostic.phase, "request_validation");
    }

    #[test]
    fn terminal_provider_failure_keeps_attempt_diagnostics_out_of_presentation_type() {
        let mut failures = FailureEvents::default();
        failures.push("event 1 (retry 1/1): retryable; provider detail".to_string());
        let error = reliable_terminal_error_with_cause(
            Some("custom.truefoundry"),
            failures,
            RejectedAttemptUsage::default(),
            false,
            Some(anyhow::Error::msg(
                "error sending request for url (http://127.0.0.1:11434/v1/chat/completions): \
                 client error (Connect): connection refused",
            )),
        );

        assert!(error.to_string().contains("event 1 (retry 1/1)"));
        let failure = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
            .expect("terminal provider failure must retain its typed presentation cause");
        assert_eq!(
            failure.kind(),
            ReliableProviderTerminalFailureKind::Connection
        );
        assert_eq!(failure.provider(), Some("custom.truefoundry"));
        assert_eq!(
            failure.endpoint(),
            Some("http://127.0.0.1:11434/v1/chat/completions")
        );
        assert!(failure.endpoint_is_local());
        assert!(error.chain().any(|cause| {
            cause
                .to_string()
                .contains("client error (Connect): connection refused")
        }));
    }

    #[test]
    fn terminal_provider_failure_keeps_stream_idle_timeout_bound() {
        let mut failures = FailureEvents::default();
        failures.push("event 1 (retry 1/1): retryable; provider detail".to_string());
        let error = reliable_terminal_error_with_cause(
            Some("custom.truefoundry"),
            failures,
            RejectedAttemptUsage::default(),
            false,
            Some(anyhow::Error::msg(
                "no data from provider for 300s (stream idle timeout; raise timeout_secs above 300s to wait longer): operation timed out",
            )),
        );

        let failure = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
            .expect("terminal provider failure must retain its typed presentation cause");
        assert_eq!(
            failure.kind(),
            ReliableProviderTerminalFailureKind::StreamIdleTimeout
        );
        assert_eq!(failure.stream_idle_timeout_secs(), Some(300));
        assert!(
            !error.to_string().contains("no data from provider"),
            "presentation Display must keep the retry envelope, not the idle wording"
        );
    }

    #[tokio::test]
    async fn recorded_stream_idle_timeout_keeps_bound_and_failed_candidate() {
        let scope = crate::dispatch::AccountedChatScope::new();
        scope
            .scope(async {
                activate_stream_recovery_after_first_poll(
                    Arc::new(RecoveryOwner),
                    0,
                    0,
                    "openrouter.failed".into(),
                    "openrouter.failed".into(),
                );
                scope.record_stream_recovery_failure(&anyhow::Error::new(StreamError::Http(
                    "no data from provider for 480s (stream idle timeout)".into(),
                )));
                let error = reliable_terminal_error_with_cause(
                    Some("anthropic.requested"),
                    FailureEvents::default(),
                    RejectedAttemptUsage::default(),
                    false,
                    None,
                );
                let failure = error
                    .downcast_ref::<ReliableProviderTerminalFailure>()
                    .unwrap();
                assert_eq!(
                    failure.kind(),
                    ReliableProviderTerminalFailureKind::StreamIdleTimeout
                );
                assert_eq!(failure.stream_idle_timeout_secs(), Some(480));
                assert_eq!(failure.provider(), Some("openrouter.failed"));
                assert!(failure.terminal_cause().is_none());
            })
            .await;
    }

    #[test]
    fn terminal_provider_failure_preserves_rejected_usage_accounting() {
        let mut failures = FailureEvents::default();
        failures.push("event 1 (retry 1/1): retryable; provider detail".to_string());
        let error = reliable_terminal_error_with_cause(
            None,
            failures,
            RejectedAttemptUsage {
                legacy: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    ..TokenUsage::default()
                }),
                ..RejectedAttemptUsage::default()
            },
            false,
            Some(anyhow::Error::msg(
                "compatible API error (503 Service Unavailable)",
            )),
        );

        assert_rejected_usage_survives(&error);
        assert!(error.chain().any(|cause| {
            cause
                .downcast_ref::<ReliableProviderTerminalFailure>()
                .is_some()
        }));
    }

    #[tokio::test]
    async fn anthropic_missing_credentials_reach_typed_terminal_failure() {
        let model_provider = ReliableModelProvider::new(
            "anthropic",
            vec![(
                "anthropic".into(),
                Box::new(AnthropicModelProvider::builder("anthropic").build()),
            )],
            0,
            1,
        );

        let error = model_provider
            .simple_chat("hello", "claude-sonnet-4-5", Some(0.0))
            .await
            .expect_err("missing Anthropic credentials should fail");
        let failure = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
            .expect("Reliable must retain the typed Anthropic failure");

        assert_eq!(
            failure.kind(),
            ReliableProviderTerminalFailureKind::CredentialsMissing
        );
    }

    #[test]
    fn failure_summary_contains_only_safe_diagnostic_fields() {
        let diagnostic = ProviderErrorDiagnostic::classified(
            "connect_timeout",
            "tls_or_connect",
            "check network, VPN, or firewall",
            Some("https://api.deepseek.com/chat/completions".to_string()),
        );
        let mut failures = FailureEvents::default();

        push_failure(&mut failures, 1, 3, "retryable", Some(&diagnostic));

        let summary = failure_aggregate(&failures);
        assert!(summary.contains("event 1 (retry 1/3): retryable"));
        assert!(summary.contains("kind=connect_timeout"));
        assert!(summary.contains("phase=tls_or_connect"));
        assert!(summary.contains("hint=check network, VPN, or firewall"));
        assert!(!summary.contains("https://api.deepseek.com/chat/completions"));
        assert!(!summary.contains("operation timed out"));
    }

    #[test]
    fn failure_aggregate_enforces_byte_limit_when_an_event_does_not_fit() {
        let mut failures = FailureEvents::default();
        failures.push("provider-controlled-body".repeat(MAX_FAILURE_AGGREGATE_BYTES));

        let summary = failure_aggregate(&failures);

        assert!(summary.len() <= MAX_FAILURE_AGGREGATE_BYTES);
        assert!(summary.contains("after 1 failure event(s)"));
        assert!(summary.contains("[1 additional failure event(s) omitted]"));
        assert!(!summary.contains("provider-controlled-body"));
    }

    #[tokio::test]
    async fn context_window_error_aborts_retries_and_model_fallbacks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut model_fallbacks = std::collections::HashMap::new();
        model_fallbacks.insert(
            "gpt-5.3-codex".to_string(),
            vec!["gpt-5.2-codex".to_string()],
        );

        let model_provider = ReliableModelProvider::new("test", vec![(
                "openai-codex".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "OpenAI Codex stream error: Your input exceeds the context window of this model. Please adjust your input and try again.",
                }),
            )],
            4,
            1,
        )
        .with_model_fallbacks(model_fallbacks);

        let err = model_provider
            .simple_chat("hello", "gpt-5.3-codex", Some(0.0))
            .await
            .expect_err("context window overflow should fail fast");
        let msg = err.to_string();

        assert!(msg.contains("context window"));
        // chat_with_system has no history to truncate, so it bails immediately
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn aggregated_error_marks_non_retryable_model_mismatch_without_provider_text() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "custom".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "unsupported model: glm-4.7",
                }),
            )],
            3,
            1,
        );

        let err = model_provider
            .simple_chat("hello", "glm-4.7", Some(0.0))
            .await
            .expect_err("model_provider should fail");
        let msg = err.to_string();

        assert!(msg.contains("All model providers/models failed after 1 failure event(s)"));
        assert!(msg.contains("non_retryable"));
        assert!(msg.contains("kind=model_not_found"));
        assert!(!msg.contains("unsupported model: glm-4.7"));
        // Non-retryable errors should not consume retry budget.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn skips_retries_on_non_retryable_error() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "401 Unauthorized",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "from fallback",
                        error: "fallback err",
                    }),
                ),
            ],
            3,
            1,
        );

        let result = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "from fallback");
        // Primary should have been called only once (no retries)
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn chat_with_history_retries_then_recovers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 1,
                    response: "history ok",
                    error: "temporary",
                }),
            )],
            2,
            1,
        );

        let messages = vec![ChatMessage::system("system"), ChatMessage::user("hello")];
        let result = model_provider
            .chat_with_history(&messages, "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "history ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_with_history_falls_back() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "primary down",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "fallback ok",
                        error: "fallback err",
                    }),
                ),
            ],
            1,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let result = model_provider
            .chat_with_history(&messages, "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "fallback ok");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    // ── New tests: model failover ──

    #[tokio::test]
    async fn model_failover_tries_fallback_model() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = Arc::new(ModelAwareMock {
            calls: Arc::clone(&calls),
            models_seen: parking_lot::Mutex::new(Vec::new()),
            fail_models: vec!["claude-opus"],
            response: "ok from sonnet",
        });

        let mut fallbacks = HashMap::new();
        fallbacks.insert("claude-opus".to_string(), vec!["claude-sonnet".to_string()]);

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "anthropic".into(),
                Box::new(mock.clone()) as Box<dyn ModelProvider>,
            )],
            0, // no retries — force immediate model failover
            1,
        )
        .with_model_fallbacks(fallbacks);

        let result = model_provider
            .simple_chat("hello", "claude-opus", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result, "ok from sonnet");

        let seen = mock.models_seen.lock();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], "claude-opus");
        assert_eq!(seen[1], "claude-sonnet");
    }

    #[tokio::test]
    async fn model_failover_all_models_fail() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = Arc::new(ModelAwareMock {
            calls: Arc::clone(&calls),
            models_seen: parking_lot::Mutex::new(Vec::new()),
            fail_models: vec!["model-a", "model-b", "model-c"],
            response: "never",
        });

        let mut fallbacks = HashMap::new();
        fallbacks.insert(
            "model-a".to_string(),
            vec!["model-b".to_string(), "model-c".to_string()],
        );

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "p1".into(),
                Box::new(mock.clone()) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        )
        .with_model_fallbacks(fallbacks);

        let err = model_provider
            .simple_chat("hello", "model-a", Some(0.0))
            .await
            .expect_err("all models should fail");
        assert!(
            err.to_string()
                .contains("All model providers/models failed after 3 failure event(s)")
        );

        let seen = mock.models_seen.lock();
        assert_eq!(seen.len(), 3);
    }

    // ── New tests: auth rotation ──

    #[tokio::test]
    async fn auth_rotation_cycles_keys() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "p".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "",
                }),
            )],
            0,
            1,
        )
        .with_api_keys(vec!["key-a".into(), "key-b".into(), "key-c".into()]);

        // Rotate 5 times, verify round-robin
        let keys: Vec<&str> = (0..5)
            .map(|_| model_provider.rotate_key().unwrap())
            .collect();
        assert_eq!(keys, vec!["key-a", "key-b", "key-c", "key-a", "key-b"]);
    }

    #[tokio::test]
    async fn auth_rotation_returns_none_when_empty() {
        let model_provider = ReliableModelProvider::new("test", vec![], 0, 1);
        assert!(model_provider.rotate_key().is_none());
    }

    #[test]
    fn api_key_tail_never_starts_inside_a_character() {
        assert_eq!(api_key_tail("key-abcd"), "abcd");
        assert_eq!(api_key_tail("key-é12"), "é12");
        assert_eq!(api_key_tail("key-🔑"), "🔑");
        assert_eq!(api_key_tail("abc"), "abc");
        assert_eq!(api_key_tail(""), "");
        // The last four bytes start inside `日`, so only `本` is shown.
        assert_eq!(api_key_tail("key-日本"), "本");
    }

    #[tokio::test]
    async fn rate_limit_key_rotation_note_survives_a_multibyte_key() {
        use tracing_subscriber::util::SubscriberInitExt;
        // The rotation note is only formatted when a subscriber takes WARN
        // events, as the daemon's does.
        let _subscriber = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .set_default();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "p".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 1,
                    response: "ok",
                    error: "429 Too Many Requests",
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        )
        // The last four bytes of this key start inside `日`.
        .with_api_keys(vec!["key-日本".into()]);

        let result = model_provider.simple_chat("hello", "test", Some(0.0)).await;
        assert!(result.is_err(), "the only attempt was rate limited");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // ── New tests: Retry-After parsing ──

    #[test]
    fn parse_retry_after_integer() {
        let err = anyhow::Error::msg("429 Too Many Requests, Retry-After: 5");
        assert_eq!(parse_retry_after_ms(&err), Some(5000));
    }

    #[test]
    fn parse_retry_after_float() {
        let err = anyhow::Error::msg("Rate limited. retry_after: 2.5 seconds");
        assert_eq!(parse_retry_after_ms(&err), Some(2500));
    }

    #[test]
    fn parse_retry_after_missing() {
        let err = anyhow::Error::msg("500 Internal Server Error");
        assert_eq!(parse_retry_after_ms(&err), None);
    }

    #[test]
    fn rate_limited_detection() {
        assert!(is_rate_limited(&anyhow::Error::msg(
            "429 Too Many Requests"
        )));
        assert!(is_rate_limited(&anyhow::Error::msg(
            "HTTP 429 rate limit exceeded"
        )));
        assert!(!is_rate_limited(&anyhow::Error::msg("401 Unauthorized")));
        assert!(!is_rate_limited(&anyhow::Error::msg(
            "500 Internal Server Error"
        )));
    }

    #[test]
    fn non_retryable_rate_limit_detects_plan_restricted_model() {
        let err = anyhow::Error::msg(
            "API error (429 Too Many Requests): {\"code\":1311,\"message\":\"the current account plan does not include glm-5\"}",
        );
        assert!(
            attempt_failure_signals(&err).non_retryable_rate_limit,
            "plan-restricted 429 should skip retries"
        );
    }

    #[test]
    fn non_retryable_rate_limit_detects_insufficient_balance() {
        let err = anyhow::Error::msg(
            "API error (429 Too Many Requests): {\"code\":1113,\"message\":\"insufficient balance\"}",
        );
        assert!(
            attempt_failure_signals(&err).non_retryable_rate_limit,
            "insufficient-balance 429 should skip retries"
        );
    }

    #[test]
    fn non_retryable_rate_limit_does_not_flag_generic_429() {
        let err = anyhow::Error::msg("429 Too Many Requests: rate limit exceeded");
        assert!(
            !attempt_failure_signals(&err).non_retryable_rate_limit,
            "generic rate-limit 429 should remain retryable"
        );
    }

    #[test]
    fn compute_backoff_uses_retry_after() {
        let model_provider = ReliableModelProvider::new("test", vec![], 0, 500);
        let err = anyhow::Error::msg("429 Retry-After: 3");
        assert_eq!(model_provider.compute_backoff(500, &err), 3_000);
    }

    #[test]
    fn compute_backoff_caps_at_30s() {
        let model_provider = ReliableModelProvider::new("test", vec![], 0, 500);
        let err = anyhow::Error::msg("429 Retry-After: 120");
        assert_eq!(model_provider.compute_backoff(500, &err), 30_000);
    }

    #[test]
    fn compute_backoff_falls_back_to_base() {
        let model_provider = ReliableModelProvider::new("test", vec![], 0, 500);
        let err = anyhow::Error::msg("500 Server Error");
        assert_eq!(model_provider.compute_backoff(500, &err), 500);
    }

    #[test]
    fn is_overloaded_matches_status_and_message_signals() {
        // Typed reqwest error carrying a 529 status (built offline).
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(529)
                .body("overloaded")
                .expect("static test response"),
        );
        let typed = anyhow::Error::new(response.error_for_status().expect_err("529 is an error"));
        assert!(is_overloaded(&typed), "reqwest 529 must match");

        // Anthropic SSE error type carried in the message.
        assert!(is_overloaded(&anyhow::Error::msg(
            "ModelProvider error: overloaded_error: Overloaded"
        )));
        // Recognised `ModelProvider error:` prefix yields the status
        // (gateway style).
        assert!(is_overloaded(&anyhow::Error::msg(
            "ModelProvider error: 529 <unknown status code>: Overloaded"
        )));
        // Marker layer: the crate's `api error (` marker yields the status
        // even when the payload wording alone would carry it.
        assert!(is_overloaded(&anyhow::Error::msg(
            "Anthropic API error (529 <unknown status code>): {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"
        )));
        // Case-insensitive: a 503 body that says "OVERLOADED" is an overload
        // signal too (same provider_server classification, plus the floor).
        assert!(is_overloaded(&anyhow::Error::msg(
            "503 Service Unavailable: OVERLOADED"
        )));
        assert!(is_overloaded(&anyhow::Error::msg(
            "Anthropic API error (503 Service Unavailable): overloaded_error"
        )));
        assert!(is_overloaded(&anyhow::Error::msg(
            "ModelProvider error: 502 Bad Gateway: upstream overloaded"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "Anthropic API error (400 Bad Request): prompt has 529 tokens"
        )));
        // The marker layer reads the outermost status and only
        // status-shaped tokens: an adapter's own HTTP status wins over a
        // status quoted from the upstream body, and "52931 queued
        // requests" is a queue depth, not a 529.
        assert!(!is_overloaded(&anyhow::Error::msg(
            "Gemini CLI OAuth refresh failed (HTTP 401 Unauthorized): {\"error_description\":\"upstream API error (529 <unknown status code>)\"}"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "Gemini CLI OAuth refresh failed (HTTP 401 Unauthorized): {\"error_description\":\"upstream API error (52931 queued requests)\"}"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "Anthropic API error (52931 queued requests)"
        )));
        // The outer status is the real one: an outer 529 with a quoted
        // 401 in the body is an overload, not an auth failure.
        assert!(is_overloaded(&anyhow::Error::msg(
            "Gemini CLI OAuth refresh failed (HTTP 529 overloaded): {\"error\":\"upstream API error (401 Unauthorized)\"}"
        )));

        // The predicate classifies the shared provider_server kind, matching
        // any other 5xx.
        let diagnostic = provider_error_diagnostic(&anyhow::Error::msg(
            "ModelProvider error: overloaded_error: Overloaded",
        ));
        assert_eq!(diagnostic.kind, "provider_server");

        // Negatives: other failure classes never match, and the singular
        // word "overload" is prose, not the provider's overload signal — a
        // plain 503 keeps the ordinary server-error policy (base backoff, no
        // floor). The status half matches status-shaped runs only, so "529"
        // inside a larger number (token counts below) is not an overload
        // signal: this predicate overrides non-retryable classification in
        // the retry loop, and a 400 whose body merely mentions a token count
        // must not be retried. The predicate only ever sees error values, so
        // response text containing "Overloaded" cannot reach it.
        assert!(!is_overloaded(&anyhow::Error::msg("429 Too Many Requests")));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "401 Unauthorized: bad key"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "503 Service Unavailable: overload"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "maximum context length exceeded"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "400 Bad Request: prompt is 15290 tokens, limit 8192"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "400 Bad Request: input has 52931 tokens"
        )));
        // Shape rule, shared with `embedded_client_status`: a status is a
        // run of exactly three digits with non-alphanumeric neighbours, so
        // digits glued to letters ("req_a529b", "model529b",
        // "chatcmpl-529abc") or to more digits ("0529") are never a status,
        // and a leading-zero run is four digits, not a three-digit status.
        assert!(!is_overloaded(&anyhow::Error::msg(
            "401 Unauthorized: request req_a529b"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "unknown model model529b for this key"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "no such completion chatcmpl-529abc"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "gateway reported 0529 queued requests"
        )));
        // A parsed client status outranks overload wording: a bad request
        // and a rate limit are client decisions, not a server shed.
        assert!(!is_overloaded(&anyhow::Error::msg(
            "400 Bad Request: prompt has 529 tokens"
        )));
        assert!(!is_overloaded(&anyhow::Error::msg(
            "429 Too Many Requests: insufficient_quota, servers overloaded"
        )));
    }

    #[test]
    fn embedded_status_code_admits_by_acceptor() {
        // A non-client acceptor: the overload probe looking for a bare 529.
        // A status-shaped 529 between spaces is found.
        assert_eq!(
            embedded_status_code("shed 529 retry later", |code| code == 529),
            Some(529)
        );
        // Digits glued to letters on either side are not a status.
        assert_eq!(
            embedded_status_code("request req_a529b failed", |code| code == 529),
            None
        );
        // A leading-zero run is four digits, not a three-digit status.
        assert_eq!(
            embedded_status_code("queue depth 0529", |code| code == 529),
            None
        );
        // The first accepted code wins when two are present.
        assert_eq!(
            embedded_status_code("saw 530 then 529", |code| matches!(code, 529 | 530)),
            Some(530)
        );
    }

    #[test]
    fn http_status_from_error_text_prefers_outer_status_and_status_shaped_tokens() {
        // Inputs are lowercase: both callers pass a lowercased message.
        // The outer adapter status wins over a status quoted from the
        // upstream body (the Gemini CLI OAuth refresh adapter wraps its
        // own response status around the body it received).
        assert_eq!(
            http_status_from_error_text(
                "gemini cli oauth refresh failed (http 401 unauthorized): {\"error_description\":\"upstream api error (529 <unknown status code>)\"}"
            ),
            Some(401)
        );
        // A marker-adjacent run of more than three digits is not a
        // status: "52931 queued requests" is a queue depth, not a 529.
        assert_eq!(
            http_status_from_error_text(
                "gemini cli oauth refresh failed (http 401 unauthorized): {\"error_description\":\"upstream api error (52931 queued requests)\"}"
            ),
            Some(401)
        );
        assert_eq!(
            http_status_from_error_text("anthropic api error (52931 queued requests)"),
            None
        );
        assert_eq!(http_status_from_error_text("http 52931"), None);
        // The outer status is the real one: an outer 529 with a quoted
        // 401 in the body is an overload, not an auth failure.
        assert_eq!(
            http_status_from_error_text(
                "gemini cli oauth refresh failed (http 529 overloaded): {\"error\":\"upstream api error (401 unauthorized)\"}"
            ),
            Some(529)
        );
        // Unchanged positives: a lone marker status, and the
        // `modelprovider error:` prefix path.
        assert_eq!(
            http_status_from_error_text(
                "anthropic api error (529 <unknown status code>): overloaded"
            ),
            Some(529)
        );
        assert_eq!(
            http_status_from_error_text(
                "modelprovider error: 529 <unknown status code>: overloaded"
            ),
            Some(529)
        );
        // A marker whose token is not status-shaped is skipped; the next
        // valid marker counts.
        assert_eq!(
            http_status_from_error_text("anthropic api error (unknown): http 401"),
            Some(401)
        );
    }

    #[test]
    fn compute_backoff_overload_floors_at_2s_without_retry_after() {
        let model_provider = ReliableModelProvider::new("test", vec![], 0, 500);
        let err = anyhow::Error::msg("ModelProvider error: overloaded_error: Overloaded");
        // Base below the floor: the floor binds.
        assert_eq!(model_provider.compute_backoff(500, &err), 2_000);
        // Base above the floor: the base wins.
        assert_eq!(model_provider.compute_backoff(4_000, &err), 4_000);
    }

    #[test]
    fn compute_backoff_overload_honors_retry_after() {
        let model_provider = ReliableModelProvider::new("test", vec![], 0, 500);
        let err = anyhow::Error::msg("overloaded_error: Overloaded (Retry-After: 1)");
        assert_eq!(model_provider.compute_backoff(500, &err), 1_000);
    }

    // ── §2.1 API auth error (401/403) tests ──────────────────

    #[test]
    fn non_retryable_detects_401() {
        let err = anyhow::Error::msg("API error (401 Unauthorized): invalid api key");
        assert!(
            is_non_retryable(&err),
            "401 errors must be detected as non-retryable"
        );
    }

    #[test]
    fn non_retryable_detects_403() {
        let err = anyhow::Error::msg("API error (403 Forbidden): access denied");
        assert!(
            is_non_retryable(&err),
            "403 errors must be detected as non-retryable"
        );
    }

    #[test]
    fn non_retryable_detects_404() {
        let err = anyhow::Error::msg("API error (404 Not Found): model not found");
        assert!(
            is_non_retryable(&err),
            "404 errors must be detected as non-retryable"
        );
    }

    #[test]
    fn non_retryable_does_not_flag_429() {
        let err = anyhow::Error::msg("429 Too Many Requests");
        assert!(
            !is_non_retryable(&err),
            "429 must NOT be treated as non-retryable (it is retryable with backoff)"
        );
    }

    #[test]
    fn non_retryable_does_not_flag_408() {
        let err = anyhow::Error::msg("408 Request Timeout");
        assert!(
            !is_non_retryable(&err),
            "408 must NOT be treated as non-retryable (it is retryable)"
        );
    }

    #[test]
    fn non_retryable_does_not_flag_500() {
        let err = anyhow::Error::msg("500 Internal Server Error");
        assert!(
            !is_non_retryable(&err),
            "500 must NOT be treated as non-retryable (server errors are retryable)"
        );
    }

    #[test]
    fn non_retryable_does_not_flag_502() {
        let err = anyhow::Error::msg("502 Bad Gateway");
        assert!(
            !is_non_retryable(&err),
            "502 must NOT be treated as non-retryable"
        );
    }

    #[test]
    fn non_retryable_ignores_stream_idle_timeout_messages() {
        let err = anyhow::Error::msg(
            "no data from provider for 480s (stream idle timeout; raise timeout_secs above 480s to wait longer): error sending request for url (http://gateway.example/v1/chat/completions): operation timed out",
        );
        assert!(
            !is_non_retryable(&err),
            "a stream idle timeout must stay retryable so the user's turn is preserved"
        );
        let err = anyhow::Error::msg(
            "no data from provider for 3600s (stream idle timeout; raise timeout_secs above 3600s to wait longer): error sending request for url (http://gateway.example/v1/chat/completions): operation timed out",
        );
        assert!(
            !is_non_retryable(&err),
            "an hour-long idle bound is still not a client error"
        );
        let err = anyhow::Error::msg(
            "no data from provider for 480s (stream idle timeout): error sending request for url (http://gateway.example/v1/chat/completions): operation timed out",
        );
        assert!(
            !is_non_retryable(&err),
            "the fixed-bound idle rendering must also stay retryable"
        );
    }

    #[test]
    fn non_retryable_detects_status_shaped_numbers_only() {
        assert!(is_non_retryable(&anyhow::Error::msg("HTTP 401")));
        assert!(is_non_retryable(&anyhow::Error::msg(
            "upstream rejected the call: \"code\":404, model missing"
        )));
        assert!(is_non_retryable(&anyhow::Error::msg(
            "status=403 forbidden"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "waited 480s for first byte"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "code 0409 from gateway"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "spent 4800 ms connecting"
        )));
    }

    // ── §2.2 Rate limit Retry-After edge cases ───────────────

    #[test]
    fn parse_retry_after_zero() {
        let err = anyhow::Error::msg("429 Too Many Requests, Retry-After: 0");
        assert_eq!(
            parse_retry_after_ms(&err),
            Some(0),
            "Retry-After: 0 should parse as 0ms"
        );
    }

    #[test]
    fn parse_retry_after_with_underscore_separator() {
        let err = anyhow::Error::msg("rate limited, retry_after: 10");
        assert_eq!(
            parse_retry_after_ms(&err),
            Some(10_000),
            "retry_after with underscore must be parsed"
        );
    }

    #[test]
    fn parse_retry_after_space_separator() {
        let err = anyhow::Error::msg("Retry-After 7");
        assert_eq!(
            parse_retry_after_ms(&err),
            Some(7000),
            "Retry-After with space separator must be parsed"
        );
    }

    #[test]
    fn parse_retry_after_survives_text_whose_lowercase_changes_length() {
        // 'İ' is two bytes; its lowercase form is three, so an offset found in
        // a Unicode-lowercased copy runs past the end of, or into the middle
        // of a character in, the original message.
        let err = anyhow::Error::msg(
            "custom API error (429 Too Many Requests): İSTEK LİMİTİ aşıldı. Retry-After: 5",
        );
        assert_eq!(parse_retry_after_ms(&err), Some(5000));

        let err = anyhow::Error::msg("custom API error (429 Too Many Requests): İretry-after:é");
        assert_eq!(parse_retry_after_ms(&err), None);
    }

    #[test]
    fn parse_retry_after_ignores_a_value_too_large_for_a_duration() {
        let err = anyhow::Error::msg(
            "custom API error (429 Too Many Requests): retry_after: 100000000000000000000",
        );
        assert_eq!(parse_retry_after_ms(&err), None);
    }

    #[test]
    fn rate_limited_false_for_generic_error() {
        let err = anyhow::Error::msg("Connection refused");
        assert!(
            !is_rate_limited(&err),
            "generic errors must not be flagged as rate-limited"
        );
    }

    // ── §2.3 Malformed API response error classification ─────

    #[tokio::test]
    async fn non_retryable_skips_retries_for_401() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "API error (401 Unauthorized): invalid key",
                }),
            )],
            5,
            1,
        );

        let result = model_provider.simple_chat("hello", "test", Some(0.0)).await;
        assert!(result.is_err(), "401 should fail without retries");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "must not retry on 401 — should be exactly 1 call"
        );
    }

    #[tokio::test]
    async fn non_retryable_rate_limit_skips_retries_for_plan_errors() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "never",
                    error: "API error (429 Too Many Requests): {\"code\":1311,\"message\":\"plan does not include glm-5\"}",
                }),
            )],
            5,
            1,
        );

        let result = model_provider.simple_chat("hello", "test", Some(0.0)).await;
        assert!(
            result.is_err(),
            "plan-restricted 429 should fail quickly without retrying"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "must not retry non-retryable 429 business errors"
        );
    }

    #[test]
    fn cooldown_state_expires_and_cleans_itself() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "boom",
                }),
            )],
            0,
            1,
        );
        let err = anyhow::Error::msg("429 Too Many Requests, Retry-After: 0");

        let cooldown = model_provider.set_rate_limit_cooldown("primary", &err);

        assert_eq!(cooldown, Duration::ZERO);
        assert!(
            !model_provider.provider_cooldown_active("primary"),
            "zero-length cooldown should expire and be removed on read"
        );
    }

    /// The 429 body OpenAI Codex returns when a subscription seat's rolling
    /// window is used up, as the shared `api_error` renders it.
    const CODEX_USAGE_LIMIT_429: &str = "OpenAI Codex API error (429 Too Many Requests): {\"error\":{\"type\":\"usage_limit_reached\",\"message\":\"The usage limit has been reached\",\"plan_type\":\"team\",\"limit_window_minutes\":300,\"resets_in_seconds\":7144}}";

    #[test]
    fn stated_reset_is_read_from_the_quota_body() {
        let codex = anyhow::Error::msg(CODEX_USAGE_LIMIT_429);
        assert_eq!(parse_stated_reset_ms(&codex), Some(7_144_000));

        let in_ten_minutes = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let at = anyhow::Error::msg(format!(
            "429 Too Many Requests: {{\"error\":{{\"resets_at\":{in_ten_minutes}}}}}"
        ));
        let ms = parse_stated_reset_ms(&at).unwrap();
        assert!((595_000..=600_000).contains(&ms), "{ms}");

        let plain = anyhow::Error::msg("429 Too Many Requests, Retry-After: 30");
        assert_eq!(parse_stated_reset_ms(&plain), None);

        let due_now = anyhow::Error::msg("429: {\"resets_in_seconds\":0}");
        assert_eq!(parse_stated_reset_ms(&due_now), None);
        let in_the_past = anyhow::Error::msg("429: {\"resets_at\":1000}");
        assert_eq!(parse_stated_reset_ms(&in_the_past), None);
    }

    #[test]
    fn a_stated_reset_sets_a_long_bounded_cooldown() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "boom",
                }),
            )],
            0,
            1,
        );

        let codex = anyhow::Error::msg(CODEX_USAGE_LIMIT_429);
        assert_eq!(
            model_provider.set_rate_limit_cooldown("primary", &codex),
            Duration::from_secs(7144)
        );

        let days = anyhow::Error::msg("429: {\"resets_in_seconds\":999999}");
        assert_eq!(
            model_provider.set_rate_limit_cooldown("primary", &days),
            ReliableModelProvider::STATED_RESET_COOLDOWN_CAP
        );

        // A reset already in the past leaves Retry-After in charge.
        let stale = anyhow::Error::msg("429: {\"resets_at\":1000}, Retry-After: 30");
        assert_eq!(
            model_provider.set_rate_limit_cooldown("primary", &stale),
            Duration::from_secs(30)
        );

        // Retry-After keeps its own, shorter cap.
        let retry_after = anyhow::Error::msg("429 Too Many Requests, Retry-After: 600");
        assert_eq!(
            model_provider.set_rate_limit_cooldown("primary", &retry_after),
            Duration::from_secs(60)
        );
    }

    /// Two calls through a primary that keeps refusing with `error` and a
    /// working fallback; returns how often the primary was tried.
    async fn primary_calls_over_two_turns(error: &'static str) -> (usize, bool) {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error,
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "from fallback",
                        error: "fallback down",
                    }),
                ),
            ],
            2,
            1,
        );
        for _ in 0..2 {
            let reply = model_provider
                .simple_chat("hello", "test", Some(0.0))
                .await
                .unwrap();
            assert_eq!(reply, "from fallback");
        }
        (
            primary_calls.load(Ordering::SeqCst),
            model_provider.provider_cooldown_active("primary"),
        )
    }

    #[tokio::test]
    async fn an_exhausted_seat_is_skipped_until_its_stated_reset() {
        // Retryable classification (the type string alone): the cooldown now
        // lasts until the stated reset instead of ten seconds, so the second
        // turn goes straight to the fallback.
        let (calls, cooling) = primary_calls_over_two_turns(CODEX_USAGE_LIMIT_429).await;
        assert_eq!(
            calls, 1,
            "the second turn must not re-try the exhausted seat"
        );
        assert!(cooling);
    }

    #[tokio::test]
    async fn a_business_quota_refusal_with_a_stated_reset_is_skipped_until_then() {
        // Non-retryable classification (business-quota wording): it already
        // moved on at once; with a stated reset it now also stays out.
        let (calls, cooling) = primary_calls_over_two_turns(
            "API error (429 Too Many Requests): {\"error\":{\"type\":\"insufficient_quota\",\"resets_in_seconds\":600}}",
        )
        .await;
        assert_eq!(calls, 1);
        assert!(cooling);
    }

    #[tokio::test]
    async fn a_business_quota_refusal_without_a_reset_is_still_tried_each_turn() {
        // Unchanged: no stated reset, no cooldown; one attempt per turn.
        let (calls, cooling) = primary_calls_over_two_turns(
            "API error (429 Too Many Requests): {\"error\":{\"type\":\"insufficient_quota\"}}",
        )
        .await;
        assert_eq!(calls, 2);
        assert!(!cooling);
    }

    #[tokio::test]
    async fn retryable_rate_limit_cools_down_provider_and_uses_fallback() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "HTTP 429 Too Many Requests, Retry-After: 30",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "from fallback",
                        error: "fallback down",
                    }),
                ),
            ],
            5,
            1,
        );

        let result = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .unwrap();

        assert_eq!(result, "from fallback");
        assert_eq!(
            primary_calls.load(Ordering::SeqCst),
            1,
            "retryable 429 should not spend every retry on the cooled-down provider"
        );
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert!(
            model_provider.provider_cooldown_active("primary"),
            "primary provider should remain cooled down after Retry-After"
        );
    }

    #[tokio::test]
    async fn cooldown_skip_uses_safe_terminal_summary() {
        let skipped_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "provider-alias-should-not-escape",
                    "primary-cooldown-key",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&skipped_calls),
                        fail_until_attempt: 0,
                        response: "should be skipped",
                        error: "unreachable",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback-alias-should-not-escape",
                    "fallback-cooldown-key",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: usize::MAX,
                        response: "unreachable",
                        error: "fallback provider response marker",
                    }),
                ),
            ],
            0,
            1,
        );
        let cooldown_error = anyhow::Error::msg("429 Too Many Requests, Retry-After: 30");
        model_provider.set_rate_limit_cooldown("primary-cooldown-key", &cooldown_error);

        let error = model_provider
            .simple_chat("hello", "model-id-should-not-escape", Some(0.0))
            .await
            .expect_err("the non-cooled fallback should fail");
        let message = error.to_string();

        assert_eq!(skipped_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert!(message.contains("event 1 (retry 0/1): rate_limit_cooldown"));
        assert!(message.contains("kind=rate_limited"));
        assert!(message.contains("phase=cooldown"));
        assert!(message.contains("event 2 (retry 1/1): retryable"));
        assert!(!message.contains("provider-alias-should-not-escape"));
        assert!(!message.contains("fallback-alias-should-not-escape"));
        assert!(!message.contains("model-id-should-not-escape"));
        assert!(!message.contains("fallback provider response marker"));
    }

    #[tokio::test]
    async fn cooldown_skipped_candidate_creates_no_canonical_attempt() {
        let skipped_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "skipped-display",
                    "primary-cooldown-key",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&skipped_calls),
                        fail_until_attempt: 0,
                        response: "never",
                        error: "unused",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "physical-fallback",
                    "fallback-cooldown-key",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "expected fallback failure",
                    }),
                ),
            ],
            0,
            1,
        );
        provider.set_rate_limit_cooldown(
            "primary-cooldown-key",
            &anyhow::Error::msg("429 Too Many Requests, Retry-After: 30"),
        );
        let messages = vec![ChatMessage::user("hello")];
        let outcome = ProviderDispatch::from_ref(&provider)
            .chat_accounted_outcome(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "served-model",
                None,
            )
            .await;

        assert!(outcome.result.is_err());
        assert_eq!(skipped_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.accounting.attempts().len(), 1);
        assert_eq!(
            outcome.accounting.attempts()[0].provider_ref(),
            "fallback-cooldown-key"
        );
    }

    #[tokio::test]
    async fn retryable_rate_limit_cools_down_shared_provider_identity() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let shared_model_fallback_calls = Arc::new(AtomicUsize::new(0));
        let downstream_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "openai.work",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "HTTP 429 Too Many Requests, Retry-After: 30",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "primary",
                    "openai.work",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&shared_model_fallback_calls),
                        fail_until_attempt: 0,
                        response: "should be skipped",
                        error: "shared down",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "downstream",
                    "anthropic.work",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&downstream_calls),
                        fail_until_attempt: 0,
                        response: "downstream fallback",
                        error: "downstream down",
                    }),
                ),
            ],
            5,
            1,
        );

        let result = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .unwrap();

        assert_eq!(result, "downstream fallback");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            shared_model_fallback_calls.load(Ordering::SeqCst),
            0,
            "entries sharing a cooldown key should be skipped as one provider"
        );
        assert_eq!(downstream_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retryable_rate_limit_cools_down_provider_for_history_chat() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "HTTP 429 Too Many Requests, Retry-After: 30",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "history fallback",
                        error: "fallback down",
                    }),
                ),
            ],
            5,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let result = model_provider
            .chat_with_history(&messages, "test", Some(0.0))
            .await
            .unwrap();

        assert_eq!(result, "history fallback");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    struct RateLimitRetryMock {
        calls: Arc<AtomicUsize>,
        fail_until_attempt: usize,
        response: &'static str,
        error: &'static str,
    }

    impl RateLimitRetryMock {
        fn next_outcome(&self) -> anyhow::Result<String> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= self.fail_until_attempt {
                anyhow::bail!(self.error);
            }
            Ok(self.response.to_string())
        }
    }

    #[async_trait]
    impl ModelProvider for RateLimitRetryMock {
        fn has_stable_request_identity(&self, _model: &str) -> bool {
            true
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.next_outcome()
        }

        async fn chat_with_history(
            &self,
            _messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.next_outcome()
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.next_outcome().map(|text| ChatResponse {
                text: Some(text),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.next_outcome().map(|text| ChatResponse {
                text: Some(text),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for RateLimitRetryMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "RateLimitRetryMock"
        }
    }

    #[tokio::test]
    async fn last_remaining_provider_retries_rate_limit_across_all_chat_paths() {
        for path in [
            "chat",
            "chat_with_system",
            "chat_with_history",
            "chat_with_tools",
        ] {
            let primary_calls = Arc::new(AtomicUsize::new(0));
            let fallback_calls = Arc::new(AtomicUsize::new(0));
            let model_provider = ReliableModelProvider::new_with_entries(
                "test",
                vec![
                    ReliableModelProviderEntry::new(
                        "primary",
                        "primary-key",
                        Box::new(RateLimitRetryMock {
                            calls: Arc::clone(&primary_calls),
                            fail_until_attempt: usize::MAX,
                            response: "unreachable",
                            error: "HTTP 429 Too Many Requests",
                        }),
                    ),
                    ReliableModelProviderEntry::new(
                        "fallback",
                        "fallback-key",
                        Box::new(RateLimitRetryMock {
                            calls: Arc::clone(&fallback_calls),
                            fail_until_attempt: 1,
                            response: "recovered",
                            error: "HTTP 429 Too Many Requests",
                        }),
                    ),
                ],
                2,
                1,
            );
            model_provider.set_rate_limit_cooldown(
                "primary-key",
                &anyhow::Error::msg("HTTP 429 Too Many Requests, Retry-After: 30"),
            );
            let messages = vec![ChatMessage::user("hello")];

            let text = match path {
                "chat" => model_provider
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "model",
                        Some(0.0),
                    )
                    .await
                    .expect("chat should retry 429 on last remaining provider")
                    .text
                    .unwrap_or_default(),
                "chat_with_system" => model_provider
                    .chat_with_system(None, "hello", "model", Some(0.0))
                    .await
                    .expect("chat_with_system should retry 429 on last remaining provider"),
                "chat_with_history" => model_provider
                    .chat_with_history(&messages, "model", Some(0.0))
                    .await
                    .expect("chat_with_history should retry 429 on last remaining provider"),
                "chat_with_tools" => model_provider
                    .chat_with_tools(&messages, &[], "model", Some(0.0))
                    .await
                    .expect("chat_with_tools should retry 429 on last remaining provider")
                    .text
                    .unwrap_or_default(),
                _ => unreachable!(),
            };

            assert_eq!(text, "recovered", "{path} should recover after retry");
            assert_eq!(
                primary_calls.load(Ordering::SeqCst),
                0,
                "{path} should skip cooled-down primary"
            );
            assert_eq!(
                fallback_calls.load(Ordering::SeqCst),
                2,
                "{path} should retry 429 on the last remaining provider"
            );
            assert!(
                !model_provider.provider_cooldown_active("fallback-key"),
                "{path} must not cool down the last remaining provider on retryable 429"
            );
        }
    }

    #[tokio::test]
    async fn last_remaining_provider_with_stated_reset_is_not_retried_across_all_chat_paths() {
        async fn call(provider: &ReliableModelProvider, path: &str) -> anyhow::Result<()> {
            let messages = vec![ChatMessage::user("hello")];
            match path {
                "chat" => provider
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "model",
                        Some(0.0),
                    )
                    .await
                    .map(drop),
                "chat_with_system" => provider
                    .chat_with_system(None, "hello", "model", Some(0.0))
                    .await
                    .map(drop),
                "chat_with_history" => provider
                    .chat_with_history(&messages, "model", Some(0.0))
                    .await
                    .map(drop),
                "chat_with_tools" => provider
                    .chat_with_tools(&messages, &[], "model", Some(0.0))
                    .await
                    .map(drop),
                _ => unreachable!(),
            }
        }

        for path in [
            "chat",
            "chat_with_system",
            "chat_with_history",
            "chat_with_tools",
        ] {
            let primary_calls = Arc::new(AtomicUsize::new(0));
            let fallback_calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new_with_entries(
                "test",
                vec![
                    ReliableModelProviderEntry::new(
                        "primary",
                        "primary-key",
                        Box::new(RateLimitRetryMock {
                            calls: Arc::clone(&primary_calls),
                            fail_until_attempt: 0,
                            response: "skipped",
                            error: "unused",
                        }),
                    ),
                    ReliableModelProviderEntry::new(
                        "fallback",
                        "fallback-key",
                        Box::new(RateLimitRetryMock {
                            calls: Arc::clone(&fallback_calls),
                            fail_until_attempt: usize::MAX,
                            response: "unreachable",
                            error: CODEX_USAGE_LIMIT_429,
                        }),
                    ),
                ],
                2,
                1,
            );
            provider.set_rate_limit_cooldown(
                "primary-key",
                &anyhow::Error::msg("HTTP 429 Too Many Requests, Retry-After: 30"),
            );

            for turn in 1..=2 {
                assert!(call(&provider, path).await.is_err(), "{path} turn {turn}");
                assert_eq!(
                    fallback_calls.load(Ordering::SeqCst),
                    1,
                    "{path} turn {turn} must not re-try the exhausted last candidate"
                );
            }
            assert_eq!(primary_calls.load(Ordering::SeqCst), 0, "{path}");
            assert!(provider.provider_cooldown_active("fallback-key"), "{path}");
        }
    }

    #[tokio::test]
    async fn sole_provider_with_stated_reset_is_tried_once_per_turn() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(RateLimitRetryMock {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: usize::MAX,
                    response: "unreachable",
                    error: CODEX_USAGE_LIMIT_429,
                }),
            )],
            2,
            1,
        );

        // No retries within a turn, but a sole provider is never skipped for
        // its cooldown, so each new turn still probes it once.
        for turn in 1..=2 {
            assert!(
                provider
                    .simple_chat("hello", "model", Some(0.0))
                    .await
                    .is_err()
            );
            assert_eq!(calls.load(Ordering::SeqCst), turn);
        }
    }

    #[tokio::test]
    async fn shared_cooldown_key_only_retries_rate_limit_instead_of_breaking() {
        let first_calls = Arc::new(AtomicUsize::new(0));
        let second_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary-a",
                    "shared-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&first_calls),
                        fail_until_attempt: 1,
                        response: "recovered-a",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "primary-b",
                    "shared-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&second_calls),
                        fail_until_attempt: usize::MAX,
                        response: "unreachable",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
            ],
            2,
            1,
        );

        let text = model_provider
            .chat_with_history(&[ChatMessage::user("hello")], "model", Some(0.0))
            .await
            .expect("shared cooldown key with no distinct fallback should retry");
        assert_eq!(text, "recovered-a");
        assert_eq!(first_calls.load(Ordering::SeqCst), 2);
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);
        assert!(!model_provider.provider_cooldown_active("shared-key"));
    }

    #[tokio::test]
    async fn primary_retries_rate_limit_when_fallback_already_cooled_down() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: 1,
                        response: "recovered-primary",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: usize::MAX,
                        response: "unreachable",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
            ],
            2,
            1,
        );
        model_provider.set_rate_limit_cooldown(
            "fallback-key",
            &anyhow::Error::msg("HTTP 429 Too Many Requests, Retry-After: 30"),
        );

        let text = model_provider
            .chat_with_system(None, "hello", "model", Some(0.0))
            .await
            .expect("primary should retry 429 when fallback is already cooled down");
        assert_eq!(text, "recovered-primary");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
        assert!(!model_provider.provider_cooldown_active("primary-key"));
    }

    #[tokio::test]
    async fn multi_model_wrap_around_fails_over_to_earlier_provider_and_retries_last() {
        struct ModelAwareRateLimitMock {
            calls: Arc<AtomicUsize>,
            outcome: fn(&str, usize) -> anyhow::Result<String>,
        }
        #[async_trait]
        impl ModelProvider for ModelAwareRateLimitMock {
            fn has_stable_request_identity(&self, _model: &str) -> bool {
                true
            }
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
                (self.outcome)(model, attempt)
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for ModelAwareRateLimitMock {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "ModelAwareRateLimitMock"
            }
        }

        // Case 1: primary fails non-retryable 400 on model-a (not cooled down,
        // not terminal); fallback hits 429 on model-a and wraps around to
        // primary on model-b because later_model_slot is true.
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(ModelAwareRateLimitMock {
                        calls: Arc::clone(&primary_calls),
                        outcome: |model, _| {
                            if model == "model-b" {
                                Ok("from-primary-model-b".to_string())
                            } else {
                                anyhow::bail!("HTTP 400 Bad Request: unsupported model")
                            }
                        },
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(ModelAwareRateLimitMock {
                        calls: Arc::clone(&fallback_calls),
                        outcome: |_, _| anyhow::bail!("HTTP 429 Too Many Requests"),
                    }),
                ),
            ],
            2,
            1,
        )
        .with_model_fallbacks(HashMap::from([(
            "model-a".to_string(),
            vec!["model-b".to_string()],
        )]));

        let reply = provider
            .chat_with_system(None, "hello", "model-a", Some(0.0))
            .await
            .expect("fallback should wrap around to primary on model-b");
        assert_eq!(reply, "from-primary-model-b");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert!(provider.provider_cooldown_active("fallback-key"));

        // Case 2: primary is cooled down on model-a; fallback hits 429 once on
        // model-a and must retry in place without cooling down even though
        // later_model_slot is true.
        let primary_calls_2 = Arc::new(AtomicUsize::new(0));
        let fallback_calls_2 = Arc::new(AtomicUsize::new(0));
        let provider_2 = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&primary_calls_2),
                        fail_until_attempt: usize::MAX,
                        response: "unreachable",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&fallback_calls_2),
                        fail_until_attempt: 1,
                        response: "recovered-fallback",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
            ],
            2,
            1,
        )
        .with_model_fallbacks(HashMap::from([(
            "model-a".to_string(),
            vec!["model-b".to_string()],
        )]));
        let reply_2 = provider_2
            .chat_with_system(None, "hello", "model-a", Some(0.0))
            .await
            .expect("fallback should retry when primary was cooled down");
        assert_eq!(reply_2, "recovered-fallback");
        assert_eq!(primary_calls_2.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls_2.load(Ordering::SeqCst), 2);
        assert!(provider_2.provider_cooldown_active("primary-key"));
        assert!(!provider_2.provider_cooldown_active("fallback-key"));
    }

    #[tokio::test]
    async fn last_provider_retries_when_earlier_provider_is_terminal() {
        struct TerminalMock {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl ModelProvider for TerminalMock {
            fn has_stable_request_identity(&self, _model: &str) -> bool {
                true
            }
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(anyhow::Error::new(
                    crate::traits::NonRetryableProviderError::new("HTTP 401 Unauthorized"),
                ))
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for TerminalMock {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "TerminalMock"
            }
        }

        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(TerminalMock {
                        calls: Arc::clone(&primary_calls),
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 1,
                        response: "recovered-fallback",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
            ],
            2,
            1,
        )
        .with_model_fallbacks(HashMap::from([(
            "model-a".to_string(),
            vec!["model-b".to_string()],
        )]));

        let reply = provider
            .chat_with_system(None, "hello", "model-a", Some(0.0))
            .await
            .expect("fallback should retry when primary is terminal");
        assert_eq!(reply, "recovered-fallback");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);
        assert!(!provider.provider_cooldown_active("fallback-key"));
    }

    #[tokio::test]
    async fn primary_retries_when_fallback_is_disallowed_for_turn() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: 1,
                        response: "recovered-primary",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "disallowed-fallback",
                        error: "boom",
                    }),
                ),
            ],
            2,
            1,
        );
        let allowed = Arc::new(HashSet::from(["primary".to_string()]));
        let reply = scope_provider_attempt_allowlist(Some(allowed), async {
            provider
                .chat_with_system(None, "hello", "model", Some(0.0))
                .await
        })
        .await
        .expect("primary should retry when fallback is excluded by turn allowlist");
        assert_eq!(reply, "recovered-primary");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
        assert!(!provider.provider_cooldown_active("primary-key"));
    }

    #[tokio::test]
    async fn exhausting_retries_on_last_provider_returns_error_without_cooldown() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "unreachable",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: usize::MAX,
                        response: "unreachable",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
            ],
            2,
            1,
        );
        provider.set_rate_limit_cooldown(
            "fallback-key",
            &anyhow::Error::msg("HTTP 429 Too Many Requests, Retry-After: 30"),
        );

        let err = provider
            .chat_with_system(None, "hello", "model", Some(0.0))
            .await
            .expect_err("exhausted retries should return an error");
        assert!(
            err.to_string()
                .contains("All model providers/models failed"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("rate_limit"),
            "unexpected error: {err}"
        );
        assert_eq!(primary_calls.load(Ordering::SeqCst), 3);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
        assert!(!provider.provider_cooldown_active("primary-key"));
    }

    #[tokio::test]
    async fn expired_cooldown_on_fallback_is_evicted_and_allows_failover() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "unreachable",
                        error: "HTTP 429 Too Many Requests",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(RateLimitRetryMock {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "fallback-ok",
                        error: "boom",
                    }),
                ),
            ],
            2,
            1,
        );
        // Seed an already-expired cooldown on the fallback entry directly so
        // cool_down_if_fallback_remains must evict it when evaluating primary.
        provider.rate_limit_cooldowns.lock().unwrap().insert(
            "fallback-key".to_string(),
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );

        let cooled_down = provider.cool_down_if_fallback_remains(
            false,
            0,
            &provider.model_providers[0],
            "model",
            &anyhow::Error::msg("HTTP 429 Too Many Requests, Retry-After: 30"),
            &HashSet::new(),
        );
        assert!(
            cooled_down,
            "expired fallback must still be treated as reachable"
        );
        {
            let cooldowns = provider.rate_limit_cooldowns.lock().unwrap();
            assert!(
                !cooldowns.contains_key("fallback-key"),
                "expired fallback cooldown should be lazily evicted"
            );
            assert!(
                cooldowns.contains_key("primary-key"),
                "primary should be cooled down once fallback is reachable"
            );
        }

        // End-to-end: with primary now cooled down, the chat call skips straight
        // to fallback and succeeds.
        let reply = provider
            .chat_with_system(None, "hello", "model", Some(0.0))
            .await
            .expect("fallback should handle the call after eviction");
        assert_eq!(reply, "fallback-ok");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn concurrent_rate_limits_keep_at_least_one_provider_uncooled() {
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary-key",
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "primary",
                        error: "unused",
                    }),
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "fallback-key",
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "fallback",
                        error: "unused",
                    }),
                ),
            ],
            2,
            1,
        );
        let err = anyhow::Error::msg("HTTP 429 Too Many Requests, Retry-After: 30");
        let terminal = HashSet::new();
        let barrier = std::sync::Barrier::new(2);

        for _ in 0..64 {
            provider.rate_limit_cooldowns.lock().unwrap().clear();
            let (first, second) = std::thread::scope(|s| {
                let a = s.spawn(|| {
                    barrier.wait();
                    provider.cool_down_if_fallback_remains(
                        true,
                        0,
                        &provider.model_providers[0],
                        "model",
                        &err,
                        &terminal,
                    )
                });
                let b = s.spawn(|| {
                    barrier.wait();
                    provider.cool_down_if_fallback_remains(
                        true,
                        1,
                        &provider.model_providers[1],
                        "model",
                        &err,
                        &terminal,
                    )
                });
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_ne!(
                first, second,
                "exactly one concurrent caller may cool down the last two providers"
            );
            let cooldowns = provider.rate_limit_cooldowns.lock().unwrap();
            assert_eq!(
                cooldowns.len(),
                1,
                "exactly one provider must remain uncooled"
            );
        }
    }

    // Arc<ModelAwareMock> ModelProvider impl provided by blanket impl in zeroclaw-types.

    /// Mock model_provider that implements `chat()` with native tool support.
    struct NativeToolMock {
        calls: Arc<AtomicUsize>,
        fail_until_attempt: usize,
        response_text: &'static str,
        tool_calls: Vec<super::super::traits::ToolCall>,
        error: &'static str,
    }

    #[async_trait]
    impl ModelProvider for NativeToolMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(self.response_text.to_string())
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= self.fail_until_attempt {
                anyhow::bail!(self.error);
            }
            Ok(ChatResponse {
                text: Some(self.response_text.to_string()),
                tool_calls: self.tool_calls.clone(),
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for NativeToolMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "NativeToolMock"
        }
    }

    #[tokio::test]
    async fn chat_delegates_to_inner_provider() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tool_call = super::super::traits::ToolCall {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            arguments: r#"{"command":"date"}"#.to_string(),
            extra_content: None,
        };
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(NativeToolMock {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 0,
                    response_text: "ok",
                    tool_calls: vec![tool_call.clone()],
                    error: "boom",
                }) as Box<dyn ModelProvider>,
            )],
            2,
            1,
        );

        let messages = vec![ChatMessage::user("what time is it?")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "test-model", Some(0.0))
            .await
            .unwrap();

        assert_eq!(result.text.as_deref(), Some("ok"));
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "shell");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn chat_retries_and_recovers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tool_call = super::super::traits::ToolCall {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            arguments: r#"{"command":"date"}"#.to_string(),
            extra_content: None,
        };
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(NativeToolMock {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 2,
                    response_text: "recovered",
                    tool_calls: vec![tool_call],
                    error: "temporary failure",
                }) as Box<dyn ModelProvider>,
            )],
            3,
            1,
        );

        let messages = vec![ChatMessage::user("test")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "test-model", Some(0.0))
            .await
            .unwrap();

        assert_eq!(result.text.as_deref(), Some("recovered"));
        assert!(
            calls.load(Ordering::SeqCst) > 1,
            "should have retried at least once"
        );
    }

    #[tokio::test]
    async fn chat_preserves_native_tools_support() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(NativeToolMock {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 0,
                    response_text: "ok",
                    tool_calls: vec![],
                    error: "boom",
                }) as Box<dyn ModelProvider>,
            )],
            2,
            1,
        );

        assert!(
            model_provider.supports_native_tools(),
            "ReliableModelProvider must propagate supports_native_tools from inner model_provider"
        );
    }

    #[test]
    fn mixed_chain_disables_native_tools_before_dispatch() {
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "native-primary".into(),
                    Box::new(NativeToolMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response_text: "unused",
                        tool_calls: vec![],
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "text-fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "unused",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );

        assert!(
            !provider.supports_native_tools(),
            "a text-only fallback must select prompt-guided tools before dispatch"
        );
        assert!(
            !provider.capabilities().native_tool_calling,
            "Reliable capabilities must not advertise native tools that a fallback cannot accept"
        );
        assert!(
            !provider
                .capabilities_for_model("any-model")
                .native_tool_calling,
            "model-specific Reliable capabilities must not advertise native tools that a fallback cannot accept"
        );
        assert!(
            provider.has_mixed_native_tool_support_for_model("any-model"),
            "the strict-mode preflight must distinguish a mixed chain from a homogeneous text-only chain"
        );
    }

    // ── Parity tests for chat() ────────────────────────

    #[test]
    fn homogeneous_chains_do_not_report_mixed_native_tool_support() {
        let native_provider = ReliableModelProvider::new(
            "native",
            vec![
                (
                    "native-primary".into(),
                    Box::new(NativeToolMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response_text: "unused",
                        tool_calls: vec![],
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "native-fallback".into(),
                    Box::new(NativeToolMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response_text: "unused",
                        tool_calls: vec![],
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let text_provider = ReliableModelProvider::new(
            "text",
            vec![
                (
                    "text-primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "unused",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "text-fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: 0,
                        response: "unused",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );

        assert!(native_provider.supports_native_tools());
        assert!(
            !native_provider.has_mixed_native_tool_support_for_model("any-model"),
            "an all-native chain is homogeneous"
        );
        assert!(!text_provider.supports_native_tools());
        assert!(
            !text_provider.has_mixed_native_tool_support_for_model("any-model"),
            "an all-text chain is homogeneous and remains valid in strict mode"
        );
    }

    #[tokio::test]
    async fn chat_returns_aggregated_error_when_all_providers_fail() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "p1".into(),
                    Box::new(NativeToolMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response_text: "never",
                        tool_calls: vec![],
                        error: "p1 chat error",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "p2".into(),
                    Box::new(NativeToolMock {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response_text: "never",
                        tool_calls: vec![],
                        error: "p2 chat error",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let err = model_provider
            .chat(request, "test", Some(0.0))
            .await
            .expect_err("all model_providers should fail");
        let msg = err.to_string();
        assert!(msg.contains("All model providers/models failed after 2 failure event(s)"));
        assert!(msg.contains("event 1 (retry 1/1): retryable"));
        assert!(msg.contains("event 2 (retry 1/1): retryable"));
        assert!(!msg.contains("p1 chat error"));
        assert!(!msg.contains("p2 chat error"));
        assert!(msg.contains("retryable"));
    }

    /// Mock that records model names and can fail specific models,
    /// implementing `chat()` for native tool calling parity tests.
    struct NativeModelAwareMock {
        calls: Arc<AtomicUsize>,
        models_seen: parking_lot::Mutex<Vec<String>>,
        fail_models: Vec<&'static str>,
        response_text: &'static str,
    }

    #[async_trait]
    impl ModelProvider for NativeModelAwareMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(self.response_text.to_string())
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.models_seen.lock().push(model.to_string());
            if self.fail_models.contains(&model) {
                anyhow::bail!("500 model {} unavailable", model);
            }
            Ok(ChatResponse {
                text: Some(self.response_text.to_string()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for NativeModelAwareMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "NativeModelAwareMock"
        }
    }

    // Arc<NativeModelAwareMock> ModelProvider impl provided by blanket impl in zeroclaw-types.

    #[tokio::test]
    async fn chat_tries_model_failover_on_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = Arc::new(NativeModelAwareMock {
            calls: Arc::clone(&calls),
            models_seen: parking_lot::Mutex::new(Vec::new()),
            fail_models: vec!["claude-opus"],
            response_text: "ok from sonnet",
        });

        let mut fallbacks = HashMap::new();
        fallbacks.insert("claude-opus".to_string(), vec!["claude-sonnet".to_string()]);

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "anthropic".into(),
                Box::new(mock.clone()) as Box<dyn ModelProvider>,
            )],
            0, // no retries — force immediate model failover
            1,
        )
        .with_model_fallbacks(fallbacks);

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "claude-opus", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result.text.as_deref(), Some("ok from sonnet"));

        let seen = mock.models_seen.lock();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], "claude-opus");
        assert_eq!(seen[1], "claude-sonnet");
    }

    #[tokio::test]
    async fn chat_skips_non_retryable_errors() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(NativeToolMock {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response_text: "never",
                        tool_calls: vec![],
                        error: "401 Unauthorized",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(NativeToolMock {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response_text: "from fallback",
                        tool_calls: vec![],
                        error: "fallback err",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            3,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let result = model_provider
            .chat(request, "test", Some(0.0))
            .await
            .unwrap();
        assert_eq!(result.text.as_deref(), Some("from fallback"));
        // Primary should have been called only once (no retries)
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn terminal_provider_failure_names_the_final_fallback_candidate() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "401 Unauthorized",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "401 Unauthorized",
                    }),
                ),
            ],
            0,
            1,
        );

        let error = model_provider
            .simple_chat("hello", "test", Some(0.0))
            .await
            .expect_err("all configured candidates should fail");
        let failure = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
            .expect("terminal provider failure must retain its typed cause");

        assert_eq!(failure.provider(), Some("fallback"));
        assert_eq!(
            failure.kind(),
            ReliableProviderTerminalFailureKind::Authentication
        );
    }

    // ── Context window truncation tests ─────────────────────────

    #[test]
    fn context_window_error_is_not_non_retryable() {
        // Context window errors should be recoverable via truncation
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "exceeds the context window"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "maximum context length exceeded"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "too many tokens in the request"
        )));
        assert!(!is_non_retryable(&anyhow::Error::msg(
            "token limit exceeded"
        )));
    }

    #[test]
    fn is_context_window_exceeded_detects_llamacpp() {
        assert!(is_context_window_exceeded(&anyhow::Error::msg(
            "request (8968 tokens) exceeds the available context size (8448 tokens), try increasing it"
        )));
    }

    #[test]
    fn is_context_window_exceeded_detects_snake_case_error_code() {
        // The reply arrives nested under the fallback wrapper, so the detector
        // must look through the cause chain; a spaced-prose-only list misses it
        // and the turn fails instead of trimming the oldest turns and retrying.
        let err = anyhow::Error::msg(
            "Custom API error (400 Bad Request): {\"error\":{\"message\":\"context_length_exceeded: prompt is 32866 tokens, over the configured 32768-token prompt-plus-reply window.\",\"code\":\"context_length_exceeded\"}}",
        )
        .context("All model providers/models failed after 1 failure event(s)");

        assert!(!err.to_string().contains("context_length_exceeded"));
        assert!(is_context_window_exceeded(&err));
    }

    #[test]
    fn is_context_window_exceeded_detects_nested_provider_cause() {
        let err = anyhow::Error::msg("maximum context length exceeded")
            .context("provider request failed after retry recovery");

        assert!(!err.to_string().contains("maximum context length"));
        assert!(is_context_window_exceeded(&err));
    }

    #[test]
    fn is_context_window_exceeded_respects_typed_stream_classification() {
        let source = || {
            Box::new(crate::traits::NonRetryableProviderError::new(
                "permanent refusal, not context_length_exceeded",
            ))
        };
        let direct = anyhow::Error::new(StreamError::ModelProviderSource(source()));
        let retained = anyhow::Error::new(crate::traits::SharedProviderError::from_boxed(source()))
            .context("stream recovery exhausted");
        for err in [direct, retained] {
            assert!(!is_context_window_exceeded(&err));
            let explicit = tag(
                err,
                TurnStop::fatal(TurnStopCode::ContextOverflow, "typed overflow"),
            );
            assert!(is_context_window_exceeded(&explicit));
        }
    }

    #[test]
    fn truncate_for_context_drops_oldest_non_system() {
        let mut messages = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("msg1"),
            ChatMessage::assistant("resp1"),
            ChatMessage::user("msg2"),
            ChatMessage::assistant("resp2"),
            ChatMessage::user("msg3"),
        ];

        let dropped = truncate_for_context(&mut messages);

        // 5 non-system messages, drop oldest half = 2
        assert_eq!(dropped, 2);
        // System message preserved
        assert_eq!(messages[0].role, "system");
        // Remaining messages should be the newer ones
        assert_eq!(messages.len(), 4); // system + 3 remaining non-system
        // The last message should still be the most recent user message
        assert_eq!(messages.last().unwrap().content, "msg3");
    }

    #[test]
    fn truncate_for_context_preserves_system_and_last_message() {
        // Only one non-system message: nothing to drop
        let mut messages = vec![ChatMessage::system("sys"), ChatMessage::user("only")];
        let dropped = truncate_for_context(&mut messages);
        assert_eq!(dropped, 0);
        assert_eq!(messages.len(), 2);

        // No system message, only one user message
        let mut messages = vec![ChatMessage::user("only")];
        let dropped = truncate_for_context(&mut messages);
        assert_eq!(dropped, 0);
        assert_eq!(messages.len(), 1);
    }

    fn native_tool_call(ids: &[&str]) -> ChatMessage {
        let tool_calls = ids
            .iter()
            .map(|id| {
                serde_json::json!({
                    "id": id,
                    "name": "shell",
                    "arguments": "{}",
                })
            })
            .collect::<Vec<_>>();
        ChatMessage::assistant(
            serde_json::json!({
                "content": "",
                "tool_calls": tool_calls,
            })
            .to_string(),
        )
    }

    fn native_tool_result(id: &str) -> ChatMessage {
        ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": id,
                "content": format!("result for {id}"),
            })
            .to_string(),
        )
    }

    fn context_overflow_native_tool_history() -> Vec<ChatMessage> {
        vec![
            ChatMessage::system("sys"),
            ChatMessage::user("old request"),
            ChatMessage::assistant("old response"),
            ChatMessage::user("run both tools"),
            native_tool_call(&["call_1", "call_2"]),
            native_tool_result("call_1"),
            native_tool_result("call_2"),
            ChatMessage::assistant("tool summary"),
            ChatMessage::user("recent request"),
            ChatMessage::assistant("recent response"),
            ChatMessage::user("current question"),
        ]
    }

    #[test]
    fn truncate_for_context_drops_complete_parallel_native_tool_turn() {
        let mut messages = context_overflow_native_tool_history();

        let dropped = truncate_for_context(&mut messages);

        assert_eq!(dropped, 7);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].content, "recent request");
        assert_eq!(messages[2].content, "recent response");
        assert_eq!(messages[3].content, "current question");
        assert!(messages.iter().all(|message| message.role != "tool"));
    }

    #[test]
    fn truncate_for_context_retains_complete_latest_parallel_native_tool_turn() {
        let mut messages = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("old request"),
            ChatMessage::assistant("old response"),
            ChatMessage::user("run both tools"),
            native_tool_call(&["call_1", "call_2"]),
            native_tool_result("call_1"),
            native_tool_result("call_2"),
        ];

        let dropped = truncate_for_context(&mut messages);

        assert_eq!(dropped, 2);
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[1].content, "run both tools");
        assert_eq!(messages[2].role, "assistant");
        assert_eq!(messages[3].role, "tool");
        assert_eq!(messages[4].role, "tool");
    }

    #[test]
    fn truncate_for_context_does_not_split_only_native_tool_turn() {
        let mut messages = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("current request"),
            native_tool_call(&["call_1", "call_2"]),
            native_tool_result("call_1"),
            native_tool_result("call_2"),
        ];
        let original = messages.clone();

        let dropped = truncate_for_context(&mut messages);

        assert_eq!(dropped, 0);
        assert_eq!(
            serde_json::to_value(&messages).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }

    #[test]
    fn truncate_for_context_treats_tool_result_carriers_as_part_of_turn() {
        let mut messages = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("old request"),
            ChatMessage::assistant("old response"),
            ChatMessage::user("run a prompt tool"),
            ChatMessage::assistant("<tool_call>...</tool_call>"),
            ChatMessage::user("[Tool results]\n<tool_result>ok</tool_result>"),
            ChatMessage::assistant("tool summary"),
            ChatMessage::user("current question"),
        ];

        let dropped = truncate_for_context(&mut messages);

        assert_eq!(dropped, 6);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].content, "current question");
    }

    struct NativeContextOverflowMock {
        calls: Arc<AtomicUsize>,
        histories: Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>>,
    }

    #[async_trait]
    impl ModelProvider for NativeContextOverflowMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            self.histories.lock().push(request.messages.to_vec());
            if attempt == 1 {
                anyhow::bail!("maximum context length exceeded");
            }
            Ok(ChatResponse {
                text: Some("recovered".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for NativeContextOverflowMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "NativeContextOverflowMock"
        }
    }

    #[tokio::test]
    async fn chat_context_overflow_retry_sends_complete_native_tool_turns() {
        let calls = Arc::new(AtomicUsize::new(0));
        let histories = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mock = NativeContextOverflowMock {
            calls: Arc::clone(&calls),
            histories: Arc::clone(&histories),
        };
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![("local".into(), Box::new(mock) as Box<dyn ModelProvider>)],
            2,
            1,
        );
        let messages = context_overflow_native_tool_history();
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };

        let response = model_provider
            .chat(request, "local-model", Some(0.0))
            .await
            .unwrap();

        assert_eq!(response.text.as_deref(), Some("recovered"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let histories = histories.lock();
        assert_eq!(histories.len(), 2);
        assert_eq!(histories[1][1].content, "recent request");
        assert!(histories[1].iter().all(|message| message.role != "tool"));
    }

    /// Mock that fails with context error on first N calls, then succeeds.
    /// Tracks the number of messages received on each call.
    struct ContextOverflowMock {
        calls: Arc<AtomicUsize>,
        fail_until_attempt: usize,
        post_context_error: Option<&'static str>,
        message_counts: parking_lot::Mutex<Vec<usize>>,
    }

    impl ContextOverflowMock {
        fn record_attempt(&self, message_count: usize) -> anyhow::Result<()> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            self.message_counts.lock().push(message_count);
            if attempt <= self.fail_until_attempt {
                anyhow::bail!(
                    "request (8968 tokens) exceeds the available context size (8448 tokens), try increasing it"
                );
            }
            if let Some(error) = self.post_context_error {
                anyhow::bail!(error);
            }
            Ok(())
        }
    }

    #[async_trait]
    impl ModelProvider for ContextOverflowMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.record_attempt(0)?;
            Ok("recovered after truncation".to_string())
        }

        async fn chat_with_history(
            &self,
            messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.record_attempt(messages.len())?;
            Ok("recovered after truncation".to_string())
        }

        async fn chat_with_tools(
            &self,
            messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.record_attempt(messages.len())?;
            Ok(ChatResponse {
                text: Some("recovered after truncation".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.record_attempt(request.messages.len())?;
            Ok(ChatResponse {
                text: Some("recovered after truncation".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for ContextOverflowMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "ContextOverflowMock"
        }
    }

    enum NativeLimitFixtureReply {
        Limit,
        Completion(Option<&'static str>),
        Failure,
    }

    struct NativeLimitFixture {
        reply: NativeLimitFixtureReply,
        usage: TokenUsage,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for NativeLimitFixture {
        fn supports_streaming(&self) -> bool {
            matches!(self.reply, NativeLimitFixtureReply::Limit)
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            assert!(self.supports_streaming());
            let usage = self.usage.clone();
            let calls = Arc::clone(&self.calls);
            stream::once(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                crate::dispatch::accounting::NativeIncompleteObserver::current()
                    .expect("dispatched cap stream must have a physical attempt")
                    .record(Some(usage.clone()));
                Err(StreamError::AnthropicIncomplete(Box::new(
                    AnthropicIncompleteError::new(
                        zeroclaw_api::model_provider::AnthropicIncompleteReason::OutputLimit,
                        Some(usage),
                        true,
                        None,
                    ),
                )))
            })
            .boxed()
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(self.reply()?.text.unwrap_or_default())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.reply()
        }

        async fn chat_with_tools(
            &self,
            _messages: &[ChatMessage],
            _tools: &[serde_json::Value],
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.reply()
        }
    }

    impl NativeLimitFixture {
        fn reply(&self) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let text = match self.reply {
                NativeLimitFixtureReply::Limit => {
                    return Err(AnthropicIncompleteError::new(
                        zeroclaw_api::model_provider::AnthropicIncompleteReason::OutputLimit,
                        Some(self.usage.clone()),
                        true,
                        None,
                    )
                    .into());
                }
                NativeLimitFixtureReply::Completion(text) => text,
                NativeLimitFixtureReply::Failure => anyhow::bail!("HTTP 401 Unauthorized"),
            };
            Ok(ChatResponse {
                text: text.map(str::to_owned),
                usage: Some(self.usage.clone()),
                tool_calls: Vec::new(),
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for NativeLimitFixture {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "NativeLimitFixture"
        }
    }

    fn native_limit_fixture(
        reply: NativeLimitFixtureReply,
        [input, output, cache_read, cache_write]: [u64; 4],
        calls: &Arc<AtomicUsize>,
    ) -> Box<dyn ModelProvider> {
        Box::new(NativeLimitFixture {
            reply,
            usage: TokenUsage {
                input_tokens: Some(input),
                output_tokens: Some(output),
                cached_input_tokens: Some(cache_read),
                cache_creation_input_tokens: Some(cache_write),
                ..TokenUsage::default()
            },
            calls: Arc::clone(calls),
        })
    }

    #[tokio::test]
    async fn native_output_limit_witness_wins_over_ordinary_stream_failure_seed() {
        let caps = Arc::new(AtomicUsize::new(0));
        let skipped = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "anthropic.cap".into(),
                    native_limit_fixture(NativeLimitFixtureReply::Limit, [12, 3, 4, 2], &caps),
                ),
                (
                    "other.skipped".into(),
                    native_limit_fixture(NativeLimitFixtureReply::Failure, [0; 4], &skipped),
                ),
            ],
            2,
            1,
        );
        let messages = [ChatMessage::user("request")];
        let request = || ChatRequest {
            messages: &messages,
            tools: None,
            thinking: None,
            thinking_level: None,
        };
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(async {
                let dispatch = ProviderDispatch::from_ref(&provider);
                let mut stream =
                    dispatch.stream_chat(request(), "model", None, StreamOptions::new(true));
                let Some(Err(StreamError::AnthropicIncomplete(cap))) = stream.next().await else {
                    panic!("expected a native output limit");
                };
                assert!(scope.prepare_anthropic_incomplete_recovery(&cap));
                drop(stream);
                RELIABLE_CALL_ACCOUNTING.with(|accounting| {
                    let mut accounting = accounting.lock();
                    accounting.stream_recovery_non_retryable = true;
                    accounting.stream_failed_cooldown_key = Some("other.skipped".into());
                    accounting.stream_failed_candidate = Some("other.skipped".into());
                    accounting.stream_recovery_terminal_cause =
                        Some(crate::traits::SharedProviderError::new(anyhow::Error::msg(
                            "stale failure",
                        )));
                });
                dispatch.chat(request(), "model", None).await.unwrap_err()
            })
            .await;
        assert!(
            crate::anthropic_incomplete_from_error(&error).is_some(),
            "{error:#}"
        );
        let terminal = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
            .unwrap();
        assert_eq!(terminal.provider(), Some("anthropic.cap"));
        assert_eq!(caps.load(Ordering::SeqCst), 1);
        assert_eq!(skipped.load(Ordering::SeqCst), 0);
        assert_eq!(scope.take().attempts().len(), 1);
    }

    #[tokio::test]
    async fn native_output_limit_then_profile_rejection_does_not_replay_alias() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let caps = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "anthropic.cap",
                    "anthropic.cap",
                    native_limit_fixture(NativeLimitFixtureReply::Limit, [12, 3, 4, 2], &caps),
                ),
                credential_binding_entry(&auth, "sub_alias", "model"),
                credential_binding_entry(&auth, "sub_alias", "alternate-model"),
            ],
            2,
            1,
        );
        let messages = [ChatMessage::user("request")];
        let request = || ChatRequest {
            messages: &messages,
            tools: None,
            thinking: None,
            thinking_level: None,
        };
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(async {
                let dispatch = ProviderDispatch::from_ref(&provider);
                let mut stream =
                    dispatch.stream_chat(request(), "model", None, StreamOptions::new(true));
                let Some(Err(StreamError::AnthropicIncomplete(cap))) = stream.next().await else {
                    panic!("expected a native output limit");
                };
                assert!(scope.prepare_anthropic_incomplete_recovery(&cap));
                drop(stream);
                dispatch.chat(request(), "model", None).await.unwrap_err()
            })
            .await;
        assert!(has_typed_non_retryable_marker(&error), "{error:#}");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<crate::auth::ExactProfileRejection>())
        );
        assert!(crate::anthropic_incomplete_from_error(&error).is_none());
        let report = scope.take();
        let [cap, rejection] = report.attempts() else {
            panic!(
                "expected one cap and one pre-send rejection: {:?}",
                report.attempts()
            );
        };
        assert!(matches!(
            cap.outcome(),
            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                if usage.input_tokens == Some(12)
        ));
        assert!(matches!(
            rejection.outcome(),
            crate::dispatch::AttemptUsageOutcome::RejectedBeforeGeneration
        ));
        let [billable] = report.rejected_attempts() else {
            panic!("only the capped attempt should be billable: {report:?}");
        };
        assert_eq!(billable.provider_ref(), cap.provider_ref());
        assert_eq!(caps.load(Ordering::SeqCst), 1);
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    async fn run_native_limit_rejection_walk(
        provider: &ReliableModelProvider,
    ) -> (
        anyhow::Result<ChatResponse>,
        crate::dispatch::AccountedCallReport,
    ) {
        let messages = [ChatMessage::user("request")];
        let request = || ChatRequest {
            messages: &messages,
            tools: None,
            thinking: None,
            thinking_level: None,
        };
        let scope = crate::dispatch::AccountedChatScope::new();
        let result = scope
            .scope(async {
                let dispatch = ProviderDispatch::from_ref(provider);
                let mut stream =
                    dispatch.stream_chat(request(), "model", None, StreamOptions::new(true));
                let Some(Err(StreamError::AnthropicIncomplete(cap))) = stream.next().await else {
                    panic!("expected a native output limit");
                };
                assert!(scope.prepare_anthropic_incomplete_recovery(&cap));
                drop(stream);
                dispatch.chat(request(), "model", None).await
            })
            .await;
        if result.is_ok() {
            scope.mark_logical_success();
        }
        (result, scope.take())
    }

    fn assert_native_limit_rejection_accounting(report: &crate::dispatch::AccountedCallReport) {
        use crate::dispatch::AttemptUsageOutcome;

        let rejected_profiles: Vec<_> = report
            .attempts()
            .iter()
            .filter(|attempt| {
                matches!(
                    attempt.outcome(),
                    AttemptUsageOutcome::RejectedBeforeGeneration
                )
            })
            .map(|attempt| (attempt.provider_ref(), attempt.model()))
            .collect();
        assert_eq!(rejected_profiles, [("anthropic.sub_alias", "model")]);
        let [billable] = report.rejected_attempts() else {
            panic!("only the cap should be billable among rejected attempts: {report:?}");
        };
        assert_eq!(billable.provider_ref(), "anthropic.cap");
        assert!(report.attempts().iter().any(|attempt| matches!(
            attempt.outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                if attempt.provider_ref() == "anthropic.cap" && usage.input_tokens == Some(12)
        )));
    }

    fn native_limit_rejection_entry(caps: &Arc<AtomicUsize>) -> ReliableModelProviderEntry {
        ReliableModelProviderEntry::new(
            "anthropic.cap",
            "anthropic.cap",
            native_limit_fixture(NativeLimitFixtureReply::Limit, [12, 3, 4, 2], caps),
        )
    }

    fn nested_native_limit_rejection_ladder(
        auth: &crate::auth::AuthService,
        caps: &Arc<AtomicUsize>,
        healthy: Option<&Arc<AtomicUsize>>,
    ) -> ReliableModelProvider {
        let inner = ReliableModelProvider::new_with_entries(
            "inner",
            vec![
                native_limit_rejection_entry(caps),
                credential_binding_entry(auth, "sub_alias", "model"),
            ],
            2,
            1,
        );
        let mut entries = vec![
            ReliableModelProviderEntry::new("inner", "inner", Box::new(inner)),
            credential_binding_entry(auth, "sub_alias", "alternate-model"),
        ];
        if let Some(healthy) = healthy {
            entries.push(ReliableModelProviderEntry::new(
                "healthy",
                "healthy",
                native_limit_fixture(
                    NativeLimitFixtureReply::Completion(Some("ok")),
                    [7, 1, 0, 0],
                    healthy,
                ),
            ));
        }
        ReliableModelProvider::new_with_entries("outer", entries, 2, 1)
    }

    #[tokio::test]
    async fn native_output_limit_nested_rejection_excludes_parent_same_alias() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        for with_healthy in [true, false] {
            let caps = Arc::new(AtomicUsize::new(0));
            let healthy = Arc::new(AtomicUsize::new(0));
            let outer = nested_native_limit_rejection_ladder(
                &auth,
                &caps,
                with_healthy.then_some(&healthy),
            );
            let (result, report) = run_native_limit_rejection_walk(&outer).await;
            assert_native_limit_rejection_accounting(&report);
            if with_healthy {
                assert_eq!(result.unwrap().text.as_deref(), Some("ok"));
                assert_eq!(healthy.load(Ordering::SeqCst), 1);
            } else {
                let error = result.unwrap_err();
                assert!(has_typed_non_retryable_marker(&error), "{error:#}");
                assert!(
                    error
                        .chain()
                        .any(|cause| cause.is::<crate::auth::ExactProfileRejection>())
                );
                assert!(crate::anthropic_incomplete_from_error(&error).is_none());
                let terminal = error
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                    .unwrap();
                assert_eq!(terminal.provider(), Some("anthropic.sub_alias"));
            }
            assert_eq!(caps.load(Ordering::SeqCst), 1);
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn native_output_limit_rejection_exclusion_survives_later_untyped_failure() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let caps = Arc::new(AtomicUsize::new(0));
        let later_failure = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicUsize::new(0));
        let inner = ReliableModelProvider::new_with_entries(
            "inner",
            vec![
                native_limit_rejection_entry(&caps),
                credential_binding_entry(&auth, "sub_alias", "model"),
                ReliableModelProviderEntry::new(
                    "other.a",
                    "other",
                    native_limit_fixture(NativeLimitFixtureReply::Failure, [0; 4], &later_failure),
                ),
            ],
            2,
            1,
        );
        let outer = ReliableModelProvider::new_with_entries(
            "outer",
            vec![
                ReliableModelProviderEntry::new("inner", "inner", Box::new(inner)),
                credential_binding_entry(&auth, "sub_alias", "alternate-model"),
                ReliableModelProviderEntry::new(
                    "other.b",
                    "other",
                    native_limit_fixture(
                        NativeLimitFixtureReply::Completion(Some("ok")),
                        [7, 1, 0, 0],
                        &healthy,
                    ),
                ),
            ],
            2,
            1,
        );
        let (result, report) = run_native_limit_rejection_walk(&outer).await;
        assert_native_limit_rejection_accounting(&report);
        assert_eq!(result.unwrap().text.as_deref(), Some("ok"));
        assert_eq!(caps.load(Ordering::SeqCst), 1);
        assert_eq!(later_failure.load(Ordering::SeqCst), 1);
        assert_eq!(healthy.load(Ordering::SeqCst), 1);
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn native_output_limit_fresh_child_honors_parent_rejection() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let caps = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicUsize::new(0));
        let child = ReliableModelProvider::new_with_entries(
            "child",
            vec![
                credential_binding_entry(&auth, "sub_alias", "alternate-model"),
                ReliableModelProviderEntry::new(
                    "healthy",
                    "healthy",
                    native_limit_fixture(
                        NativeLimitFixtureReply::Completion(Some("ok")),
                        [7, 1, 0, 0],
                        &healthy,
                    ),
                ),
            ],
            2,
            1,
        );
        let outer = ReliableModelProvider::new_with_entries(
            "outer",
            vec![
                native_limit_rejection_entry(&caps),
                credential_binding_entry(&auth, "sub_alias", "model"),
                ReliableModelProviderEntry::new("child", "child", Box::new(child)),
            ],
            2,
            1,
        );
        let (result, report) = run_native_limit_rejection_walk(&outer).await;
        assert_native_limit_rejection_accounting(&report);
        assert_eq!(result.unwrap().text.as_deref(), Some("ok"));
        assert_eq!(caps.load(Ordering::SeqCst), 1);
        assert_eq!(healthy.load(Ordering::SeqCst), 1);
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn native_output_limit_rejection_exclusion_ends_with_call() {
        let proxy = CredentialProxy::start().await;
        let (_state, auth) = credential_binding_fixture("anthropic", "other_name");
        let caps = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicUsize::new(0));
        let outer = nested_native_limit_rejection_ladder(&auth, &caps, Some(&healthy));
        for call_count in 1..=2 {
            let (result, report) = run_native_limit_rejection_walk(&outer).await;
            assert_native_limit_rejection_accounting(&report);
            assert_eq!(result.unwrap().text.as_deref(), Some("ok"));
            assert!(!outer.provider_cooldown_active("anthropic.sub_alias"));
            assert_eq!(caps.load(Ordering::SeqCst), call_count);
            assert_eq!(healthy.load(Ordering::SeqCst), call_count);
        }
        assert_eq!(proxy.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn native_output_limit_delegated_no_replay_retains_typed_empty_cause() {
        let caps = Arc::new(AtomicUsize::new(0));
        let terminal_calls = Arc::new(AtomicUsize::new(0));
        let inner = ReliableModelProvider::new(
            "inner",
            vec![
                (
                    "anthropic.cap".into(),
                    native_limit_fixture(NativeLimitFixtureReply::Limit, [12, 3, 4, 2], &caps),
                ),
                (
                    "completed.empty".into(),
                    Box::new(FourCaseEmptyProvider {
                        calls: Arc::clone(&terminal_calls),
                        result: FourCaseEmpty::Typed,
                    }),
                ),
            ],
            2,
            1,
        );
        let outer =
            ReliableModelProvider::new("outer", vec![("inner".into(), Box::new(inner))], 2, 1);
        let messages = [ChatMessage::user("request")];
        let request = || ChatRequest {
            messages: &messages,
            tools: None,
            thinking: None,
            thinking_level: None,
        };
        let scope = crate::dispatch::AccountedChatScope::new();
        let error = scope
            .scope(async {
                let dispatch = ProviderDispatch::from_ref(&outer);
                let mut stream =
                    dispatch.stream_chat(request(), "model", None, StreamOptions::new(true));
                let Some(Err(StreamError::AnthropicIncomplete(cap))) = stream.next().await else {
                    panic!("expected a native output limit");
                };
                assert!(scope.prepare_anthropic_incomplete_recovery(&cap));
                drop(stream);
                dispatch.chat(request(), "model", None).await.unwrap_err()
            })
            .await;
        assert!(is_semantic_empty_completion_error(&error), "{error:#}");
        assert!(has_typed_non_retryable_marker(&error), "{error:#}");
        assert!(
            !error
                .chain()
                .any(|cause| cause.is::<ReliableSemanticEmptyCompletion>())
        );
        assert_eq!(caps.load(Ordering::SeqCst), 1);
        assert_eq!(terminal_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn native_output_limit_does_not_hide_a_later_context_failure() {
        let messages = [
            ChatMessage::system("system"),
            ChatMessage::user("old request"),
            ChatMessage::assistant("old response"),
            ChatMessage::user("new request"),
        ];
        for route in ["history", "tools", "structured"] {
            for budget in [0, 1] {
                let caps = Arc::new(AtomicUsize::new(0));
                let overflows = Arc::new(AtomicUsize::new(0));
                let provider = ReliableModelProvider::new(
                    "test",
                    vec![
                        (
                            "cap".into(),
                            native_limit_fixture(
                                NativeLimitFixtureReply::Limit,
                                [12, 3, 4, 2],
                                &caps,
                            ),
                        ),
                        (
                            "overflow".into(),
                            Box::new(ContextOverflowMock {
                                calls: Arc::clone(&overflows),
                                fail_until_attempt: 1,
                                post_context_error: None,
                                message_counts: parking_lot::Mutex::new(Vec::new()),
                            }),
                        ),
                    ],
                    budget,
                    1,
                );
                let result = match route {
                    "history" => provider.chat_with_history(&messages, "model", None).await,
                    "tools" => provider
                        .chat_with_tools(&messages, &[], "model", None)
                        .await
                        .map(|r| r.text.unwrap()),
                    _ => provider
                        .chat(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking: None,
                                thinking_level: None,
                            },
                            "model",
                            None,
                        )
                        .await
                        .map(|r| r.text.unwrap()),
                };
                assert_eq!(caps.load(Ordering::SeqCst), 1, "{route}");
                assert_eq!(
                    overflows.load(Ordering::SeqCst),
                    budget as usize + 1,
                    "{route}"
                );
                if budget == 0 {
                    let error = result.unwrap_err();
                    assert!(is_context_window_exceeded(&error), "{route}: {error:#}");
                    assert!(
                        crate::anthropic_incomplete_from_error(&error).is_none(),
                        "{route}: {error:#}"
                    );
                    assert_eq!(
                        crate::rejected_attempt_usage_from_error(&error)
                            .unwrap()
                            .input_tokens,
                        Some(12)
                    );
                } else {
                    assert_eq!(result.unwrap(), "recovered after truncation");
                }
            }
        }

        let caps = Arc::new(AtomicUsize::new(0));
        let sole = ReliableModelProvider::new(
            "test",
            vec![(
                "cap".into(),
                native_limit_fixture(NativeLimitFixtureReply::Limit, [12, 3, 4, 2], &caps),
            )],
            0,
            1,
        );
        let error = sole
            .chat_with_history(&messages, "model", None)
            .await
            .unwrap_err();
        assert!(crate::anthropic_incomplete_from_error(&error).is_some());
        assert_eq!(caps.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn native_output_limit_preserves_nested_usage_with_a_different_terminal_cause() {
        use NativeLimitFixtureReply::{Completion, Failure, Limit};

        let messages = [ChatMessage::user("request")];
        for tools in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let inner = ReliableModelProvider::new(
                "inner",
                vec![
                    (
                        "cap".into(),
                        native_limit_fixture(Limit, [10, 1, 3, 2], &calls),
                    ),
                    (
                        "failure".into(),
                        native_limit_fixture(Failure, [0; 4], &calls),
                    ),
                ],
                0,
                1,
            );
            let request = || ChatRequest {
                messages: &messages,
                tools: None,
                thinking: None,
                thinking_level: None,
            };
            let terminal = if tools {
                inner.chat_with_tools(&messages, &[], "model", None).await
            } else {
                inner.chat(request(), "model", None).await
            }
            .unwrap_err();
            assert!(
                terminal
                    .chain()
                    .any(|cause| cause.to_string().contains("HTTP 401"))
            );
            assert!(crate::anthropic_incomplete_from_error(&terminal).is_none());
            assert_eq!(
                crate::rejected_attempt_usage_from_error(&terminal)
                    .unwrap()
                    .input_tokens,
                Some(10)
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            let outer = ReliableModelProvider::new(
                "outer",
                vec![
                    ("nested".into(), Box::new(inner)),
                    (
                        "accepted".into(),
                        native_limit_fixture(Completion(Some("answer")), [5, 1, 1, 1], &calls),
                    ),
                ],
                0,
                1,
            );
            let response = if tools {
                outer.chat_with_tools(&messages, &[], "model", None).await
            } else {
                outer.chat(request(), "model", None).await
            }
            .unwrap();
            let usage = response.usage.unwrap();
            assert_eq!(
                [
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_input_tokens,
                    usage.cache_creation_input_tokens
                ],
                [Some(15), Some(2), Some(4), Some(3)]
            );
            assert_eq!(calls.load(Ordering::SeqCst), 5);

            let dispatch = ProviderDispatch::from_ref(&outer);
            let scope = crate::dispatch::AccountedChatScope::new();
            let accepted = scope
                .scope(async {
                    if tools {
                        dispatch
                            .chat_with_tools(&messages, &[], "model", None)
                            .await
                    } else {
                        dispatch.chat(request(), "model", None).await
                    }
                })
                .await
                .unwrap()
                .usage
                .unwrap();
            scope.mark_logical_success();
            let report = scope.take();
            assert_eq!(accepted.input_tokens, Some(5));
            assert_eq!(accepted.cache_creation_input_tokens, Some(1));
            assert!(
                matches!(report.attempts(),
                    [capped, failed, accepted] if capped.provider_ref() == "cap"
                        && matches!(capped.outcome(),
                            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                            if usage.input_tokens == Some(10) && usage.cache_creation_input_tokens == Some(2))
                        && matches!(failed.outcome(),
                            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: None })
                        && matches!(accepted.outcome(), crate::dispatch::AttemptUsageOutcome::Complete(_))
                ),
                "{report:?}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 8);
        }
    }

    #[tokio::test]
    async fn native_output_limit_preserves_nested_and_mixed_rejected_usage() {
        use NativeLimitFixtureReply::{Completion, Limit};
        let messages = [ChatMessage::user("request")];
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = ReliableModelProvider::new(
            "inner",
            vec![
                (
                    "first".into(),
                    native_limit_fixture(Limit, [10, 1, 3, 2], &calls),
                ),
                (
                    "second".into(),
                    native_limit_fixture(Limit, [20, 2, 4, 3], &calls),
                ),
            ],
            0,
            1,
        );
        let outer = ReliableModelProvider::new(
            "outer",
            vec![
                ("nested".into(), Box::new(inner)),
                (
                    "accepted".into(),
                    native_limit_fixture(Completion(Some("answer")), [5, 1, 1, 1], &calls),
                ),
            ],
            0,
            1,
        );
        let response = outer
            .chat_with_tools(&messages, &[], "model", None)
            .await
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("answer"));
        let usage = response.usage.unwrap();
        assert_eq!(
            [
                usage.input_tokens,
                usage.output_tokens,
                usage.cached_input_tokens,
                usage.cache_creation_input_tokens
            ],
            [Some(35), Some(4), Some(8), Some(6)]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        for (cap, cap_first) in [(true, true), (true, false), (false, false)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut entries = vec![
                (
                    "first".into(),
                    native_limit_fixture(
                        if cap { Limit } else { Completion(None) },
                        [10, 1, 3, 2],
                        &calls,
                    ),
                ),
                (
                    "second".into(),
                    native_limit_fixture(Completion(None), [20, 2, 4, 3], &calls),
                ),
            ];
            if !cap_first {
                entries.swap(0, 1);
            }
            entries.push((
                "accepted".into(),
                native_limit_fixture(Completion(Some("answer")), [5, 1, 1, 1], &calls),
            ));
            let provider = ReliableModelProvider::new("mixed", entries, 0, 1);
            let request = || ChatRequest {
                messages: &messages,
                tools: None,
                thinking: None,
                thinking_level: None,
            };
            let usage = provider
                .chat(request(), "model", None)
                .await
                .unwrap()
                .usage
                .unwrap();
            assert_eq!(
                [
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_input_tokens,
                    usage.cache_creation_input_tokens
                ],
                [Some(35), Some(4), Some(8), cap.then_some(6)]
            );
            assert_eq!(calls.load(Ordering::SeqCst), 3);

            let scoped = ProviderDispatch::from_ref(&provider)
                .chat_accounted(request(), "model", None)
                .await
                .unwrap();
            let accepted = scoped.response.usage.unwrap();
            assert_eq!(
                [
                    accepted.input_tokens,
                    accepted.output_tokens,
                    accepted.cached_input_tokens,
                    accepted.cache_creation_input_tokens
                ],
                [Some(5), Some(1), Some(1), Some(1)]
            );
            assert_eq!(calls.load(Ordering::SeqCst), 6);
        }
    }

    fn all_non_stream_context_overflow_provider(calls: Arc<AtomicUsize>) -> ReliableModelProvider {
        ReliableModelProvider::new(
            "test",
            vec![(
                "local".into(),
                Box::new(ContextOverflowMock {
                    calls,
                    fail_until_attempt: usize::MAX,
                    post_context_error: None,
                    message_counts: parking_lot::Mutex::new(Vec::new()),
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        )
    }

    fn assert_single_safe_context_failure(err: anyhow::Error, calls: &AtomicUsize) {
        let msg = err.to_string();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(msg.contains("after 1 failure event(s)"), "{msg}");
        assert!(msg.contains("event 1 (retry 1/1): context_window"), "{msg}");
        assert!(!msg.contains("8968 tokens"));
        assert!(!msg.contains("8448 tokens"));
    }

    #[tokio::test]
    async fn chat_with_history_truncates_on_context_overflow() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = ContextOverflowMock {
            calls: Arc::clone(&calls),
            fail_until_attempt: 1, // fail first call, succeed after truncation
            post_context_error: None,
            message_counts: parking_lot::Mutex::new(Vec::new()),
        };

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![("local".into(), Box::new(mock) as Box<dyn ModelProvider>)],
            3,
            1,
        );

        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("old message 1"),
            ChatMessage::assistant("old response 1"),
            ChatMessage::user("old message 2"),
            ChatMessage::assistant("old response 2"),
            ChatMessage::user("current question"),
        ];

        let (result, fallback, context_truncated) = scope_provider_fallback(async {
            let result = model_provider
                .chat_with_history(&messages, "local-model", Some(0.0))
                .await
                .unwrap();
            (
                result,
                take_last_provider_fallback(),
                take_last_provider_context_truncation(),
            )
        })
        .await;
        assert_eq!(result, "recovered after truncation");
        // Should have been called twice: once with full messages, once with truncated
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            fallback.is_none(),
            "same-candidate context recovery is not user-visible fallback attribution"
        );
        assert!(
            context_truncated,
            "the internal provenance signal must remain available for cache safety"
        );
    }

    #[tokio::test]
    async fn all_non_stream_context_overflows_with_zero_retries_report_one_attempt() {
        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("old message"),
            ChatMessage::assistant("old response"),
            ChatMessage::user("current question"),
        ];

        let system_calls = Arc::new(AtomicUsize::new(0));
        let err = all_non_stream_context_overflow_provider(Arc::clone(&system_calls))
            .chat_with_system(None, "hello", "local-model", Some(0.0))
            .await
            .expect_err("the only system-chat call should overflow");
        assert_single_safe_context_failure(err, &system_calls);

        let history_calls = Arc::new(AtomicUsize::new(0));
        let err = all_non_stream_context_overflow_provider(Arc::clone(&history_calls))
            .chat_with_history(&messages, "local-model", Some(0.0))
            .await
            .expect_err("the only history-chat call should overflow");
        assert_single_safe_context_failure(err, &history_calls);

        let tool_calls = Arc::new(AtomicUsize::new(0));
        let err = all_non_stream_context_overflow_provider(Arc::clone(&tool_calls))
            .chat_with_tools(&messages, &[], "local-model", Some(0.0))
            .await
            .expect_err("the only tool-chat call should overflow");
        assert_single_safe_context_failure(err, &tool_calls);

        let chat_calls = Arc::new(AtomicUsize::new(0));
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let err = all_non_stream_context_overflow_provider(Arc::clone(&chat_calls))
            .chat(request, "local-model", Some(0.0))
            .await
            .expect_err("the only structured-chat call should overflow");
        assert_single_safe_context_failure(err, &chat_calls);
    }

    #[tokio::test]
    async fn context_truncation_then_failure_reports_both_events_in_order() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = ContextOverflowMock {
            calls: Arc::clone(&calls),
            fail_until_attempt: 1,
            post_context_error: Some("sensitive final provider response body: secret-token"),
            message_counts: parking_lot::Mutex::new(Vec::new()),
        };
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![("local".into(), Box::new(mock) as Box<dyn ModelProvider>)],
            1,
            1,
        );
        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("old message"),
            ChatMessage::assistant("old response"),
            ChatMessage::user("current question"),
        ];

        let err = model_provider
            .chat_with_history(&messages, "local-model", Some(0.0))
            .await
            .expect_err("both provider calls should overflow");
        let msg = err.to_string();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(msg.contains("after 2 failure event(s)"), "{msg}");
        let first = msg
            .find("event 1 (retry 1/2): context_window")
            .expect("first overflow event should be retained");
        let second = msg
            .find("event 2 (retry 2/2): retryable")
            .expect("post-truncation failure should be retained");
        assert!(first < second, "events were reordered: {msg}");
        assert!(msg.contains("kind=provider_error"));
        assert!(!msg.contains("8968 tokens"));
        assert!(!msg.contains("8448 tokens"));
        assert!(!msg.contains("sensitive final provider response body"));
        assert!(!msg.contains("secret-token"));
    }

    #[tokio::test]
    async fn context_overflow_with_no_history_to_truncate_bails_immediately() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = ContextOverflowMock {
            calls: Arc::clone(&calls),
            fail_until_attempt: 999, // always fail
            post_context_error: None,
            message_counts: parking_lot::Mutex::new(Vec::new()),
        };

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![("local".into(), Box::new(mock) as Box<dyn ModelProvider>)],
            3,
            1,
        );

        // Only system + one user message — nothing to truncate
        let messages = vec![
            ChatMessage::system("huge system prompt that exceeds context window"),
            ChatMessage::user("hello"),
        ];

        let result = model_provider
            .chat_with_history(&messages, "local-model", Some(0.0))
            .await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("without breaking message/tool pairing"),
            "Should bail with actionable message, got: {err_msg}"
        );
        // Should only be called once — no useless retries
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "Should not retry when truncation is impossible"
        );
    }

    // ── Tool schema error detection tests ───────────────────────────────

    #[test]
    fn tool_schema_error_detects_groq_validation_failure() {
        let msg = r#"Groq API error (400 Bad Request): {"error":{"message":"tool call validation failed: attempted to call tool 'memory_recall' which was not in request"}}"#;
        let err = anyhow::Error::msg(msg.to_string());
        assert!(is_tool_schema_error(&err));
    }

    #[test]
    fn tool_schema_error_detects_not_in_request() {
        let err = anyhow::Error::msg("tool 'search' was not in request");
        assert!(is_tool_schema_error(&err));
    }

    #[test]
    fn tool_schema_error_detects_not_found_in_tool_list() {
        let err = anyhow::Error::msg("function 'foo' not found in tool list");
        assert!(is_tool_schema_error(&err));
    }

    #[test]
    fn tool_schema_error_detects_invalid_tool_call() {
        let err = anyhow::Error::msg("invalid_tool_call: no matching function");
        assert!(is_tool_schema_error(&err));
    }

    #[test]
    fn tool_schema_error_ignores_unrelated_errors() {
        let err = anyhow::Error::msg("invalid api key");
        assert!(!is_tool_schema_error(&err));

        let err = anyhow::Error::msg("model not found");
        assert!(!is_tool_schema_error(&err));
    }

    #[test]
    fn non_retryable_returns_false_for_tool_schema_400() {
        // A 400 error with tool schema validation text should NOT be non-retryable.
        let msg = "400 Bad Request: tool call validation failed: attempted to call tool 'x' which was not in request";
        let err = anyhow::Error::msg(msg.to_string());
        assert!(!is_non_retryable(&err));
    }

    #[test]
    fn non_retryable_returns_true_for_other_400_errors() {
        // A regular 400 error (e.g. invalid API key) should still be non-retryable.
        let err = anyhow::Error::msg("400 Bad Request: invalid api key provided");
        assert!(is_non_retryable(&err));
    }

    #[test]
    fn malformed_stream_parser_error_is_not_treated_as_a_model_failure() {
        for payload in [
            "503 Service Unavailable",
            "model mystery is unknown",
            "unknown model",
        ] {
            let err = anyhow::Error::msg(format!(
                "model_provider stream error: JSON parse error: invalid type: string \"{payload}\", expected a sequence at line 1 column 36"
            ));

            assert!(!is_non_retryable(&err), "{payload}");
            assert_eq!(
                provider_error_diagnostic(&err).kind,
                "provider_error",
                "{payload}"
            );
        }
    }

    #[test]
    fn model_first_failure_phrases_remain_non_retryable_and_classified() {
        for message in [
            "model \"missing\" not found",
            "model \"mystery\" is unknown",
            "model unknown",
            "the requested model 'mystery' is unknown",
            "model \"legacy\" is unsupported",
            "model \"legacy\" is not supported",
            "model \"bad\" is invalid",
            "model \"gone\" does not exist",
        ] {
            let err = anyhow::Error::msg(message);

            assert!(is_non_retryable(&err), "{message}");
            assert_eq!(
                provider_error_diagnostic(&err).kind,
                "model_not_found",
                "{message}"
            );
        }
    }

    struct StreamingToolEventMock {
        stream_calls: Arc<AtomicUsize>,
        non_stream_calls: Arc<AtomicUsize>,
        supports_tool_events: bool,
    }

    impl StreamingToolEventMock {
        fn new(supports_tool_events: bool) -> Self {
            Self {
                stream_calls: Arc::new(AtomicUsize::new(0)),
                non_stream_calls: Arc::new(AtomicUsize::new(0)),
                supports_tool_events,
            }
        }
    }

    #[async_trait]
    impl ModelProvider for StreamingToolEventMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.non_stream_calls.fetch_add(1, Ordering::SeqCst);
            Ok("ok".to_string())
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            self.supports_tool_events
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            stream::iter(vec![
                Ok(StreamEvent::ToolCall(super::super::traits::ToolCall {
                    id: "call_1".to_string(),
                    name: "shell".to_string(),
                    arguments: r#"{"command":"date"}"#.to_string(),
                    extra_content: None,
                })),
                Ok(StreamEvent::Final),
            ])
            .boxed()
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for StreamingToolEventMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamingToolEventMock"
        }
    }

    // Arc<StreamingToolEventMock> ModelProvider impl provided by blanket impl in zeroclaw-types.

    #[derive(Clone, Copy)]
    enum StreamingRecordMode {
        Success,
        Error,
        UsageThenError,
    }

    struct StreamingRecordMock {
        stream_calls: Arc<AtomicUsize>,
        observed_models: Option<Arc<Mutex<Vec<String>>>>,
        supports: bool,
        mode: StreamingRecordMode,
    }

    struct StreamErrorNoChatReplayMock {
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
    }

    /// The stream errors the connect-failed recovery tests drive, each
    /// matching the exact shape its adapter emits.
    #[derive(Clone, Copy)]
    enum ConfiguredStreamError {
        /// A transport connect failure at the send site, tagged by the
        /// adapter as `StreamError::ConnectFailed` (the observed
        /// connect-timeout chain).
        ConnectFailed,
        /// B1's counterexample: an accepted HTTP 200 stream whose SSE error
        /// frame says `failed to resolve backend`, forwarded as a plain
        /// provider-side error.
        AcceptedResolveBackend,
        /// The observed connect-timeout text carried without the transport's
        /// typed verdict.
        UntaggedConnectTimeoutText,
    }

    impl ConfiguredStreamError {
        fn emit(self) -> crate::traits::StreamError {
            match self {
                Self::ConnectFailed => crate::traits::StreamError::ConnectFailed(
                    "error sending request for url (https://gateway.example.test/v1/messages): \
                     client error (Connect): operation timed out"
                        .to_string(),
                ),
                Self::AcceptedResolveBackend => crate::traits::StreamError::ModelProvider(
                    "api_error: failed to resolve backend".to_string(),
                ),
                Self::UntaggedConnectTimeoutText => crate::traits::StreamError::Http(
                    "error sending request for url (https://gateway.example.test/v1/messages): \
                     client error (Connect): operation timed out"
                        .to_string(),
                ),
            }
        }
    }

    /// Wrap a stream error the way the runtime's stream consumer hands it to
    /// `record_stream_recovery_failure`: an outer message with the stream
    /// error reachable as a chain cause.
    fn runtime_stream_error_wrap(stream_error: crate::traits::StreamError) -> anyhow::Error {
        anyhow::Error::new(stream_error).context("model_provider stream error")
    }

    /// Stream emits the configured error as its first item; non-streaming
    /// chat counts calls, failing with an overload for the first
    /// `chat_overload_failures` calls and then succeeding.
    struct ConfiguredStreamErrorChatMock {
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
        stream_error_kind: ConfiguredStreamError,
        chat_overload_failures: usize,
    }

    struct StreamRefusalNoChatReplayMock {
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
    }

    #[derive(Clone, Copy)]
    enum SemanticRecoveryChatResult {
        Success,
        Empty,
        Error,
    }

    struct SemanticEmptyNoChatReplayMock {
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
        chat_result: SemanticRecoveryChatResult,
    }

    struct StreamThenChatErrorMock;

    impl ::zeroclaw_api::attribution::Attributable for StreamThenChatErrorMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "StreamThenChatErrorMock"
        }
    }

    #[async_trait]
    impl ModelProvider for StreamThenChatErrorMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("expected recovery failure")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            anyhow::bail!("expected recovery failure")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            stream::iter(vec![Err(StreamingRecordMock::stream_error())]).boxed()
        }
    }

    impl StreamingRecordMock {
        fn success(stream_calls: Arc<AtomicUsize>) -> Self {
            Self {
                stream_calls,
                observed_models: None,
                supports: true,
                mode: StreamingRecordMode::Success,
            }
        }

        fn unsupported(stream_calls: Arc<AtomicUsize>) -> Self {
            Self {
                stream_calls,
                observed_models: None,
                supports: false,
                mode: StreamingRecordMode::Success,
            }
        }

        fn error(stream_calls: Arc<AtomicUsize>) -> Self {
            Self {
                stream_calls,
                observed_models: None,
                supports: true,
                mode: StreamingRecordMode::Error,
            }
        }

        fn usage_then_error(stream_calls: Arc<AtomicUsize>) -> Self {
            Self {
                stream_calls,
                observed_models: None,
                supports: true,
                mode: StreamingRecordMode::UsageThenError,
            }
        }

        /// Creates a failing stream that records the model received from ProviderDispatch.
        fn observed_error(
            stream_calls: Arc<AtomicUsize>,
            observed_models: Arc<Mutex<Vec<String>>>,
        ) -> Self {
            Self {
                stream_calls,
                observed_models: Some(observed_models),
                supports: true,
                mode: StreamingRecordMode::Error,
            }
        }

        fn stream_error() -> crate::traits::StreamError {
            crate::traits::StreamError::ModelProvider("stream failed".to_string())
        }

        /// Records the model argument before the mock emits its configured stream result.
        fn record_model(&self, model: &str) {
            if let Some(observed_models) = &self.observed_models {
                observed_models
                    .lock()
                    .expect("observed model lock must remain available")
                    .push(model.to_string());
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for StreamErrorNoChatReplayMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "StreamErrorNoChatReplayMock"
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for StreamRefusalNoChatReplayMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "StreamRefusalNoChatReplayMock"
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for SemanticEmptyNoChatReplayMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "SemanticEmptyNoChatReplayMock"
        }
    }

    #[async_trait]
    impl ModelProvider for StreamingRecordMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        fn supports_streaming(&self) -> bool {
            self.supports
        }

        fn supports_streaming_tool_events(&self) -> bool {
            self.supports
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            self.record_model(model);
            match self.mode {
                StreamingRecordMode::Success => stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("streamed"))),
                    Ok(StreamEvent::Final),
                ])
                .boxed(),
                StreamingRecordMode::Error => stream::iter(vec![Err(Self::stream_error())]).boxed(),
                StreamingRecordMode::UsageThenError => stream::iter(vec![
                    Ok(StreamEvent::Usage(TokenUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    })),
                    Err(Self::stream_error()),
                ])
                .boxed(),
            }
        }

        fn stream_chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            self.record_model(model);
            match self.mode {
                StreamingRecordMode::Success => stream::iter(vec![
                    Ok(StreamChunk::delta("streamed")),
                    Ok(StreamChunk::final_chunk()),
                ])
                .boxed(),
                StreamingRecordMode::Error => stream::iter(vec![Err(Self::stream_error())]).boxed(),
                StreamingRecordMode::UsageThenError => {
                    stream::iter(vec![Err(Self::stream_error())]).boxed()
                }
            }
        }

        fn stream_chat_with_history(
            &self,
            _messages: &[ChatMessage],
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            self.record_model(model);
            match self.mode {
                StreamingRecordMode::Success => stream::iter(vec![
                    Ok(StreamChunk::delta("streamed")),
                    Ok(StreamChunk::final_chunk()),
                ])
                .boxed(),
                StreamingRecordMode::Error => stream::iter(vec![Err(Self::stream_error())]).boxed(),
                StreamingRecordMode::UsageThenError => {
                    stream::iter(vec![Err(Self::stream_error())]).boxed()
                }
            }
        }
    }

    #[async_trait]
    impl ModelProvider for StreamErrorNoChatReplayMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("must not replay".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: Some("must not replay".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            stream::iter(vec![Err(StreamingRecordMock::stream_error())]).boxed()
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ConfiguredStreamErrorChatMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "ConfiguredStreamErrorChatMock"
        }
    }

    #[async_trait]
    impl ModelProvider for ConfiguredStreamErrorChatMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            let call = self.chat_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call <= self.chat_overload_failures {
                anyhow::bail!("ModelProvider error: overloaded_error: Overloaded");
            }
            Ok("must not replay".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let call = self.chat_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call <= self.chat_overload_failures {
                anyhow::bail!("ModelProvider error: overloaded_error: Overloaded");
            }
            Ok(ChatResponse {
                text: Some("must not replay".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            stream::iter(vec![Err(self.stream_error_kind.emit())]).boxed()
        }
    }

    /// Stream fails pre-output; non-streaming calls fail with an overload
    /// error for the first `chat_overload_failures` calls, then succeed.
    struct StreamErrorThenOverloadedChatMock {
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
        chat_overload_failures: usize,
    }

    impl ::zeroclaw_api::attribution::Attributable for StreamErrorThenOverloadedChatMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "StreamErrorThenOverloadedChatMock"
        }
    }

    #[async_trait]
    impl ModelProvider for StreamErrorThenOverloadedChatMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("must not replay".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let call = self.chat_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call <= self.chat_overload_failures {
                anyhow::bail!("ModelProvider error: overloaded_error: Overloaded");
            }
            Ok(ChatResponse {
                text: Some("recovered after overload".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            stream::iter(vec![Err(StreamingRecordMock::stream_error())]).boxed()
        }
    }

    #[async_trait]
    impl ModelProvider for StreamRefusalNoChatReplayMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            Ok("must not replay".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: Some("must not replay".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            stream::iter(vec![Err(StreamError::ModelRefusal(Box::new(
                AnthropicRefusalError {
                    requested_model: model.to_string(),
                    category: Some("private-safety-category".to_string()),
                    usage: Some(Box::new(TokenUsage {
                        input_tokens: Some(7),
                        output_tokens: Some(3),
                        cached_input_tokens: Some(1),
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    })),
                    attempted_candidate: None,
                    attempted_candidate_index: None,
                },
            )))])
            .boxed()
        }
    }

    #[async_trait]
    impl ModelProvider for SemanticEmptyNoChatReplayMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("must not replay".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            match self.chat_result {
                SemanticRecoveryChatResult::Success => Ok(ChatResponse {
                    text: Some("recovered".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                }),
                SemanticRecoveryChatResult::Empty => Ok(ChatResponse {
                    text: None,
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                }),
                SemanticRecoveryChatResult::Error => anyhow::bail!("recovery failed"),
            }
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            stream::iter(vec![
                Ok(StreamEvent::TextDelta(StreamChunk::reasoning(
                    "reasoning only",
                ))),
                Ok(StreamEvent::Final),
            ])
            .boxed()
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for StreamingRecordMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamingRecordMock"
        }
    }

    fn reliable_with_streaming_pinned_fallback(
        primary_calls: Arc<AtomicUsize>,
        fallback: StreamingRecordMock,
    ) -> ReliableModelProvider {
        ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary.key",
                    Box::new(StreamingRecordMock::unsupported(primary_calls))
                        as Box<dyn ModelProvider>,
                ),
                ReliableModelProviderEntry::new_pinned(
                    "fallback",
                    "fallback.key",
                    "fallback-alias",
                    "model-served",
                    Box::new(fallback) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        )
    }

    /// Builds a pinned fallback whose inner mock sees Reliable's dispatch model unchanged.
    fn reliable_with_dispatch_observed_pinned_fallback(
        primary_calls: Arc<AtomicUsize>,
        fallback: StreamingRecordMock,
    ) -> ReliableModelProvider {
        ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "primary.key",
                    Box::new(StreamingRecordMock::unsupported(primary_calls))
                        as Box<dyn ModelProvider>,
                ),
                ReliableModelProviderEntry::new_dispatch_observed_pinned(
                    "fallback",
                    "fallback.key",
                    "model-served",
                    Box::new(fallback) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        )
    }

    fn assert_streaming_fallback_record(fallback: ProviderFallbackInfo) {
        assert_eq!(fallback.requested_provider, "primary");
        assert_eq!(fallback.requested_model, "model-requested");
        assert_eq!(fallback.actual_provider, "fallback");
        assert_eq!(fallback.actual_model, "model-served");
    }

    #[tokio::test]
    async fn stream_chat_prefers_provider_with_tool_event_support() {
        let primary = Arc::new(StreamingToolEventMock::new(false));
        let fallback = Arc::new(StreamingToolEventMock::new(true));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(Arc::clone(&primary)) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(Arc::clone(&fallback)) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![ToolSpec::new(
            "shell",
            "run shell",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" }
                }
            }),
        )];
        let mut stream = model_provider.stream_chat(
            ChatRequest {
                messages: &messages,
                tools: Some(&tools),
                thinking_level: None,
                thinking: None,
            },
            "model",
            Some(0.0),
            StreamOptions::new(true),
        );

        let first = stream.next().await.unwrap().unwrap();
        let second = stream.next().await.unwrap().unwrap();
        assert!(stream.next().await.is_none());

        match first {
            StreamEvent::ToolCall(call) => assert_eq!(call.name, "shell"),
            other => panic!("expected tool-call event, got {other:?}"),
        }
        assert!(matches!(second, StreamEvent::Final));
        assert_eq!(primary.stream_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback.stream_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stream_chat_records_pinned_fallback_on_success() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = reliable_with_streaming_pinned_fallback(
            Arc::clone(&primary_calls),
            StreamingRecordMock::success(Arc::clone(&fallback_calls)),
        );

        let messages = vec![ChatMessage::user("hello")];
        let fallback = scope_provider_fallback(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "model-requested",
                Some(0.0),
                StreamOptions::new(true),
            );

            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::TextDelta(_)
            ));
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::Final
            ));
            take_last_provider_fallback()
        })
        .await
        .expect("successful fallback stream must record fallback info");

        assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert_streaming_fallback_record(fallback);
    }

    #[tokio::test]
    async fn stream_chat_errors_when_no_provider_supports_tool_events() {
        let primary = Arc::new(StreamingToolEventMock::new(false));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(Arc::clone(&primary)) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![ToolSpec::new(
            "shell",
            "run shell",
            serde_json::json!({"type": "object"}),
        )];
        let mut stream = model_provider.stream_chat(
            ChatRequest {
                messages: &messages,
                tools: Some(&tools),
                thinking_level: None,
                thinking: None,
            },
            "model",
            Some(0.0),
            StreamOptions::new(true),
        );

        let first = stream.next().await.unwrap();
        let err = first.expect_err("stream should fail without tool-event support");
        assert!(
            err.to_string()
                .contains("No model_provider supports streaming tool events"),
            "unexpected stream error: {err}"
        );
        assert!(stream.next().await.is_none());
        assert_eq!(primary.stream_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stream_chat_error_does_not_record_stale_fallback_info() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = reliable_with_streaming_pinned_fallback(
            Arc::clone(&primary_calls),
            StreamingRecordMock::error(Arc::clone(&fallback_calls)),
        );

        let messages = vec![ChatMessage::user("hello")];
        let fallback = scope_provider_fallback(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "model-requested",
                Some(0.0),
                StreamOptions::new(true),
            );

            let first = stream.next().await.unwrap();
            assert!(first.is_err(), "stream must surface the provider error");
            assert!(stream.next().await.is_none());
            take_last_provider_fallback()
        })
        .await;

        assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert!(
            fallback.is_none(),
            "failed streams must not leave successful fallback info behind"
        );
    }

    #[tokio::test]
    async fn stream_chat_usage_then_error_does_not_record_stale_fallback_info() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = reliable_with_streaming_pinned_fallback(
            Arc::clone(&primary_calls),
            StreamingRecordMock::usage_then_error(Arc::clone(&fallback_calls)),
        );

        let messages = vec![ChatMessage::user("hello")];
        let fallback = scope_provider_fallback(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "model-requested",
                Some(0.0),
                StreamOptions::new(true),
            );

            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::Usage(_)
            ));
            assert!(stream.next().await.unwrap().is_err());
            assert!(stream.next().await.is_none());
            take_last_provider_fallback()
        })
        .await;

        assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert!(
            fallback.is_none(),
            "usage before a stream error must remain provisional"
        );
    }

    /// Protects the Reliable-to-dispatch model handoff for all three stream entry points.
    #[tokio::test]
    async fn pinned_stream_failures_dispatch_the_served_model_for_every_entry_point() {
        let observed_models = Arc::new(Mutex::new(Vec::new()));
        let model_provider = reliable_with_dispatch_observed_pinned_fallback(
            Arc::new(AtomicUsize::new(0)),
            StreamingRecordMock::observed_error(
                Arc::new(AtomicUsize::new(0)),
                Arc::clone(&observed_models),
            ),
        );
        let messages = vec![ChatMessage::user("hello")];

        let mut structured = model_provider.stream_chat(
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking_level: None,
                thinking: None,
            },
            "model-requested",
            Some(0.0),
            StreamOptions::new(true),
        );
        assert!(structured.next().await.unwrap().is_err());

        let mut system = model_provider.stream_chat_with_system(
            Some("system"),
            "hello",
            "model-requested",
            Some(0.0),
            StreamOptions::new(true),
        );
        assert!(system.next().await.unwrap().is_err());

        let mut history = model_provider.stream_chat_with_history(
            &messages,
            "model-requested",
            Some(0.0),
            StreamOptions::new(true),
        );
        assert!(history.next().await.unwrap().is_err());

        assert_eq!(
            *observed_models
                .lock()
                .expect("observed model lock must remain available"),
            vec!["model-served"; 3],
        );
    }

    #[tokio::test]
    async fn stream_recovery_continues_after_the_selected_entry_without_replay() {
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "stream-failure".into(),
                    Box::new(StreamingRecordMock::error(Arc::new(AtomicUsize::new(0))))
                        as Box<dyn ModelProvider>,
                ),
                (
                    "backup".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&backup_calls),
                        fail_until_attempt: 0,
                        response: "backup response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            assert!(stream.next().await.unwrap().is_err());
            model_provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await;

        assert_eq!(response.unwrap().text.as_deref(), Some("backup response"));
        assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
    }

    /// A stream failure carrying the transport's own connect-failed verdict
    /// must hand the exact failed entry its non-streaming recovery attempt
    /// before any other candidate is tried. The recorded error is the
    /// stream error the mock actually emitted, wrapped the way the runtime
    /// wraps it.
    #[tokio::test]
    async fn connect_failed_stream_recovery_retries_the_failed_entry_before_other_candidates() {
        let primary_chat_calls = Arc::new(AtomicUsize::new(0));
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "stream-failure".into(),
                    Box::new(ConfiguredStreamErrorChatMock {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&primary_chat_calls),
                        stream_error_kind: ConfiguredStreamError::ConnectFailed,
                        chat_overload_failures: 0,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "backup".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&backup_calls),
                        fail_until_attempt: 0,
                        response: "backup response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            2,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            let Err(stream_error) = stream.next().await.unwrap() else {
                panic!("the mock stream must fail before any event");
            };
            record_stream_recovery_failure(&runtime_stream_error_wrap(stream_error));
            model_provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await;

        // The transport reported the connect failure, so the primary gets
        // the non-streaming attempt and the backup is never called.
        assert_eq!(response.unwrap().text.as_deref(), Some("must not replay"));
        assert_eq!(primary_chat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backup_calls.load(Ordering::SeqCst), 0);
    }

    /// The connect-failed grant carries the configured retry budget: the
    /// failed entry sees exactly `max_retries + 1` non-streaming attempts
    /// before the backup is reached, and the backup keeps its own ordinary
    /// budget.
    #[tokio::test(start_paused = true)]
    async fn connect_failed_stream_recovery_exhausts_the_failed_entry_budget_before_the_backup() {
        let primary_chat_calls = Arc::new(AtomicUsize::new(0));
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "stream-failure".into(),
                    Box::new(ConfiguredStreamErrorChatMock {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&primary_chat_calls),
                        stream_error_kind: ConfiguredStreamError::ConnectFailed,
                        chat_overload_failures: usize::MAX,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "backup".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&backup_calls),
                        fail_until_attempt: 0,
                        response: "backup response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            2,
            2_000,
        );
        let messages = vec![ChatMessage::user("hello")];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            let Err(stream_error) = stream.next().await.unwrap() else {
                panic!("the mock stream must fail before any event");
            };
            record_stream_recovery_failure(&runtime_stream_error_wrap(stream_error));
            model_provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await;

        assert_eq!(response.unwrap().text.as_deref(), Some("backup response"));
        assert_eq!(primary_chat_calls.load(Ordering::SeqCst), 3);
        assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
    }

    /// An accepted stream cannot buy the connect-failed grant: an SSE error
    /// on a 200 response (B1's counterexample, `api_error: failed to
    /// resolve backend`) is a provider-side error type, so the failed entry
    /// keeps the multi-candidate skip and the backup serves instead.
    #[tokio::test]
    async fn stream_recovery_skips_accepted_stream_error_frame_text() {
        let primary_chat_calls = Arc::new(AtomicUsize::new(0));
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "stream-failure".into(),
                    Box::new(ConfiguredStreamErrorChatMock {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&primary_chat_calls),
                        stream_error_kind: ConfiguredStreamError::AcceptedResolveBackend,
                        chat_overload_failures: 0,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "backup".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&backup_calls),
                        fail_until_attempt: 0,
                        response: "backup response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            2,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            let Err(stream_error) = stream.next().await.unwrap() else {
                panic!("the mock stream must fail before any event");
            };
            record_stream_recovery_failure(&runtime_stream_error_wrap(stream_error));
            model_provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await;

        // The frame's `resolve` wording still classifies as a DNS
        // diagnostic for presentation, but the recorded type is a
        // provider-side stream error, so the primary is never retried.
        assert_eq!(response.unwrap().text.as_deref(), Some("backup response"));
        assert_eq!(primary_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
    }

    /// Connect-timeout text alone no longer grants the exception: the
    /// observed connect-timeout message, recorded without the transport's
    /// typed connect-failed verdict, keeps the multi-candidate skip.
    #[tokio::test]
    async fn stream_recovery_skips_connect_timeout_text_without_typed_verdict() {
        let primary_chat_calls = Arc::new(AtomicUsize::new(0));
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "stream-failure".into(),
                    Box::new(ConfiguredStreamErrorChatMock {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&primary_chat_calls),
                        stream_error_kind: ConfiguredStreamError::UntaggedConnectTimeoutText,
                        chat_overload_failures: 0,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "backup".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&backup_calls),
                        fail_until_attempt: 0,
                        response: "backup response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            2,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            let Err(stream_error) = stream.next().await.unwrap() else {
                panic!("the mock stream must fail before any event");
            };
            record_stream_recovery_failure(&runtime_stream_error_wrap(stream_error));
            model_provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await;

        assert_eq!(response.unwrap().text.as_deref(), Some("backup response"));
        assert_eq!(primary_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_non_stream_recovery_is_a_second_canonical_leaf() {
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "stream-physical".into(),
                    Box::new(StreamThenChatErrorMock) as Box<dyn ModelProvider>,
                ),
                (
                    "recovery-physical".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "expected recovery failure",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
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
                assert!(stream.next().await.expect("stream error event").is_err());
                assert!(
                    ProviderDispatch::from_ref(&provider)
                        .chat(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking_level: None,
                                thinking: None,
                            },
                            "served-model",
                            None,
                        )
                        .await
                        .is_err()
                );
            })
            .await;

        let report = scope.take();
        assert_eq!(report.attempts().len(), 2);
        assert_eq!(
            report
                .attempts()
                .iter()
                .map(|attempt| attempt.provider_ref())
                .collect::<Vec<_>>(),
            vec!["stream-physical", "recovery-physical"]
        );
        assert!(report.attempts().iter().all(|attempt| matches!(
            attempt.outcome(),
            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown { observed: None }
        )));
    }

    #[tokio::test]
    async fn single_entry_stream_recovery_retries_same_candidate() {
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "physical".into(),
                Box::new(StreamErrorNoChatReplayMock {
                    stream_calls: Arc::new(AtomicUsize::new(0)),
                    chat_calls: Arc::clone(&chat_calls),
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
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
                assert!(stream.next().await.expect("stream error event").is_err());
                let resp = ProviderDispatch::from_ref(&provider)
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "served-model",
                        None,
                    )
                    .await
                    .expect("chat should succeed after stream recovery");
                assert_eq!(resp.text.as_deref(), Some("must not replay"));
            })
            .await;

        let report = scope.take();
        assert_eq!(chat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.attempts().len(), 2);
        assert_eq!(report.attempts()[0].provider_ref(), "physical");
        assert_eq!(report.attempts()[1].provider_ref(), "physical");
    }

    #[test]
    fn single_candidate_recovery_decision_boundaries() {
        // Non-failed entries always admit the configured budget.
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(0, false, false, false, false, true),
            RetryDecision::Admit(0)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, false, false, false, false, false),
            RetryDecision::Admit(2)
        );
        // Semantic-empty wins with budget; without budget it stays skipped
        // when another candidate exists.
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, false, true, false, true),
            RetryDecision::Admit(0)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(0, true, false, true, false, true),
            RetryDecision::Skip
        );
        // Single-candidate stream failure: recovery is not replay, so the
        // entry is admitted with the configured budget (exactly one attempt
        // when that budget is zero). Merges with semantic-empty into the
        // same single attempt when both grants apply at a zero budget.
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(0, true, false, false, false, false),
            RetryDecision::Admit(0)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(0, true, false, false, true, false),
            RetryDecision::Admit(0)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, false, false, false, false),
            RetryDecision::Admit(2)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, false, false, true, false),
            RetryDecision::Admit(0)
        );
        // Multi-candidate without permission: skip the failed entry.
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(0, true, false, false, false, true),
            RetryDecision::Skip
        );
    }

    #[test]
    fn connect_failed_stream_recovery_decision_boundaries() {
        // A connect failure admits the configured budget even when another
        // candidate exists, exactly as the single-candidate case does (a
        // zero budget still means exactly one attempt).
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(0, true, true, false, false, true),
            RetryDecision::Admit(0)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, true, false, false, true),
            RetryDecision::Admit(2)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, true, false, false, false),
            RetryDecision::Admit(2)
        );
        // A failure that reached the upstream keeps the multi-candidate
        // skip when no other exception applies.
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, false, false, false, true),
            RetryDecision::Skip
        );
        // Explicit one-attempt grants win over connect-failed and retain
        // their single attempt.
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, true, true, false, true),
            RetryDecision::Admit(0)
        );
        assert_eq!(
            ReliableModelProvider::stream_recovery_decision(2, true, true, false, true, true),
            RetryDecision::Admit(0)
        );
    }

    /// A pre-output stream failure on a single candidate must hand the
    /// recovery attempt the configured retry budget with overload backoff:
    /// two overloaded non-streaming responses, then success on the third.
    #[tokio::test(start_paused = true)]
    async fn single_candidate_stream_recovery_uses_configured_budget_on_overload() {
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "physical".into(),
                Box::new(StreamErrorThenOverloadedChatMock {
                    stream_calls: Arc::new(AtomicUsize::new(0)),
                    chat_calls: Arc::clone(&chat_calls),
                    chat_overload_failures: 2,
                }) as Box<dyn ModelProvider>,
            )],
            2,
            2_000,
        );
        let messages = vec![ChatMessage::user("hello")];
        let started = tokio::time::Instant::now();
        let scope = crate::dispatch::AccountedChatScope::new();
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
                assert!(stream.next().await.expect("stream error event").is_err());
                let resp = ProviderDispatch::from_ref(&provider)
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "served-model",
                        None,
                    )
                    .await
                    .expect("chat succeeds after overloaded recovery attempts");
                assert_eq!(resp.text.as_deref(), Some("recovered after overload"));
            })
            .await;

        // Budget 2 → up to 3 non-streaming attempts; the first two overload.
        assert_eq!(chat_calls.load(Ordering::SeqCst), 3);
        // Paused-clock waits: at base 2000 the floor is inert — the
        // 2000 + 4000 schedule is the loop's doubling alone, so deleting
        // the floor would not fail this test. The below-floor case is
        // pinned by `compute_backoff_overload_floors_at_2s_without_retry_after`.
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(6_000),
            "overload backoff waits missing: {elapsed:?}"
        );
    }

    /// A zero budget stays exactly one attempt even when that attempt hits
    /// an overload (the single-candidate grant is recovery, not extra budget).
    #[tokio::test]
    async fn single_candidate_stream_recovery_zero_budget_stays_one_attempt_on_overload() {
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "physical".into(),
                Box::new(StreamErrorThenOverloadedChatMock {
                    stream_calls: Arc::new(AtomicUsize::new(0)),
                    chat_calls: Arc::clone(&chat_calls),
                    chat_overload_failures: usize::MAX,
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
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
                assert!(stream.next().await.expect("stream error event").is_err());
                let err = ProviderDispatch::from_ref(&provider)
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "served-model",
                        None,
                    )
                    .await
                    .expect_err("zero-budget overload recovery must terminate");
                assert!(
                    format!("{err:?}").contains("overloaded_error"),
                    "unexpected error: {err:?}"
                );
            })
            .await;

        assert_eq!(chat_calls.load(Ordering::SeqCst), 1);
    }

    /// With another candidate available, the stream-failed entry is skipped
    /// unless the adapter recorded a transport connect failure; the
    /// recovery request goes to the next entry instead.
    #[tokio::test]
    async fn multi_candidate_stream_failure_skips_failed_entry() {
        let first_chat_calls = Arc::new(AtomicUsize::new(0));
        let second_chat_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "first".into(),
                    Box::new(StreamErrorNoChatReplayMock {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&first_chat_calls),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "second".into(),
                    Box::new(StreamErrorNoChatReplayMock {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&second_chat_calls),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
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
                assert!(stream.next().await.expect("stream error event").is_err());
                let resp = ProviderDispatch::from_ref(&provider)
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "served-model",
                        None,
                    )
                    .await
                    .expect("second candidate recovers");
                assert_eq!(resp.text.as_deref(), Some("must not replay"));
            })
            .await;

        assert_eq!(
            first_chat_calls.load(Ordering::SeqCst),
            0,
            "failed entry must not be replayed when another candidate exists"
        );
        assert_eq!(second_chat_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn single_entry_stream_recovery_failure_errors_after_one_attempt() {
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "physical".into(),
                Box::new(StreamThenChatErrorMock) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();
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
                assert!(stream.next().await.expect("stream error event").is_err());
                let err = ProviderDispatch::from_ref(&provider)
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "served-model",
                        None,
                    )
                    .await
                    .expect_err("failed recovery must surface, not loop");
                assert!(
                    format!("{err:?}").contains("expected recovery failure"),
                    "unexpected error: {err:?}"
                );
            })
            .await;

        // Stream + exactly one recovery attempt are both ledger-visible.
        let report = scope.take();
        assert_eq!(report.attempts().len(), 2);
        assert_eq!(report.attempts()[0].provider_ref(), "physical");
        assert_eq!(report.attempts()[1].provider_ref(), "physical");
    }

    #[tokio::test]
    async fn streamed_refusal_skips_exact_candidate_and_bills_usage_once() {
        let stream_calls = Arc::new(AtomicUsize::new(0));
        let refused_chat_calls = Arc::new(AtomicUsize::new(0));
        let rescue_chat_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "refusing",
                    "refusing.key",
                    Box::new(StreamRefusalNoChatReplayMock {
                        stream_calls: Arc::clone(&stream_calls),
                        chat_calls: Arc::clone(&refused_chat_calls),
                    }) as Box<dyn ModelProvider>,
                ),
                ReliableModelProviderEntry::new_pinned(
                    "rescue",
                    "rescue.key",
                    "rescue-alias",
                    "rescue-model",
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&rescue_chat_calls),
                        fail_until_attempt: 0,
                        response: "rescued",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();

        let (response, notice) = crate::scope_safeguard_fallback(async {
            let response = scope
                .scope(async {
                    let dispatcher = ProviderDispatch::from_ref(&provider);
                    let mut stream = dispatcher.stream_chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "requested-model",
                        None,
                        StreamOptions::new(true),
                    );
                    let refusal = match stream.next().await.expect("refusal event") {
                        Err(StreamError::ModelRefusal(refusal)) => *refusal,
                        other => panic!("expected typed refusal, got {other:?}"),
                    };
                    assert_eq!(refusal.attempted_candidate.as_deref(), Some("refusing"));
                    assert_eq!(refusal.attempted_candidate_index, Some(0));
                    scope.record_stream_interruption_usage(
                        refusal.usage.as_deref().expect("refusal usage").clone(),
                    );

                    dispatcher
                        .chat_after_stream_refusal(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking_level: None,
                                thinking: None,
                            },
                            "requested-model",
                            None,
                            refusal,
                        )
                        .await
                })
                .await;
            (response, take_last_safeguard_fallback())
        })
        .await;

        assert_eq!(response.unwrap().text.as_deref(), Some("rescued"));
        assert_eq!(stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(refused_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rescue_chat_calls.load(Ordering::SeqCst), 1);

        let report = scope.take();
        assert_eq!(report.attempts().len(), 2);
        assert_eq!(report.attempts()[0].provider_ref(), "refusing.key");
        assert_eq!(report.attempts()[1].provider_ref(), "rescue.key");
        assert!(matches!(
            report.attempts()[0].outcome(),
            crate::dispatch::AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(TokenUsage {
                    input_tokens: Some(7),
                    output_tokens: Some(3),
                    cached_input_tokens: Some(1),
                    cache_creation_input_tokens: None,
                    ..
                })
            }
        ));
        assert!(matches!(
            report.attempts()[1].outcome(),
            crate::dispatch::AttemptUsageOutcome::Missing
        ));

        let notice = notice.expect("successful refusal recovery notice");
        assert_eq!(notice.kind, SafeguardFallbackKind::ClientSide);
        assert_eq!(notice.requested_model, "requested-model");
        assert_eq!(notice.served_model, "rescue-model");
        assert_eq!(notice.category.as_deref(), Some("private-safety-category"));
    }

    #[tokio::test]
    async fn single_candidate_streamed_refusal_retains_typed_cause_and_usage() {
        let stream_calls = Arc::new(AtomicUsize::new(0));
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![ReliableModelProviderEntry::new(
                "refusing",
                "refusing.key",
                Box::new(StreamRefusalNoChatReplayMock {
                    stream_calls: Arc::clone(&stream_calls),
                    chat_calls: Arc::clone(&chat_calls),
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();

        let error = scope
            .scope(async {
                let dispatcher = ProviderDispatch::from_ref(&provider);
                let mut stream = dispatcher.stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "requested-model",
                    None,
                    StreamOptions::new(true),
                );
                let refusal = match stream.next().await.expect("refusal event") {
                    Err(StreamError::ModelRefusal(refusal)) => *refusal,
                    other => panic!("expected typed refusal, got {other:?}"),
                };
                scope.record_stream_interruption_usage(
                    refusal.usage.as_deref().expect("refusal usage").clone(),
                );
                dispatcher
                    .chat_after_stream_refusal(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "requested-model",
                        None,
                        refusal,
                    )
                    .await
                    .expect_err("the only physical candidate already refused")
            })
            .await;

        assert_eq!(stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            chat_calls.load(Ordering::SeqCst),
            0,
            "refusal must not replay"
        );
        let refusal = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<AnthropicRefusalError>())
            .expect("streamed refusal must remain the typed terminal cause");
        assert_eq!(refusal.requested_model, "requested-model");
        assert_eq!(refusal.category.as_deref(), Some("private-safety-category"));
        assert!(matches!(
            refusal.usage.as_deref(),
            Some(TokenUsage {
                input_tokens: Some(7),
                output_tokens: Some(3),
                cached_input_tokens: Some(1),
                cache_creation_input_tokens: None,
                ..
            })
        ));
        let rejected = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ReliableRejectedCompletionUsage>())
            .expect("refusal usage must survive the Reliable error boundary");
        assert_eq!(rejected.usage.input_tokens, Some(7));
        assert_eq!(rejected.usage.output_tokens, Some(3));
        assert_eq!(rejected.usage.cached_input_tokens, Some(1));
    }

    #[tokio::test]
    async fn unpolled_reliable_stream_creates_no_accounted_attempt() {
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(StreamingRecordMock::success(Arc::new(AtomicUsize::new(0))))
                    as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let (_, accounting) = scope_reliable_call_accounting(async {
            let stream = provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "served-model",
                Some(0.0),
                StreamOptions::new(true),
            );
            drop(stream);
        })
        .await;

        let (rejected, accepted) = accounting.into_parts();
        assert!(rejected.is_empty());
        assert!(accepted.is_none());
    }

    #[tokio::test]
    async fn no_eligible_reliable_stream_candidate_creates_no_wrapper_attempt() {
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "non-streaming".into(),
                Box::new(MockModelProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "unused",
                    error: "unused",
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();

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
                    Some(0.0),
                    StreamOptions::new(true),
                );
                assert!(stream.next().await.expect("synthetic error event").is_err());
            })
            .await;

        assert!(scope.take().attempts().is_empty());
    }

    #[tokio::test]
    async fn nested_reliable_stream_reports_only_the_inner_physical_leaf() {
        let inner = ReliableModelProvider::new(
            "inner",
            vec![(
                "inner.actual".into(),
                Box::new(StreamingRecordMock::success(Arc::new(AtomicUsize::new(0))))
                    as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let outer = ReliableModelProvider::new(
            "outer",
            vec![(
                "outer.wrapper".into(),
                Box::new(inner) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let scope = crate::dispatch::AccountedChatScope::new();

        scope
            .scope(async {
                let mut stream = ProviderDispatch::from_ref(&outer).stream_chat(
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
                let mut saw_final = false;
                while let Some(event) = stream.next().await {
                    saw_final |=
                        matches!(event.expect("successful nested stream"), StreamEvent::Final);
                }
                assert!(saw_final, "the physical leaf must reach Final");
            })
            .await;

        let report = scope.take();
        assert_eq!(report.attempts().len(), 1);
        let leaf = &report.attempts()[0];
        assert_eq!(
            (leaf.provider_ref(), leaf.model()),
            ("inner.actual", "served-model")
        );
        assert!(matches!(
            leaf.outcome(),
            crate::dispatch::AttemptUsageOutcome::Missing
        ));
        let accepted = report
            .accepted_route()
            .expect("Final marks the inner physical route accepted");
        assert_eq!(
            (accepted.provider_ref(), accepted.model()),
            ("inner.actual", "served-model")
        );
    }

    #[tokio::test]
    async fn four_case_recovery_coordinates_are_bound_to_their_owner() {
        let entries = || {
            vec![
                (
                    "first".into(),
                    four_case_buffered(&Arc::new(AtomicUsize::new(0)), false),
                ),
                (
                    "second".into(),
                    four_case_buffered(&Arc::new(AtomicUsize::new(0)), false),
                ),
            ]
        };
        let first = ReliableModelProvider::new("first", entries(), 2, 1);
        let second = ReliableModelProvider::new("second", entries(), 3, 1);
        scope_reliable_call_accounting(async {
            activate_stream_recovery_after_first_poll(
                Arc::clone(&first.recovery_owner),
                0,
                1,
                "first.key".into(),
                "first.candidate".into(),
            );
            assert_eq!(second.effective_retry_limit(0, 1, true), Some(3));
            assert_eq!(first.effective_retry_limit(0, 1, true), None);
            activate_stream_recovery_after_first_poll(
                Arc::clone(&second.recovery_owner),
                0,
                1,
                "second.key".into(),
                "second.candidate".into(),
            );
            assert_eq!(first.effective_retry_limit(0, 1, true), None);
            assert_eq!(second.effective_retry_limit(0, 1, true), None);
            // Updating one owner neither duplicates it nor replaces the other.
            activate_stream_recovery_after_first_poll(
                Arc::clone(&first.recovery_owner),
                0,
                0,
                "first.key".into(),
                "first.other".into(),
            );
            assert_eq!(first.effective_retry_limit(0, 1, true), Some(2));
            assert_eq!(first.effective_retry_limit(0, 0, true), None);
            assert_eq!(second.effective_retry_limit(0, 1, true), None);
            RELIABLE_CALL_ACCOUNTING
                .with(|accounting| assert_eq!(accounting.lock().stream_resume_after.len(), 2));
        })
        .await;
    }

    #[tokio::test]
    async fn semantic_stream_recovery_permission_is_one_shot_and_exact() {
        let provider = ReliableModelProvider::new("test", Vec::new(), 2, 1);
        let zero_budget = ReliableModelProvider::new("test", Vec::new(), 0, 1);

        scope_reliable_call_accounting(async {
            activate_stream_recovery_after_first_poll(
                Arc::clone(&provider.recovery_owner),
                3,
                4,
                "test.entry".into(),
                "test.entry".into(),
            );
            mark_stream_recovery_semantic_empty();

            assert_eq!(provider.effective_retry_limit(3, 3, true), Some(2));
            assert_eq!(provider.effective_retry_limit(2, 4, true), Some(2));
            assert_eq!(provider.effective_retry_limit(3, 4, true), Some(0));
            assert_eq!(provider.effective_retry_limit(3, 4, true), None);

            activate_stream_recovery_after_first_poll(
                Arc::clone(&zero_budget.recovery_owner),
                5,
                6,
                "test.entry".into(),
                "test.entry".into(),
            );
            mark_stream_recovery_semantic_empty();
            assert_eq!(zero_budget.effective_retry_limit(5, 6, true), None);
            assert!(stream_recovery_was_semantic_empty());

            // Single-candidate stream failure grants one non-stream recovery
            // attempt even with zero budget; the marker is consumed one-shot.
            // Uses a budgeted provider so consumption is observable: granted
            // once as Some(0), then normal budget Some(2) afterwards.
            activate_stream_recovery_after_first_poll(
                Arc::clone(&provider.recovery_owner),
                7,
                8,
                "test.entry".into(),
                "test.entry".into(),
            );
            assert_eq!(provider.effective_retry_limit(7, 8, false), Some(0));
            assert_eq!(provider.effective_retry_limit(7, 8, false), Some(2));

            // Single-candidate + semantic-empty on the same entry merges into
            // one single attempt (semantic-empty wins): granted once, then
            // normal budget — never two recovery attempts.
            activate_stream_recovery_after_first_poll(
                Arc::clone(&provider.recovery_owner),
                9,
                10,
                "test.entry".into(),
                "test.entry".into(),
            );
            mark_stream_recovery_semantic_empty();
            assert_eq!(provider.effective_retry_limit(9, 10, false), Some(0));
            assert_eq!(provider.effective_retry_limit(9, 10, false), Some(2));
            // Both grants are consumed: re-arming the same marker without a
            // fresh permission must skip when another candidate exists.
            activate_stream_recovery_after_first_poll(
                Arc::clone(&provider.recovery_owner),
                9,
                10,
                "test.entry".into(),
                "test.entry".into(),
            );
            assert_eq!(provider.effective_retry_limit(9, 10, true), None);
        })
        .await;
    }

    #[tokio::test]
    async fn image_stream_recovery_permissions_merge_into_one_exact_attempt() {
        for max_retries in [0, 2] {
            for has_other_candidate in [false, true] {
                let provider = ReliableModelProvider::new("test", Vec::new(), max_retries, 1);
                scope_reliable_call_accounting(async {
                    activate_stream_recovery_after_first_poll(
                        Arc::clone(&provider.recovery_owner),
                        3,
                        4,
                        "test.entry".into(),
                        "test.entry".into(),
                    );
                    mark_stream_recovery_semantic_empty();
                    permit_exact_image_recovery();

                    // Other entries keep their normal budget and cannot consume
                    // the recovery permissions belonging to the failed entry.
                    assert_eq!(
                        provider.effective_retry_limit(3, 3, true),
                        Some(max_retries)
                    );
                    assert_eq!(
                        provider.effective_retry_limit(2, 4, true),
                        Some(max_retries)
                    );
                    assert_eq!(
                        provider.effective_retry_limit(3, 4, has_other_candidate),
                        Some(0)
                    );
                    assert_eq!(
                        provider.effective_retry_limit(3, 4, has_other_candidate),
                        if has_other_candidate {
                            None
                        } else {
                            Some(max_retries)
                        }
                    );
                    // Re-arming an identity must not resurrect either grant.
                    activate_stream_recovery_after_first_poll(
                        Arc::clone(&provider.recovery_owner),
                        3,
                        4,
                        "test.entry".into(),
                        "test.entry".into(),
                    );
                    assert_eq!(provider.effective_retry_limit(3, 4, true), None);
                })
                .await;
            }
        }
    }

    #[tokio::test]
    async fn semantic_stream_recovery_skips_only_failed_entry_and_uses_later_candidate() {
        let earlier_chat_calls = Arc::new(AtomicUsize::new(0));
        let failed_stream_calls = Arc::new(AtomicUsize::new(0));
        let failed_chat_calls = Arc::new(AtomicUsize::new(0));
        let later_chat_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "earlier-no-stream".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&earlier_chat_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "earlier failure",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "duplicate-display".into(),
                    Box::new(SemanticEmptyNoChatReplayMock {
                        stream_calls: Arc::clone(&failed_stream_calls),
                        chat_calls: Arc::clone(&failed_chat_calls),
                        chat_result: SemanticRecoveryChatResult::Success,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "duplicate-display".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&later_chat_calls),
                        fail_until_attempt: 0,
                        response: "later response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::TextDelta(chunk)
                    if chunk.delta.is_empty()
                        && chunk.reasoning.as_deref() == Some("reasoning only")
            ));
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::Final
            ));
            mark_stream_recovery_semantic_empty();
            model_provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await;

        assert_eq!(response.unwrap().text.as_deref(), Some("later response"));
        assert_eq!(earlier_chat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(later_chat_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn semantic_stream_recovery_is_bounded_for_empty_and_error_recovery() {
        for chat_result in [
            SemanticRecoveryChatResult::Empty,
            SemanticRecoveryChatResult::Error,
        ] {
            let stream_calls = Arc::new(AtomicUsize::new(0));
            let chat_calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![(
                    "primary".into(),
                    Box::new(SemanticEmptyNoChatReplayMock {
                        stream_calls: Arc::clone(&stream_calls),
                        chat_calls: Arc::clone(&chat_calls),
                        chat_result,
                    }) as Box<dyn ModelProvider>,
                )],
                3,
                1,
            );
            let messages = vec![ChatMessage::user("hello")];

            let result = scope_reliable_call_accounting(async {
                let mut stream = provider.stream_chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                    StreamOptions::new(true),
                );
                assert!(stream.next().await.unwrap().is_ok());
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    StreamEvent::Final
                ));
                mark_stream_recovery_semantic_empty();
                provider
                    .chat(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        "test",
                        Some(0.0),
                    )
                    .await
            })
            .await
            .0;

            assert!(result.is_err());
            assert_eq!(stream_calls.load(Ordering::SeqCst), 1);
            assert_eq!(chat_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn failed_semantic_stream_recovery_advances_to_fallback_budget() {
        let failed_chat_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "failed".into(),
                    Box::new(SemanticEmptyNoChatReplayMock {
                        stream_calls: Arc::new(AtomicUsize::new(0)),
                        chat_calls: Arc::clone(&failed_chat_calls),
                        chat_result: SemanticRecoveryChatResult::Error,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 1,
                        response: "fallback response",
                        error: "temporary fallback failure",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            3,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];

        let response = scope_reliable_call_accounting(async {
            let mut stream = provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            assert!(stream.next().await.unwrap().is_ok());
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::Final
            ));
            mark_stream_recovery_semantic_empty();
            provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await
        .0
        .expect("fallback should recover after one failed semantic recovery");

        assert_eq!(response.text.as_deref(), Some("fallback response"));
        assert_eq!(failed_chat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn router_preserves_exact_stream_recovery_identity() {
        let earlier_chat_calls = Arc::new(AtomicUsize::new(0));
        let failed_stream_calls = Arc::new(AtomicUsize::new(0));
        let failed_chat_calls = Arc::new(AtomicUsize::new(0));
        let later_chat_calls = Arc::new(AtomicUsize::new(0));
        let reliable = ReliableModelProvider::new(
            "inner",
            vec![
                (
                    "duplicate-display".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&earlier_chat_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "earlier failure",
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "duplicate-display".into(),
                    Box::new(StreamErrorNoChatReplayMock {
                        stream_calls: Arc::clone(&failed_stream_calls),
                        chat_calls: Arc::clone(&failed_chat_calls),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "duplicate-display".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&later_chat_calls),
                        fail_until_attempt: 0,
                        response: "later response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let router = RouterModelProvider::new(
            "router",
            vec![(
                "reliable".to_string(),
                Box::new(reliable) as Box<dyn ModelProvider>,
            )],
            vec![(
                "route".to_string(),
                Route {
                    provider_name: "reliable".to_string(),
                    model: "inner-model".to_string(),
                },
            )],
            "inner-model".to_string(),
        );
        let messages = vec![ChatMessage::user("hello")];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = router.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                "hint:route",
                Some(0.0),
                StreamOptions::new(true),
            );
            assert!(stream.next().await.unwrap().is_err());
            router
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    "hint:route",
                    Some(0.0),
                )
                .await
        })
        .await;

        assert_eq!(response.unwrap().text.as_deref(), Some("later response"));
        assert_eq!(earlier_chat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(later_chat_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stream_recovery_keeps_earlier_tool_stream_ineligible_entry_eligible() {
        let earlier = Arc::new(StreamingToolEventMock::new(false));
        let failed_stream_calls = Arc::new(AtomicUsize::new(0));
        let failed_chat_calls = Arc::new(AtomicUsize::new(0));
        let later_chat_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "earlier-no-tool-events".into(),
                    Box::new(Arc::clone(&earlier)) as Box<dyn ModelProvider>,
                ),
                (
                    "failed-tool-stream".into(),
                    Box::new(StreamErrorNoChatReplayMock {
                        stream_calls: Arc::clone(&failed_stream_calls),
                        chat_calls: Arc::clone(&failed_chat_calls),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "later".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&later_chat_calls),
                        fail_until_attempt: 0,
                        response: "later response",
                        error: "unused",
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let messages = vec![ChatMessage::user("hello")];
        let tools = vec![ToolSpec::new(
            "shell",
            "run shell",
            serde_json::json!({"type": "object"}),
        )];

        let (response, _) = scope_reliable_call_accounting(async {
            let mut stream = model_provider.stream_chat(
                ChatRequest {
                    messages: &messages,
                    tools: Some(&tools),
                    thinking_level: None,
                    thinking: None,
                },
                "test",
                Some(0.0),
                StreamOptions::new(true),
            );
            assert!(stream.next().await.unwrap().is_err());
            model_provider
                .chat(
                    ChatRequest {
                        messages: &messages,
                        tools: Some(&tools),
                        thinking_level: None,
                        thinking: None,
                    },
                    "test",
                    Some(0.0),
                )
                .await
        })
        .await;

        assert_eq!(response.unwrap().text.as_deref(), Some("ok"));
        assert_eq!(earlier.stream_calls.load(Ordering::SeqCst), 0);
        assert_eq!(earlier.non_stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(later_chat_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stream_chat_with_system_records_pinned_fallback_on_success() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = reliable_with_streaming_pinned_fallback(
            Arc::clone(&primary_calls),
            StreamingRecordMock::success(Arc::clone(&fallback_calls)),
        );

        let fallback = scope_provider_fallback(async {
            let mut stream = model_provider.stream_chat_with_system(
                Some("system"),
                "hello",
                "model-requested",
                Some(0.0),
                StreamOptions::new(true),
            );

            assert_eq!(stream.next().await.unwrap().unwrap().delta, "streamed");
            assert!(stream.next().await.unwrap().unwrap().is_final);
            take_last_provider_fallback()
        })
        .await
        .expect("successful fallback stream must record fallback info");

        assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert_streaming_fallback_record(fallback);
    }

    // ── stream_chat_with_history failover tests ──────────────────────

    /// Mock model_provider that supports streaming via stream_chat_with_history.
    struct StreamingHistoryMock {
        stream_calls: Arc<AtomicUsize>,
        supports: bool,
    }

    #[async_trait]
    impl ModelProvider for StreamingHistoryMock {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        fn supports_streaming(&self) -> bool {
            self.supports
        }

        fn stream_chat_with_history(
            &self,
            messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> stream::BoxStream<'static, StreamResult<StreamChunk>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            // Echo the number of messages as the delta to verify history was passed through
            let msg_count = messages.len().to_string();
            stream::iter(vec![
                Ok(StreamChunk::delta(msg_count)),
                Ok(StreamChunk::final_chunk()),
            ])
            .boxed()
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for StreamingHistoryMock {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamingHistoryMock"
        }
    }

    #[tokio::test]
    async fn stream_chat_with_history_delegates_to_streaming_provider() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".into(),
                Box::new(StreamingHistoryMock {
                    stream_calls: Arc::clone(&calls),
                    supports: true,
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );

        let messages = vec![
            ChatMessage::system("system"),
            ChatMessage::user("msg1"),
            ChatMessage::assistant("resp1"),
            ChatMessage::user("msg2"),
        ];
        let mut stream = model_provider.stream_chat_with_history(
            &messages,
            "model",
            Some(0.0),
            StreamOptions::new(true),
        );

        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(
            first.delta, "4",
            "should pass all 4 messages to model_provider"
        );
        let second = stream.next().await.unwrap().unwrap();
        assert!(second.is_final);
        assert!(stream.next().await.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stream_chat_with_history_skips_non_streaming_providers() {
        let non_streaming_calls = Arc::new(AtomicUsize::new(0));
        let streaming_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "non-streaming".into(),
                    Box::new(StreamingHistoryMock {
                        stream_calls: Arc::clone(&non_streaming_calls),
                        supports: false,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "streaming".into(),
                    Box::new(StreamingHistoryMock {
                        stream_calls: Arc::clone(&streaming_calls),
                        supports: true,
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let mut stream = model_provider.stream_chat_with_history(
            &messages,
            "model",
            Some(0.0),
            StreamOptions::new(true),
        );

        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first.delta, "1");
        assert_eq!(
            non_streaming_calls.load(Ordering::SeqCst),
            0,
            "non-streaming model_provider should be skipped"
        );
        assert_eq!(
            streaming_calls.load(Ordering::SeqCst),
            1,
            "streaming model_provider should be used"
        );
    }

    #[tokio::test]
    async fn stream_chat_with_history_skips_cooled_down_provider() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let model_provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new(
                    "primary",
                    "openai.work",
                    Box::new(StreamingHistoryMock {
                        stream_calls: Arc::clone(&primary_calls),
                        supports: true,
                    }) as Box<dyn ModelProvider>,
                ),
                ReliableModelProviderEntry::new(
                    "fallback",
                    "anthropic.work",
                    Box::new(StreamingHistoryMock {
                        stream_calls: Arc::clone(&fallback_calls),
                        supports: true,
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let err = anyhow::Error::msg("429 Too Many Requests, Retry-After: 30");
        model_provider.set_rate_limit_cooldown("openai.work", &err);

        let messages = vec![ChatMessage::user("hello")];
        let mut stream = model_provider.stream_chat_with_history(
            &messages,
            "model",
            Some(0.0),
            StreamOptions::new(true),
        );

        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first.delta, "1");
        assert_eq!(
            primary_calls.load(Ordering::SeqCst),
            0,
            "cooled-down streaming provider should be skipped"
        );
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stream_chat_with_history_records_pinned_fallback_on_success() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = reliable_with_streaming_pinned_fallback(
            Arc::clone(&primary_calls),
            StreamingRecordMock::success(Arc::clone(&fallback_calls)),
        );

        let messages = vec![ChatMessage::user("hello")];
        let fallback = scope_provider_fallback(async {
            let mut stream = model_provider.stream_chat_with_history(
                &messages,
                "model-requested",
                Some(0.0),
                StreamOptions::new(true),
            );

            assert_eq!(stream.next().await.unwrap().unwrap().delta, "streamed");
            assert!(stream.next().await.unwrap().unwrap().is_final);
            take_last_provider_fallback()
        })
        .await
        .expect("successful fallback stream must record fallback info");

        assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert_streaming_fallback_record(fallback);
    }

    #[tokio::test]
    async fn stream_chat_with_history_errors_when_no_provider_supports_streaming() {
        let model_provider = ReliableModelProvider::new(
            "test",
            vec![(
                "non-streaming".into(),
                Box::new(StreamingHistoryMock {
                    stream_calls: Arc::new(AtomicUsize::new(0)),
                    supports: false,
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );

        let messages = vec![ChatMessage::user("hello")];
        let mut stream = model_provider.stream_chat_with_history(
            &messages,
            "model",
            Some(0.0),
            StreamOptions::new(true),
        );

        let first = stream.next().await.unwrap();
        let err = first.expect_err("should fail when no model_provider supports streaming");
        assert!(
            err.to_string()
                .contains("No model_provider supports streaming"),
            "unexpected error: {err}"
        );
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn fallback_records_provider_fallback_info() {
        scope_provider_fallback(async {
            let model_provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "broken".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::new(AtomicUsize::new(0)),
                            fail_until_attempt: 99, // always fail
                            response: "unused",
                            error: "401 Unauthorized",
                        }),
                    ),
                    (
                        "working".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::new(AtomicUsize::new(0)),
                            fail_until_attempt: 0,
                            response: "hello from working",
                            error: "unused",
                        }),
                    ),
                ],
                2,
                1,
            );

            let resp = model_provider
                .simple_chat("hi", "test-model", Some(0.0))
                .await
                .unwrap();
            assert_eq!(resp, "hello from working");

            let fb = take_last_provider_fallback();
            assert!(fb.is_some(), "fallback info should be recorded");
            let fb = fb.unwrap();
            assert_eq!(fb.requested_provider, "broken");
            assert_eq!(fb.actual_provider, "working");
            assert_eq!(fb.actual_model, "test-model");

            // Second take should be None.
            assert!(take_last_provider_fallback().is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn later_primary_success_clears_stale_fallback_attribution() {
        scope_provider_fallback(async {
            let primary_calls = Arc::new(AtomicUsize::new(0));
            let backup_calls = Arc::new(AtomicUsize::new(0));
            let model_provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "primary".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::clone(&primary_calls),
                            fail_until_attempt: 1,
                            response: "final primary response",
                            error: "503 Service Unavailable",
                        }),
                    ),
                    (
                        "backup".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::clone(&backup_calls),
                            fail_until_attempt: 0,
                            response: "tool-call response",
                            error: "unused",
                        }),
                    ),
                ],
                0,
                1,
            );

            assert_eq!(
                model_provider
                    .simple_chat("first", "test-model", Some(0.0))
                    .await
                    .expect("fallback recovers the first request"),
                "tool-call response"
            );
            assert_eq!(
                model_provider
                    .simple_chat("second", "test-model", Some(0.0))
                    .await
                    .expect("primary recovers for the second request"),
                "final primary response"
            );
            assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
            assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
            assert!(
                take_last_provider_fallback().is_none(),
                "the final primary request must clear fallback attribution"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn retry_on_same_candidate_does_not_record_fallback_info() {
        scope_provider_fallback(async {
            let calls = Arc::new(AtomicUsize::new(0));
            let model_provider = ReliableModelProvider::new(
                "test",
                vec![(
                    "primary".into(),
                    Box::new(MockModelProvider {
                        calls: Arc::clone(&calls),
                        fail_until_attempt: 1,
                        response: "recovered on retry",
                        error: "503 Service Unavailable",
                    }),
                )],
                1,
                1,
            );

            let response = model_provider
                .simple_chat("hi", "test-model", Some(0.0))
                .await
                .expect("same candidate retry recovers");

            assert_eq!(response, "recovered on retry");
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert!(
                take_last_provider_fallback().is_none(),
                "retrying the exact candidate must not be reported as fallback"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn later_duplicate_candidate_records_fallback_info() {
        scope_provider_fallback(async {
            let model_provider = ReliableModelProvider::new(
                "test",
                vec![
                    (
                        "duplicate".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::new(AtomicUsize::new(0)),
                            fail_until_attempt: usize::MAX,
                            response: "unused",
                            error: "503 Service Unavailable",
                        }),
                    ),
                    (
                        "duplicate".into(),
                        Box::new(MockModelProvider {
                            calls: Arc::new(AtomicUsize::new(0)),
                            fail_until_attempt: 0,
                            response: "recovered on later duplicate",
                            error: "unused",
                        }),
                    ),
                ],
                0,
                1,
            );

            let response = model_provider
                .simple_chat("hi", "test-model", Some(0.0))
                .await
                .expect("later duplicate candidate recovers");

            assert_eq!(response, "recovered on later duplicate");
            let fallback = take_last_provider_fallback()
                .expect("later configured candidate must be reported as fallback");
            assert_eq!(fallback.requested_provider, "duplicate");
            assert_eq!(fallback.actual_provider, "duplicate");
            assert_eq!(fallback.requested_model, "test-model");
            assert_eq!(fallback.actual_model, "test-model");
        })
        .await;
    }

    // Vision must be safe for every provider the request can reach. Unlike
    // native tools, a fallback cannot recover after receiving an unsupported
    // image payload, so mixed chains report non-vision at the outer gate.
    #[test]
    fn supports_vision_requires_every_fallback_to_support_images() {
        struct VisionMock(bool);

        #[async_trait]
        impl ModelProvider for VisionMock {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok(String::new())
            }

            fn supports_vision(&self) -> bool {
                self.0
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for VisionMock {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "VisionMock"
            }
        }

        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(VisionMock(false)) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(VisionMock(true)) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );

        assert!(
            !provider.supports_vision(),
            "ReliableModelProvider with non-vision primary must report supports_vision()=false even when a fallback supports vision"
        );

        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(VisionMock(true)) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(VisionMock(false)) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );

        assert!(
            !provider.supports_vision(),
            "a text-only fallback makes the effective chain non-vision even when the primary supports images"
        );

        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(VisionMock(true)) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(VisionMock(true)) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        assert!(provider.supports_vision());
    }

    #[tokio::test]
    async fn capabilities_ignore_candidates_excluded_by_turn_policy() {
        struct CapabilityMock {
            vision: bool,
            native_tools: bool,
            streaming: bool,
            streaming_tool_events: bool,
        }

        #[async_trait]
        impl ModelProvider for CapabilityMock {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok(String::new())
            }

            fn supports_vision(&self) -> bool {
                self.vision
            }

            fn supports_native_tools(&self) -> bool {
                self.native_tools
            }

            fn supports_streaming(&self) -> bool {
                self.streaming
            }

            fn supports_streaming_tool_events(&self) -> bool {
                self.streaming_tool_events
            }
        }

        impl ::zeroclaw_api::attribution::Attributable for CapabilityMock {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }

            fn alias(&self) -> &str {
                "CapabilityMock"
            }
        }

        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "custom.local".into(),
                    Box::new(CapabilityMock {
                        vision: true,
                        native_tools: true,
                        streaming: false,
                        streaming_tool_events: false,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "custom.cloud".into(),
                    Box::new(CapabilityMock {
                        vision: false,
                        native_tools: false,
                        streaming: true,
                        streaming_tool_events: true,
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );

        let allowed = Arc::new(HashSet::from(["custom.local".to_string()]));
        scope_provider_attempt_allowlist(Some(allowed), async {
            assert!(provider.supports_vision());
            assert!(provider.supports_native_tools());
            assert!(!provider.supports_streaming());
            assert!(!provider.supports_streaming_tool_events());
            assert!(provider.capabilities_for_model("model").vision);
            assert!(provider.capabilities_for_model("model").native_tool_calling);
            assert_eq!(provider.vision_limited_by("model"), None);
        })
        .await;
    }

    // `vision_limited_by` names the entry an error site should blame for a
    // non-vision aggregate, so an operator debugging "does not support
    // vision" sees which configured entry is actually responsible instead of
    // always seeing the primary.
    #[test]
    fn vision_limited_by_names_the_non_vision_fallback() {
        struct VisionMock(bool);

        #[async_trait]
        impl ModelProvider for VisionMock {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok(String::new())
            }

            fn supports_vision(&self) -> bool {
                self.0
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for VisionMock {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "VisionMock"
            }
        }

        // Vision-capable primary, non-vision fallback: the fallback is named.
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "zai.default".into(),
                    Box::new(VisionMock(true)) as Box<dyn ModelProvider>,
                ),
                (
                    "lmstudio.default".into(),
                    Box::new(VisionMock(false)) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        assert_eq!(
            provider.vision_limited_by("requested-model"),
            Some("lmstudio.default".to_string()),
            "the non-vision fallback entry must be named as the limiter"
        );

        // Routing may deliberately share cooldown state across distinct
        // configured candidates. Diagnostics must name the candidate the
        // operator configured, not the internal cooldown bucket it shares.
        let provider = ReliableModelProvider::new_with_entries(
            "test",
            vec![
                ReliableModelProviderEntry::new_with_candidate(
                    "primary display",
                    "shared-cooldown",
                    "zai.primary",
                    Box::new(VisionMock(true)),
                ),
                ReliableModelProviderEntry::new_with_candidate(
                    "fallback display",
                    "shared-cooldown",
                    "lmstudio.fallback",
                    Box::new(VisionMock(false)),
                ),
            ],
            0,
            0,
        );
        assert_eq!(
            provider.vision_limited_by("requested-model"),
            Some("lmstudio.fallback".to_string()),
            "the configured candidate identity must not be replaced by its cooldown bucket"
        );

        // Every entry supports vision: nothing limits it.
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "zai.default".into(),
                    Box::new(VisionMock(true)) as Box<dyn ModelProvider>,
                ),
                (
                    "lmstudio.default".into(),
                    Box::new(VisionMock(true)) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        assert_eq!(
            provider.vision_limited_by("requested-model"),
            None,
            "an all-vision chain has no limiter to name"
        );

        // Non-vision primary with no fallback to blame: `None`, not the
        // primary's own name, so the caller keeps the ordinary
        // "this model_provider" wording instead of mislabeling the primary
        // as a fallback.
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "lmstudio.default".into(),
                Box::new(VisionMock(false)) as Box<dyn ModelProvider>,
            )],
            0,
            0,
        );
        assert_eq!(
            provider.vision_limited_by("requested-model"),
            None,
            "a lone non-vision primary must not be reported as a fallback"
        );
    }

    #[tokio::test]
    async fn model_capability_rejects_images_before_text_only_fallback_dispatch() {
        struct VisionDispatchMock {
            vision: bool,
            fail: bool,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ModelProvider for VisionDispatchMock {
            fn capabilities(&self) -> crate::traits::ProviderCapabilities {
                crate::traits::ProviderCapabilities {
                    vision: self.vision,
                    ..Default::default()
                }
            }

            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail {
                    anyhow::bail!("503 unavailable");
                }
                Ok("fallback".to_string())
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for VisionDispatchMock {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "VisionDispatchMock"
            }
        }

        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(VisionDispatchMock {
                        vision: true,
                        fail: true,
                        calls: Arc::clone(&primary_calls),
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(VisionDispatchMock {
                        vision: false,
                        fail: false,
                        calls: Arc::clone(&fallback_calls),
                    }),
                ),
            ],
            0,
            1,
        );

        assert!(
            !provider.capabilities_for_model("requested-model").vision,
            "the pre-dispatch gate must account for the text-only fallback"
        );
        assert_eq!(
            provider
                .simple_chat("hello", "requested-model", None)
                .await
                .expect("fallback succeeds"),
            "fallback"
        );
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fallback_calls.load(Ordering::SeqCst),
            1,
            "the text-only provider is an actual reachable dispatch target"
        );
    }

    #[test]
    fn capabilities_vision_matches_supports_vision_on_final_wrapped_reliable() {
        // Regression: the final wrapped ReliableModelProvider must report the SAME
        // `vision` on `capabilities().vision` and `supports_vision()`. Wrap the
        // config `vision` decorator forcing vision ON over a non-vision inner; the
        // outer surface must reflect it on BOTH accessors. Before `capabilities()`
        // delegated to the primary, the outer returned the trait default
        // (vision=false) and disagreed with the delegated `supports_vision()`.
        struct PlainMock;
        #[async_trait]
        impl ModelProvider for PlainMock {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok(String::new())
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for PlainMock {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "PlainMock"
            }
        }

        let inner = crate::vision_override::VisionOverrideProvider::new(
            Box::new(PlainMock) as Box<dyn ModelProvider>,
            true,
        );
        let provider = ReliableModelProvider::new(
            "test",
            vec![("primary".into(), Box::new(inner) as Box<dyn ModelProvider>)],
            0,
            0,
        );
        assert!(provider.supports_vision());
        assert!(
            provider.capabilities().vision,
            "outer capabilities().vision must match the delegated supports_vision()"
        );
        assert_eq!(provider.capabilities().vision, provider.supports_vision());
    }

    #[tokio::test]
    async fn reliable_wrapper_exposes_inner_provider_attribution() {
        use crate::ProviderDispatch;
        use std::sync::Arc;
        use zeroclaw_api::attribution::Attributable;

        let inner_mock = MockModelProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            fail_until_attempt: 0,
            response: "ok",
            error: "",
        };
        let inner_role = inner_mock.role();
        let inner_alias = inner_mock.alias().to_string();

        let reliable = ReliableModelProvider::new(
            "wrapped-alias",
            vec![("primary".into(), Box::new(inner_mock))],
            0,
            0,
        );
        // The wrapper must report the inner provider's role/alias,
        // not its own.
        assert_eq!(reliable.role(), inner_role, "wrapper must delegate role()",);
        assert_eq!(
            reliable.alias(),
            inner_alias,
            "wrapper must delegate alias()",
        );

        // End-to-end through ProviderDispatch: the captured event
        // must report the inner provider's `model_provider_type`,
        // never `reliable`.
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let reliable: Arc<dyn ModelProvider> = Arc::new(reliable);
        let dispatch = ProviderDispatch::new(reliable);
        let req = ChatRequest {
            messages: &[],
            tools: None,
            thinking_level: None,
            thinking: None,
        };
        let _ = dispatch.chat(req, "m", None).await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut found_type: Option<String> = None;
        while found_type.is_none() && std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    if let Some(zc) = value.get("zeroclaw")
                        && let Some(t) = zc.get("model_provider_type").and_then(|v| v.as_str())
                    {
                        found_type = Some(t.to_string());
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_elapsed) => {}
            }
        }
        assert_ne!(
            found_type.as_deref(),
            Some("reliable"),
            "ReliableModelProvider must not surface as model_provider_type=reliable",
        );
        zeroclaw_log::clear_broadcast_hook();
    }
}

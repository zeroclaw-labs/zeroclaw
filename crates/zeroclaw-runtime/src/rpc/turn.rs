//! Shared turn execution. Single source of truth for spawn-drain-cancel.

use crate::agent::agent::{
    Agent, NativeStreamedTurnSuccess, StreamedTurnError, StreamedTurnSuccess, TurnEvent,
};
use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
use crate::agent::loop_::is_tool_loop_cancelled;
use crate::rpc::types::{ProviderUsageTotals, TurnUsageTotals};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use zeroclaw_api::model_provider::ConversationMessage;
use zeroclaw_infra::session_backend::{SessionBackend, SessionPromptTurn};
use zeroclaw_providers::turn_accounting::UsageFold;

pub enum TurnOutcome {
    Completed {
        text: String,
        messages: Vec<ConversationMessage>,
        safeguard_fallback: Option<zeroclaw_providers::SafeguardFallbackNotice>,
        /// Capacity and trim budget of the route that served the final call.
        /// `None` when no call was served (for example a cache hit).
        final_context_limits: Option<zeroclaw_config::schema::ResolvedContextLimits>,
    },
    Cancelled {
        partial_text: String,
        messages: Vec<ConversationMessage>,
    },
}

#[derive(Debug)]
pub enum TurnError {
    Panicked(String),
    AgentError(String),
    TerminalCompletion {
        diagnostic: String,
        user_message: String,
    },
    /// The turn's caller was refused on the Agent guard the turn would have
    /// run under, so the turn never started.
    Refused(TurnRefusal),
}

/// Why a turn's caller may not run it, as the JSON-RPC error it receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRefusal {
    pub code: i32,
    pub message: String,
}

impl std::fmt::Display for TurnRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TurnRefusal {}

/// Judges a turn's caller on the Agent guard the turn runs under, after the
/// last wait before the turn, and applies the caller's tool posture to that
/// Agent. A refusal stops the turn before it touches the Agent.
pub type TurnAdmission = Box<dyn FnOnce(&mut Agent) -> Result<(), TurnRefusal> + Send>;

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Panicked(msg) => write!(f, "Turn task panicked: {msg}"),
            Self::AgentError(msg) => write!(f, "Agent turn failed: {msg}"),
            Self::TerminalCompletion { diagnostic, .. } => {
                write!(f, "Agent turn failed: {diagnostic}")
            }
            Self::Refused(refusal) => write!(f, "Turn refused: {refusal}"),
        }
    }
}

impl std::error::Error for TurnError {}

impl TurnError {
    /// Localized text is carried only for a client-delivery boundary. Display
    /// remains the stable diagnostic form used by logs and durable audit rows.
    pub fn user_message(&self) -> Option<&str> {
        match self {
            Self::TerminalCompletion { user_message, .. } => Some(user_message),
            Self::Panicked(_) | Self::AgentError(_) | Self::Refused(_) => None,
        }
    }
}

/// Attribution fields attached to the tracing span for the duration of a turn.
/// All fields appear on every `record!()` emitted inside the turn.
#[derive(Clone, Default)]
pub struct TurnAttribution {
    pub session_key: Option<String>,
    /// Caller-visible session ID, distinct from a namespaced storage key.
    pub session_id: Option<String>,
    pub agent_alias: String,
    pub model_provider: String,
    pub model: String,
    pub channel: &'static str,
    /// Minted only by the native local RPC connection for transient UI delivery.
    pub local_file_diffs: bool,
}

pub(super) fn chat_session_key(session_id: &str) -> String {
    format!("rpc_{session_id}")
}

/// Install both identities only while the primary worker is being polled.
fn scope_primary_session<F: Future>(
    session_key: Option<String>,
    session_id: Option<String>,
    turn: F,
) -> impl Future<Output = F::Output> {
    zeroclaw_api::TOOL_LOOP_SESSION_ID.scope(
        session_id,
        crate::agent::loop_::scope_session_key(session_key, turn),
    )
}

pub(super) fn scope_goal_session<F: Future>(
    session_id: &str,
    turn: F,
) -> impl Future<Output = F::Output> + use<F> {
    scope_primary_session(
        Some(chat_session_key(session_id)),
        Some(session_id.to_owned()),
        turn,
    )
}

/// Durable attachment capability captured when the primary Chat turn is admitted.
/// The backend and its admitted owner travel together; neither may be resolved
/// again after asynchronous turn preparation, which could adopt a successor.
pub struct SessionPromptAdmission {
    pub backend: Arc<dyn SessionBackend>,
    pub owner: zeroclaw_infra::session_backend::SessionPromptOwner,
}

pub async fn execute_turn<F, Fut>(
    agent: Arc<Mutex<Agent>>,
    prompt: String,
    cancel: CancellationToken,
    attribution: TurnAttribution,
    cost_context: Option<ToolLoopCostTrackingContext>,
    session_prompts: Option<SessionPromptAdmission>,
    connection_activity: Option<crate::rpc::ConnectionActivity>,
    steering_rx: Option<mpsc::Receiver<crate::agent::SteeringInput>>,
    admission: Option<TurnAdmission>,
    on_event: F,
) -> Result<TurnOutcome, TurnError>
where
    F: Fn(TurnEvent) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    execute_turn_prepared(
        agent,
        prompt,
        cancel,
        attribution,
        cost_context,
        session_prompts,
        connection_activity,
        steering_rx,
        admission,
        (|guard| async { Ok(guard) }, on_event),
    )
    .await
}

pub async fn execute_turn_prepared<F, Fut, P, Prep>(
    agent: Arc<Mutex<Agent>>,
    prompt: String,
    cancel: CancellationToken,
    attribution: TurnAttribution,
    cost_context: Option<ToolLoopCostTrackingContext>,
    session_prompts: Option<SessionPromptAdmission>,
    connection_activity: Option<crate::rpc::ConnectionActivity>,
    steering_rx: Option<mpsc::Receiver<crate::agent::SteeringInput>>,
    admission: Option<TurnAdmission>,
    callbacks: (P, F),
) -> Result<TurnOutcome, TurnError>
where
    F: Fn(TurnEvent) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
    P: FnOnce(tokio::sync::OwnedMutexGuard<Agent>) -> Prep + Send + 'static,
    Prep: std::future::Future<Output = Result<tokio::sync::OwnedMutexGuard<Agent>, StreamedTurnError>>
        + Send,
{
    let (prepare, on_event) = callbacks;
    execute_turn_prepared_with_native_reply_occurrence(
        agent,
        prompt,
        cancel,
        attribution,
        cost_context,
        session_prompts,
        connection_activity,
        steering_rx,
        admission,
        (
            move |guard| async move { prepare(guard).await.map(|guard| (guard, None)) },
            on_event,
        ),
    )
    .await
    .map(|(outcome, _)| outcome)
}

pub(crate) async fn execute_turn_prepared_with_native_reply_occurrence<F, Fut, P, Prep>(
    agent: Arc<Mutex<Agent>>,
    prompt: String,
    cancel: CancellationToken,
    attribution: TurnAttribution,
    cost_context: Option<ToolLoopCostTrackingContext>,
    session_prompts: Option<SessionPromptAdmission>,
    connection_activity: Option<crate::rpc::ConnectionActivity>,
    steering_rx: Option<mpsc::Receiver<crate::agent::SteeringInput>>,
    admission: Option<TurnAdmission>,
    callbacks: (P, F),
) -> Result<(TurnOutcome, Option<String>), TurnError>
where
    F: Fn(TurnEvent) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
    P: FnOnce(tokio::sync::OwnedMutexGuard<Agent>) -> Prep + Send + 'static,
    Prep: std::future::Future<
            Output = Result<
                (tokio::sync::OwnedMutexGuard<Agent>, Option<String>),
                StreamedTurnError,
            >,
        > + Send,
{
    let (prepare, on_event) = callbacks;
    let (event_tx, mut event_rx) = mpsc::channel::<TurnEvent>(64);
    let cancel_clone = cancel.clone();
    let session_key = attribution.session_key.clone();
    let session_id = attribution.session_id;
    // The caller captures this before loading attachments. Resolving it here
    // could adopt a replacement owner after deletion during turn preparation.
    if session_prompts.as_ref().is_some_and(|admitted| {
        !session_key
            .as_deref()
            .is_some_and(|key| admitted.owner.belongs_to(key))
    }) {
        return Err(TurnError::AgentError(
            "invalid session prompt admission".to_owned(),
        ));
    }
    let local_file_diffs = attribution.local_file_diffs;

    let turn_handle = zeroclaw_spawn::spawn!(async move {
        // Held inside the task body so the connection stays counted until this
        // task's future is actually dropped. An abort requested by the caller
        // only schedules that drop; provider and tool cleanup still runs after
        // it, and the reload drain must not read zero while it does.
        let _connection_activity = connection_activity;
        let mut steering_rx = steering_rx;
        let guard = agent.lock_owned().await;
        let (mut guard, reply_occurrence) = prepare(guard).await?;
        // Judged on this guard, with no await before the turn starts under
        // it: every earlier check predates at least this lock wait.
        if let Some(admit) = admission
            && let Err(refusal) = admit(&mut guard)
        {
            return Err(StreamedTurnError {
                error: anyhow::Error::new(refusal),
                committed_response: String::new(),
                new_messages: Vec::new(),
            });
        }
        let session_prompt_tools_allowed = session_prompts.is_some();
        let session_prompt_budget = if session_prompt_tools_allowed {
            Some(
                zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                    .sync_scope(true, || guard.session_prompt_budget())
                    .map_err(|error| StreamedTurnError {
                        error,
                        committed_response: String::new(),
                        new_messages: Vec::new(),
                    })?,
            )
        } else {
            None
        };
        let context = session_prompts.map(|admitted| SessionPromptTurn {
            backend: admitted.backend,
            owner: Some(admitted.owner),
            budget: session_prompt_budget,
        });
        let turn = scope_primary_session(attribution.session_key, session_id, async move {
            use ::zeroclaw_log::Instrument as _;
            let span = ::zeroclaw_log::info_span!(
                target: "zeroclaw_log_internal_scope",
                "zeroclaw_scope",
                session_key = %session_key.as_deref().unwrap_or(""),
                agent_alias = %attribution.agent_alias,
                model_provider = %attribution.model_provider,
                model = %attribution.model,
                channel = %attribution.channel,
            );
            zeroclaw_api::local_file_diff::LOCAL_FILE_DIFFS_ALLOWED
                .scope(
                    local_file_diffs,
                    TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                        cost_context,
                        guard
                            .turn_streamed_for_bridge_with_native_reply_occurrence(
                                &prompt,
                                event_tx,
                                Some(cancel_clone),
                                steering_rx.as_mut(),
                                reply_occurrence,
                            )
                            .instrument(span),
                    ),
                )
                .await
        });
        SessionPromptTurn::scope(session_prompt_tools_allowed, context, turn).await
    });

    let mut turn_handle_guard = TurnHandleGuard(Some(turn_handle));

    let mut accumulated_text = String::new();

    let drain =
        drain_until_done_or_cancelled(&mut event_rx, &cancel, &mut accumulated_text, &on_event)
            .await;

    match drain {
        DrainOutcome::Completed => {
            let joined = {
                let handle = turn_handle_guard.handle()?;
                handle
                    .await
                    .map_err(|e| TurnError::Panicked(format!("{e}")))?
            };
            outcome_from_task_result(joined, accumulated_text)
        }
        DrainOutcome::ExplicitCancel => {
            let graced = {
                let handle = turn_handle_guard.handle()?;
                join_with_draining_grace(
                    handle,
                    &mut event_rx,
                    &mut accumulated_text,
                    &on_event,
                    CANCEL_GRACE,
                )
                .await
            };
            match graced {
                Some(joined) => outcome_from_task_result(
                    joined.map_err(|e| TurnError::Panicked(format!("cancelled turn join: {e}")))?,
                    accumulated_text,
                ),
                None => {
                    let handle = turn_handle_guard.handle()?;
                    handle.abort();
                    // Joined through the guard rather than a moved-out handle:
                    // if this future is dropped while the abort is still being
                    // processed, the guard aborts what it still owns instead of
                    // leaving a detached task behind.
                    let _ = handle.await;
                    Ok((
                        TurnOutcome::Cancelled {
                            partial_text: accumulated_text,
                            messages: Vec::new(),
                        },
                        None,
                    ))
                }
            }
        }
    }
}

type TurnJoinHandle = tokio::task::JoinHandle<Result<NativeStreamedTurnSuccess, StreamedTurnError>>;

/// Owner of the spawned turn task for the whole lifetime of
/// [`execute_turn`].
///
/// The handle is never moved out. Awaiting a moved-out handle detaches the
/// turn task when the awaiting future is dropped, and a dropped prompt is
/// exactly what a forced listener teardown produces, so the task would keep
/// running with nobody holding it. Borrowing the handle out of the guard keeps
/// [`Drop`] able to abort it on every exit path.
struct TurnHandleGuard(Option<TurnJoinHandle>);

impl TurnHandleGuard {
    fn handle(&mut self) -> Result<&mut TurnJoinHandle, TurnError> {
        self.0.as_mut().ok_or_else(|| {
            TurnError::Panicked("turn task handle missing from its owner".to_string())
        })
    }
}

impl Drop for TurnHandleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// After `drain_until_done_or_cancelled` returns `ExplicitCancel`, keep
/// draining `event_rx` for up to `grace` while racing the turn task instead
/// of only awaiting it: the cooperative unwind can synthesize one event per
/// still-pending tool call, and a batch larger than the channel capacity
/// blocks the task's send once nobody is reading. An un-drained queue
/// therefore starves the task of the very grace period meant to let it
/// commit its trimmed history, and every grace window times out into a hard
/// abort that loses the writeback this repair depends on.
///
/// Returns the joined task result if it finishes within `grace`, or `None`
/// if the grace period elapsed (the caller must abort the handle).
///
/// `on_event` delivery is bounded by the *remaining* grace, not left to run
/// unbounded: `select!` only polls its `sleep` branch between chosen-branch
/// polls, so an `on_event` call that itself awaits (e.g. an RPC callback
/// blocked on a full outbound queue with no reader) would otherwise keep the
/// timer from ever firing and defeat the grace deadline entirely.
async fn join_with_draining_grace<T, F, Fut>(
    turn_handle: &mut tokio::task::JoinHandle<T>,
    event_rx: &mut mpsc::Receiver<TurnEvent>,
    accumulated: &mut String,
    on_event: &F,
    grace: std::time::Duration,
) -> Option<Result<T, tokio::task::JoinError>>
where
    F: Fn(TurnEvent) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let deadline = tokio::time::Instant::now() + grace;
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    let mut event_rx_closed = false;
    loop {
        tokio::select! {
            biased;
            joined = &mut *turn_handle => {
                // The task can finish while events it already sent are
                // still sitting in the channel buffer (a bounded send only
                // needs buffer space, not a live reader). `biased` gives the
                // join priority over drain on a tied poll, so without this
                // the last few buffered events would never reach `on_event`
                // even though the task committed successfully. The task has
                // already finished here, so a stuck callback must not block
                // this return: bound each delivery and stop draining (but
                // still report the join) once the deadline is reached.
                while let Ok(event) = event_rx.try_recv() {
                    if let TurnEvent::Chunk { ref delta } | TurnEvent::NativeReplyChunk { ref delta, .. } = event {
                        accumulated.push_str(delta);
                    }
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if tokio::time::timeout(remaining, on_event(event)).await.is_err() {
                        break;
                    }
                }
                return Some(joined);
            }
            maybe_event = event_rx.recv(), if !event_rx_closed => {
                match maybe_event {
                    Some(event) => {
                        if let TurnEvent::Chunk { ref delta } | TurnEvent::NativeReplyChunk { ref delta, .. } = event {
                            accumulated.push_str(delta);
                        }
                        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                        if tokio::time::timeout(remaining, on_event(event)).await.is_err() {
                            return None;
                        }
                    }
                    None => event_rx_closed = true,
                }
            }
            () = &mut sleep => return None,
        }
    }
}

/// Grace window allowing a cancelled turn task to commit its cooperative
/// unwind (synthesized tool results + `[interrupted]` message) into the agent
/// history before the dispatch path falls back to a hard abort.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Map a finished turn task into a [`TurnOutcome`]. A successful turn yields
/// `Completed`; a cooperative cancel yields `Cancelled` carrying the messages
/// the task committed so persistence never depends on the abort/commit race.
fn outcome_from_task_result(
    joined: Result<NativeStreamedTurnSuccess, StreamedTurnError>,
    accumulated_text: String,
) -> Result<(TurnOutcome, Option<String>), TurnError> {
    match joined {
        Ok(NativeStreamedTurnSuccess {
            turn:
                StreamedTurnSuccess {
                    response,
                    new_messages,
                    safeguard_fallback,
                    final_context_limits,
                    ..
                },
            reply_occurrence,
        }) => Ok((
            TurnOutcome::Completed {
                text: response,
                messages: new_messages,
                safeguard_fallback,
                final_context_limits,
            },
            reply_occurrence,
        )),
        Err(StreamedTurnError {
            error,
            committed_response,
            new_messages,
        }) if is_tool_loop_cancelled(&error) => Ok((
            TurnOutcome::Cancelled {
                partial_text: if committed_response.is_empty() {
                    accumulated_text
                } else {
                    committed_response
                },
                messages: new_messages,
            },
            None,
        )),
        Err(StreamedTurnError { error, .. }) => {
            let error = match error.downcast::<TurnRefusal>() {
                Ok(refusal) => return Err(TurnError::Refused(refusal)),
                Err(error) => error,
            };
            if let Some(user_message) =
                crate::agent::terminal_completion_error_message(&error, None)
            {
                return Err(TurnError::TerminalCompletion {
                    diagnostic: safe_turn_diagnostic(&error),
                    user_message,
                });
            }
            Err(TurnError::AgentError(safe_turn_diagnostic(&error)))
        }
    }
}

/// Scrub the diagnostic shared by logs, turn-completion events, and RPC errors.
fn safe_turn_diagnostic(error: &anyhow::Error) -> String {
    crate::security::scrub(&crate::agent::loop_::scrub_credentials(&error.to_string()))
}

/// Why [`drain_until_done_or_cancelled`] returned. `ExplicitCancel` is an
/// outside fire (client RPC, reaper, session removal) that reached the drain.
/// There is no self-firing idle exit: a live turn falls silent for the whole
/// duration of a tool call, so silence is never treated as a stall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainOutcome {
    Completed,
    ExplicitCancel,
}

async fn drain_until_done_or_cancelled<F, Fut>(
    event_rx: &mut mpsc::Receiver<TurnEvent>,
    cancel: &CancellationToken,
    accumulated: &mut String,
    on_event: &F,
) -> DrainOutcome
where
    F: Fn(TurnEvent) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    loop {
        if cancel.is_cancelled() {
            return DrainOutcome::ExplicitCancel;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return DrainOutcome::ExplicitCancel,
            maybe_event = event_rx.recv() => {
                match maybe_event {
                    Some(event) => {
                        if let TurnEvent::Chunk { ref delta } | TurnEvent::NativeReplyChunk { ref delta, .. } = event {
                            accumulated.push_str(delta);
                        }
                        on_event(event).await;
                    }
                    None => return DrainOutcome::Completed,
                }
            }
        }
    }
}

/// Per-turn fold of `TurnEvent::Usage` into the totals carried on
/// `TurnComplete`. Backed by [`UsageFold`] so RPC and gateway paths share the
/// exact same billing accumulation and accepted-serving snapshot rules.
#[derive(Debug, Default)]
pub(crate) struct TurnUsageFold {
    inner: UsageFold,
}

impl TurnUsageFold {
    pub(crate) fn apply(&mut self, event: &TurnEvent) {
        self.inner.apply_ref(event);
    }

    /// Build the wire totals. `final_limits` is the serving route's resolved
    /// limits and wins over the last accepted usage event's; `None` when no
    /// usage event arrived and no route served the turn.
    pub(crate) fn totals(
        &self,
        final_limits: Option<zeroclaw_config::schema::ResolvedContextLimits>,
    ) -> Option<TurnUsageTotals> {
        if !self.inner.saw_usage() && final_limits.is_none() {
            return None;
        }
        let entries = self.inner.sorted_entries();
        let cost_usd = UsageFold::total_cost_usd(&entries);
        let tokens_used = self.inner.total_tokens();
        let usage_by_provider = entries
            .into_iter()
            .map(|entry| ProviderUsageTotals {
                provider_ref: entry.provider_ref,
                model: entry.model,
                input_tokens: entry.input_tokens,
                output_tokens: entry.output_tokens,
                cached_input_tokens: entry.cached_input_tokens,
                cost_usd: entry.cost_usd,
            })
            .collect();
        let (max_context_tokens, model_context_window) = match final_limits {
            Some(limits) => (
                Some(limits.context_token_budget as u64),
                limits.configured_model_context_window().map(|w| w as u64),
            ),
            None => (
                self.inner.last_context_token_budget,
                self.inner.last_model_context_window,
            ),
        };
        Some(TurnUsageTotals {
            input_tokens: self.inner.total_input_tokens,
            output_tokens: self.inner.total_output_tokens,
            tokens_used,
            cost_usd,
            provider_ref: self.inner.last_provider_ref.clone(),
            model: self.inner.last_model.clone(),
            last_input_tokens: self.inner.last_input_tokens,
            max_context_tokens,
            model_context_window,
            usage_by_provider,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn primary_session_is_scoped_to_the_polled_turn() {
        let identities = || {
            (
                zeroclaw_api::TOOL_LOOP_SESSION_KEY
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
                zeroclaw_api::TOOL_LOOP_SESSION_ID
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            )
        };
        assert_eq!(identities(), (None, None));
        scope_goal_session("first", async {
            scope_primary_session(None, None, async {
                assert_eq!(identities(), (None, None));
            })
            .await;
            scope_goal_session("second", async {
                tokio::task::yield_now().await;
                assert_eq!(
                    identities(),
                    (Some("rpc_second".into()), Some("second".into()))
                );
            })
            .await;
            assert_eq!(
                identities(),
                (Some("rpc_first".into()), Some("first".into()))
            );
        })
        .await;
        assert_eq!(identities(), (None, None));
    }

    type SessionContext = (Option<String>, Option<String>);
    type SessionContextObservation = Arc<std::sync::Mutex<Option<SessionContext>>>;
    type SessionContextHistory = Arc<std::sync::Mutex<Vec<SessionContext>>>;

    fn noop(_e: TurnEvent) -> std::future::Ready<()> {
        std::future::ready(())
    }

    fn usage(
        provider_ref: &str,
        model: &str,
        input: Option<u64>,
        output: Option<u64>,
        cost: Option<f64>,
        accepted: bool,
    ) -> TurnEvent {
        TurnEvent::Usage {
            input_tokens: input,
            cached_input_tokens: None,
            output_tokens: output,
            cost_usd: cost,
            context_token_budget: Some(1000),
            model_context_window: Some(4000),
            provider_ref: provider_ref.into(),
            model: model.into(),
            accepted,
            accepted_route_model: None,
            estimated_input_tokens: None,
        }
    }

    #[test]
    fn usage_fold_bills_rejected_attempts_but_reports_the_accepted_route() {
        let mut fold = TurnUsageFold::default();
        fold.apply(&usage(
            "b.fallback",
            "m2",
            Some(7),
            Some(1),
            Some(0.5),
            false,
        ));
        fold.apply(&usage(
            "a.primary",
            "m1",
            Some(10),
            Some(3),
            Some(0.25),
            true,
        ));
        fold.apply(&TurnEvent::Chunk {
            delta: "ignored".into(),
        });

        let totals = fold.totals(None).expect("usage arrived");
        assert_eq!(totals.input_tokens, Some(17));
        assert_eq!(totals.output_tokens, Some(4));
        assert_eq!(totals.tokens_used, Some(21));
        assert_eq!(totals.cost_usd, Some(0.75));
        assert_eq!(totals.provider_ref.as_deref(), Some("a.primary"));
        assert_eq!(totals.model.as_deref(), Some("m1"));
        assert_eq!(totals.last_input_tokens, Some(10));
        assert_eq!(totals.max_context_tokens, Some(1000));
        assert_eq!(totals.model_context_window, Some(4000));
        let order: Vec<_> = totals
            .usage_by_provider
            .iter()
            .map(|e| e.provider_ref.as_str())
            .collect();
        assert_eq!(order, ["a.primary", "b.fallback"], "sorted wire order");
    }

    #[test]
    fn usage_fold_prefers_the_serving_route_limits_and_is_absent_without_usage() {
        assert!(TurnUsageFold::default().totals(None).is_none());

        let limits = zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 200_000,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
            context_token_budget: 150_000,
        };
        let mut fold = TurnUsageFold::default();
        fold.apply(&usage("a.primary", "m1", None, None, None, true));
        let totals = fold.totals(Some(limits)).expect("a route served the turn");
        assert_eq!(totals.max_context_tokens, Some(150_000));
        assert_eq!(totals.model_context_window, Some(200_000));
        assert_eq!(totals.tokens_used, None, "no counts reported is not zero");
        assert_eq!(totals.cost_usd, None, "an unpriced turn carries no cost");
    }

    #[test]
    fn usage_fold_does_not_bill_estimated_input_tokens() {
        let mut fold = TurnUsageFold::default();
        fold.apply(&TurnEvent::Usage {
            input_tokens: None,
            cached_input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            context_token_budget: Some(180_000),
            model_context_window: Some(200_000),
            provider_ref: "llamacpp.default".into(),
            model: "local-model".into(),
            accepted: true,
            accepted_route_model: None,
            estimated_input_tokens: Some(4_200),
        });
        let totals = fold.totals(None).expect("usage arrived");
        assert_eq!(
            totals.input_tokens, None,
            "a display estimate must not become a billed input total"
        );
        assert_eq!(totals.last_input_tokens, None);
        assert_eq!(totals.tokens_used, None);
        assert_eq!(totals.cost_usd, None);
    }

    // ── Matrix test support items (module-level) ──────────────────────────

    use crate::agent::dispatcher::NativeToolDispatcher;
    use crate::observability::{NoopObserver, Observer};
    use crate::tools::{Tool, ToolResult};
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::ModelProvider;
    use zeroclaw_memory::Memory;
    use zeroclaw_providers::ChatRequest;
    use zeroclaw_providers::traits::TokenUsage;
    use zeroclaw_providers::{ChatResponse, ToolCall};

    /// Scripted two-call provider: call 1 emits a tool call + usage,
    /// call 2 emits final text + usage. The drain must process both
    /// Usage events plus the interleaved tool events without relocking
    /// the agent (`execute_turn` holds `agent.lock()` for the whole turn).
    struct TwoCallToolProvider {
        first: ChatResponse,
        second: ChatResponse,
        done: std::sync::atomic::AtomicBool,
        alias: &'static str,
    }

    #[async_trait]
    impl ModelProvider for TwoCallToolProvider {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            if !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
                Ok(self.first.clone())
            } else {
                Ok(self.second.clone())
            }
        }
    }

    impl Attributable for TwoCallToolProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            self.alias
        }
    }

    /// Minimal tool the provider can call. Counts invocations so the
    /// test can assert the tool actually ran exactly once between the
    /// two Usage events — proving the interleaved flow is real, not a
    /// degenerate single-call path.
    struct CountingTool {
        name: &'static str,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            self.name
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult {
                success: true,
                output: format!("{}-out", self.name).into(),
                error: None,
            })
        }
    }

    zeroclaw_api::tool_attribution!(CountingTool, ::zeroclaw_api::attribution::ToolKind::Plugin);

    fn token_usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(input),
            cached_input_tokens: None,
            output_tokens: Some(output),
            cache_creation_input_tokens: None,
            ..Default::default()
        }
    }

    /// One cell of the `(max_context_tokens × context_window)` matrix.
    /// Each cell uses a distinct provider alias so they share no registry
    /// entry. In every cell the resolved window tracks the provider's
    /// `context_window` and ignores `max_context_tokens` entirely — the
    /// negative control that proves the legacy 32k stub leak is gone.
    #[derive(Clone, Copy)]
    struct MatrixCell {
        label: &'static str,
        provider_ref: &'static str,
        max_context_tokens: Option<usize>,
        context_window: Option<u64>,
        expected_resolved: Option<u64>,
    }

    impl MatrixCell {
        const ALL: [MatrixCell; 4] = [
            MatrixCell {
                label: "(max=some, ctx=some)",
                provider_ref: "openai.some_some",
                max_context_tokens: Some(32_000),
                context_window: Some(200_000),
                expected_resolved: Some(200_000),
            },
            MatrixCell {
                label: "(max=some, ctx=none)",
                provider_ref: "openai.some_none",
                max_context_tokens: Some(32_000),
                context_window: None,
                expected_resolved: None,
            },
            MatrixCell {
                label: "(max=none, ctx=some)",
                provider_ref: "openai.none_some",
                max_context_tokens: None,
                context_window: Some(200_000),
                expected_resolved: Some(200_000),
            },
            MatrixCell {
                label: "(max=none, ctx=none)",
                provider_ref: "openai.none_none",
                max_context_tokens: None,
                context_window: None,
                expected_resolved: None,
            },
        ];
    }

    /// Bundles the per-cell drain counters so the callback captures a
    /// single `Arc<DrainCounters>` instead of seven separate `Arc`s.
    struct DrainCounters {
        usage_count: StdMutex<usize>,
        tool_call_seen: StdMutex<bool>,
        tool_result_seen: StdMutex<bool>,
        chunk_after_second_usage: StdMutex<bool>,
        resolved_windows: StdMutex<Vec<Option<u64>>>,
        provider_refs_seen: StdMutex<Vec<String>>,
        saw_second_usage: std::sync::atomic::AtomicBool,
    }

    impl DrainCounters {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                usage_count: StdMutex::new(0),
                tool_call_seen: StdMutex::new(false),
                tool_result_seen: StdMutex::new(false),
                chunk_after_second_usage: StdMutex::new(false),
                resolved_windows: StdMutex::new(vec![]),
                provider_refs_seen: StdMutex::new(vec![]),
                saw_second_usage: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    #[tokio::test]
    async fn drain_must_not_idle_cancel_a_live_turn_across_a_long_tool_gap() {
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(8);
        let cancel = CancellationToken::new();
        let mut acc = String::new();

        let sender = zeroclaw_spawn::spawn!(async move {
            let _ = tx
                .send(TurnEvent::ToolCall {
                    id: "c1".to_string(),
                    name: "shell".to_string(),
                    args: serde_json::json!({ "command": "cargo test" }),
                })
                .await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let _ = tx
                .send(TurnEvent::ToolResult {
                    id: "c1".to_string(),
                    name: "shell".to_string(),
                    output: "ok".to_string(),
                    artifact: None,
                })
                .await;
            let _ = tx
                .send(TurnEvent::Chunk {
                    delta: "done".to_string(),
                })
                .await;
        });

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            drain_until_done_or_cancelled(&mut rx, &cancel, &mut acc, &noop),
        )
        .await
        .expect("drain must terminate when the live turn task completes");

        sender.await.unwrap();
        assert_eq!(
            outcome,
            DrainOutcome::Completed,
            "a turn whose sender is alive but quiet during a long tool \
             execution is NOT stalled; silence during execute_tools is the \
             normal case. Killing it is the idle_stall regression that froze \
             the TUI mid-turn (sessions 102, 103)."
        );
        assert!(
            !cancel.is_cancelled(),
            "drain self-cancelled a healthy turn across a tool gap; the token \
             must stay clean so downstream records no cancel."
        );
        assert_eq!(
            acc, "done",
            "drain dropped the post-tool chunk after wrongly tripping an idle \
             bound mid-execution."
        );
    }

    #[tokio::test]
    async fn drain_must_still_accumulate_chunks_when_events_arrive_steadily() {
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(8);
        let cancel = CancellationToken::new();
        let mut acc = String::new();

        let sender = zeroclaw_spawn::spawn!(async move {
            for delta in ["he", "llo", " ", "world"] {
                let event = if delta == "world" {
                    TurnEvent::NativeReplyChunk {
                        delta: delta.to_string(),
                        reply_occurrence: "scope:world".into(),
                    }
                } else {
                    TurnEvent::Chunk {
                        delta: delta.into(),
                    }
                };
                let _ = tx.send(event).await;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        });

        let cancelled = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            drain_until_done_or_cancelled(&mut rx, &cancel, &mut acc, &noop),
        )
        .await
        .expect("drain must terminate after the sender drops");

        sender.await.unwrap();
        assert_eq!(
            cancelled,
            DrainOutcome::Completed,
            "channel closure is not a cancel; drain returned the wrong verdict"
        );
        assert_eq!(
            acc, "hello world",
            "drain dropped chunks instead of accumulating them; a fix that \
             short-circuits with too-aggressive an idle window (e.g. <250ms) \
             would corrupt legitimate streaming turns. The production idle \
             window must sit comfortably between the inter-chunk gap of a \
             healthy stream (~hundreds of ms) and the user-perceptible hang \
             threshold (~seconds)."
        );
    }

    #[tokio::test]
    async fn grace_drain_lets_a_backlog_larger_than_the_channel_finish_within_grace() {
        // A cooperative unwind synthesizing more events than the channel
        // capacity blocks on the (capacity+1)th send once nobody is
        // draining. If the grace window only awaits the task without also
        // draining, the task can never finish and always times out into a
        // hard abort. This reproduces that backlog against an 8-slot
        // channel with 20 events and asserts the task still completes well
        // inside a generous grace window.
        const CAPACITY: usize = 8;
        const EVENTS: usize = CAPACITY * 3;
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(CAPACITY);

        let mut handle = zeroclaw_spawn::spawn!(async move {
            for i in 0..EVENTS {
                // Blocks once the channel fills, exactly like a real
                // cooperative unwind synthesizing one event per pending
                // tool call after cancellation is observed.
                let event = if i == EVENTS - 1 {
                    TurnEvent::NativeReplyChunk {
                        delta: i.to_string(),
                        reply_occurrence: "scope:final".into(),
                    }
                } else {
                    TurnEvent::Chunk {
                        delta: i.to_string(),
                    }
                };
                let _ = tx.send(event).await;
            }
            "task-finished"
        });

        let mut acc = String::new();
        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            join_with_draining_grace(
                &mut handle,
                &mut rx,
                &mut acc,
                &noop,
                std::time::Duration::from_secs(5),
            ),
        )
        .await
        .expect("the grace drain itself must not hang");

        assert_eq!(
            joined
                .expect("the task must finish within the grace window")
                .unwrap(),
            "task-finished",
            "an un-drained backlog must not starve the task of the grace \
             period meant to let it commit its cooperative unwind"
        );
        assert_eq!(
            acc.len(),
            (0..EVENTS).map(|i| i.to_string().len()).sum::<usize>(),
            "every backlogged event must still be drained and accumulated"
        );
    }

    #[tokio::test]
    async fn grace_drain_returns_within_grace_despite_a_callback_that_never_resolves() {
        // A callback that permanently blocks (e.g. the outbound RPC queue
        // is full and nobody is reading) must not be able to keep
        // join_with_draining_grace parked past its deadline: without a
        // per-delivery timeout, select! never gets to re-poll the sleep
        // branch while the chosen branch's on_event().await is still
        // running, so the grace bound would be defeated entirely.
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(8);

        let mut handle = zeroclaw_spawn::spawn!(async move {
            let _ = tx
                .send(TurnEvent::Chunk {
                    delta: "x".to_string(),
                })
                .await;
            // Task itself never finishes on its own within the grace
            // window; only the deadline should end this test.
            std::future::pending::<()>().await;
            "unreachable"
        });

        fn never_resolves(_e: TurnEvent) -> std::future::Pending<()> {
            std::future::pending()
        }

        let mut acc = String::new();
        let grace = std::time::Duration::from_millis(300);
        let started = tokio::time::Instant::now();
        let joined = tokio::time::timeout(
            grace + std::time::Duration::from_secs(5),
            join_with_draining_grace(&mut handle, &mut rx, &mut acc, &never_resolves, grace),
        )
        .await
        .expect("a stuck callback must not hang join_with_draining_grace past its own timeout");

        assert!(
            joined.is_none(),
            "the task never finishes on its own here, so the grace window \
             elapsing must report timeout, not a spurious join"
        );
        assert!(
            started.elapsed() < grace + std::time::Duration::from_secs(2),
            "a callback stuck in on_event().await must not extend the grace \
             deadline; the caller (execute_turn) depends on this bound to \
             reach its persistence path"
        );
        handle.abort();
    }

    #[test]
    fn cancel_outcome_carries_committed_messages_not_just_partial_text() {
        let msgs = vec![ConversationMessage::Chat(
            zeroclaw_providers::ChatMessage::assistant("[interrupted by user]"),
        )];
        let err = StreamedTurnError {
            error: crate::agent::loop_::ToolLoopCancelled.into(),
            committed_response: "partial".to_string(),
            new_messages: msgs.clone(),
        };

        let (outcome, reply_occurrence) =
            outcome_from_task_result(Err(err), "accumulated".to_string())
                .expect("cooperative cancel maps to a Cancelled outcome, not an error");
        assert!(reply_occurrence.is_none());

        match outcome {
            TurnOutcome::Cancelled {
                partial_text,
                messages,
            } => {
                assert_eq!(
                    partial_text, "partial",
                    "committed_response from the task must win over the drain's \
                     accumulated text when present"
                );
                assert_eq!(
                    messages.len(),
                    msgs.len(),
                    "cancelled outcome dropped the messages the task committed"
                );
            }
            TurnOutcome::Completed { .. } => {
                panic!("a tool-loop cancel must not map to Completed")
            }
        }
    }

    #[test]
    fn completed_rpc_outcome_carries_display_only_safeguard_once() {
        let messages = vec![ConversationMessage::Chat(
            zeroclaw_providers::ChatMessage::assistant("accepted response"),
        )];
        let safeguard = zeroclaw_providers::SafeguardFallbackNotice {
            kind: zeroclaw_providers::SafeguardFallbackKind::ClientAndServer,
            requested_model: "requested-model".into(),
            served_model: "served-model".into(),
            category: Some("private-category".into()),
        };
        let (outcome, reply_occurrence) = outcome_from_task_result(
            Ok(NativeStreamedTurnSuccess {
                turn: StreamedTurnSuccess {
                    response: "accepted response".into(),
                    new_messages: messages.clone(),
                    provider_name: "requested-provider".into(),
                    model: "requested-model".into(),
                    final_context_limits: None,
                    safeguard_fallback: Some(safeguard),
                },
                reply_occurrence: None,
            }),
            "accepted response".into(),
        )
        .expect("successful turn maps to RPC completion");
        assert!(reply_occurrence.is_none());

        let TurnOutcome::Completed {
            text,
            messages: outcome_messages,
            safeguard_fallback,
            ..
        } = outcome
        else {
            panic!("successful turn must complete");
        };
        let display =
            crate::agent::append_safeguard_fallback_notice(text, safeguard_fallback.as_ref());
        assert_eq!(display.matches("Safety safeguards").count(), 1);
        assert!(!display.contains("private-category"));
        assert_eq!(
            serde_json::to_value(outcome_messages).unwrap(),
            serde_json::to_value(messages).unwrap(),
            "RPC persistence payload must remain undecorated"
        );
    }

    #[test]
    fn non_cancel_agent_error_stays_an_error() {
        let err = StreamedTurnError {
            error: anyhow::Error::msg("provider exploded"),
            committed_response: String::new(),
            new_messages: Vec::new(),
        };
        let outcome = outcome_from_task_result(Err(err), String::new());
        let Err(TurnError::AgentError(message)) = outcome else {
            panic!("a genuine agent failure must surface as an error, not a silent cancel");
        };
        assert_eq!(message, "provider exploded");
    }

    #[test]
    fn cancellation_with_settlement_failure_is_visible_as_an_error() {
        let error = crate::agent::cost::test_with_settlement_failure(
            anyhow::Error::new(crate::agent::loop_::ToolLoopCancelled),
            anyhow::Error::msg("fixture settlement failed"),
        );
        let outcome = outcome_from_task_result(
            Err(StreamedTurnError {
                error,
                committed_response: String::new(),
                new_messages: Vec::new(),
            }),
            String::new(),
        );
        let Err(TurnError::AgentError(message)) = outcome else {
            panic!("combined failure must not become a silent cancellation");
        };
        assert!(message.contains("tool loop cancelled"));
        assert!(message.contains("fixture settlement failed"));
    }

    #[test]
    fn combined_turn_error_redacts_credentials_at_rpc_boundary() {
        let error = crate::agent::cost::test_with_settlement_failure(
            anyhow::Error::msg("provider failed token=QWxhZGRpbjpvcGVuIHNlc2FtZQ=="),
            anyhow::Error::msg("fixture settlement failed"),
        );
        let outcome = outcome_from_task_result(
            Err(StreamedTurnError {
                error,
                committed_response: String::new(),
                new_messages: Vec::new(),
            }),
            String::new(),
        );
        let Err(TurnError::AgentError(message)) = outcome else {
            panic!("combined failure must remain an error");
        };
        assert!(message.contains("provider failed"));
        assert!(message.contains("fixture settlement failed"));
        assert!(message.contains("[REDACTED"));
        assert!(!message.contains("IHNlc2FtZQ"));
    }

    #[test]
    fn ordinary_turn_diagnostics_redact_secrets_without_changing_clean_text() {
        let secret = anyhow::Error::msg("provider failed token=QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        let diagnostic = safe_turn_diagnostic(&secret);
        assert!(diagnostic.contains("provider failed"));
        assert!(diagnostic.contains("[REDACTED"));
        assert!(!diagnostic.contains("IHNlc2FtZQ"));

        let clean = "provider returned 400: max_tokens: 4096 exceeds limit";
        assert_eq!(safe_turn_diagnostic(&anyhow::Error::msg(clean)), clean);
    }

    #[test]
    fn terminal_completion_redacts_diagnostic_but_preserves_delivery_text() {
        let expected = crate::agent::semantic_empty_terminal_completion_message(None);
        let error =
            anyhow::Error::new(zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion)
                .context("provider failed token=QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        let outcome = outcome_from_task_result(
            Err(StreamedTurnError {
                error,
                committed_response: String::new(),
                new_messages: Vec::new(),
            }),
            String::new(),
        );
        let Err(TurnError::TerminalCompletion {
            diagnostic,
            user_message,
        }) = outcome
        else {
            panic!("terminal completion must retain its delivery message");
        };
        assert!(diagnostic.contains("[REDACTED"));
        assert!(!diagnostic.contains("IHNlc2FtZQ"));
        assert_eq!(user_message, expected);
    }

    #[test]
    fn terminal_completion_keeps_diagnostic_and_delivery_text_separate() {
        let expected = crate::agent::semantic_empty_terminal_completion_message(None);
        let err = StreamedTurnError {
            error: anyhow::Error::new(
                zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion,
            ),
            committed_response: String::new(),
            new_messages: Vec::new(),
        };

        let outcome = match outcome_from_task_result(Err(err), String::new()) {
            Err(error) => error,
            Ok(_) => panic!("semantic-empty terminal completion must fail"),
        };
        assert_eq!(
            outcome.to_string(),
            "Agent turn failed: provider completed without final text or tool calls"
        );
        assert_eq!(outcome.user_message(), Some(expected.as_str()));
    }

    #[test]
    fn native_output_limit_is_a_typed_rpc_failure_without_preview_in_diagnostic() {
        use zeroclaw_api::model_provider::{AnthropicIncompleteError, AnthropicIncompleteReason};
        let error = anyhow::Error::new(AnthropicIncompleteError::new(
            AnthropicIncompleteReason::OutputLimit,
            None,
            false,
            Some("fixture-only unfinished answer".into()),
        ));
        let expected = crate::agent::terminal_completion_error_message(&error, None).unwrap();
        let outcome = outcome_from_task_result(
            Err(StreamedTurnError {
                error,
                committed_response: String::new(),
                new_messages: Vec::new(),
            }),
            "fixture-only unfinished answer".into(),
        );
        let Err(error @ TurnError::TerminalCompletion { .. }) = outcome else {
            panic!("an incomplete result is not a successful RPC response");
        };
        assert_eq!(error.user_message(), Some(expected.as_str()));
        assert!(error.to_string().contains("Anthropic output limit"));
        assert!(!error.to_string().contains("unfinished answer"));
    }

    #[test]
    fn malformed_tool_protocol_exhaustion_is_a_terminal_failure() {
        let expected =
            crate::i18n::get_required_cli_string("channel-runtime-malformed-tool-output");
        let err = StreamedTurnError {
            error: crate::agent::turn::MalformedToolProtocolExhausted.into(),
            committed_response: expected.clone(),
            new_messages: Vec::new(),
        };

        let outcome = match outcome_from_task_result(Err(err), expected.clone()) {
            Err(error) => error,
            Ok(_) => panic!("malformed tool protocol exhaustion must fail"),
        };
        assert_eq!(
            outcome.to_string(),
            "Agent turn failed: provider exhausted malformed tool-protocol retries"
        );
        assert_eq!(outcome.user_message(), Some(expected.as_str()));
    }

    #[test]
    fn provider_terminal_completion_keeps_retry_diagnostic_out_of_rpc_delivery() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let error = anyhow::Error::new(ReliableProviderTerminalFailure::new(
            ReliableProviderTerminalFailureKind::Connection,
            Some("http://localhost:11434/v1/chat/completions".to_string()),
            "All model providers/models failed after 3 failure event(s). Events: \
                 event 1 (retry 1/3): retryable"
                .to_string(),
        ));
        let expected = crate::agent::terminal_completion_error_message(&error, None)
            .expect("provider failures have a canonical localized projection");
        let err = StreamedTurnError {
            error,
            committed_response: String::new(),
            new_messages: Vec::new(),
        };

        let outcome = match outcome_from_task_result(Err(err), String::new()) {
            Err(error) => error,
            Ok(_) => panic!("provider terminal completion must fail"),
        };
        let user_message = outcome
            .user_message()
            .expect("terminal completion supplies a user message");
        assert!(
            outcome
                .to_string()
                .contains("All model providers/models failed")
        );
        assert_eq!(user_message, expected);
        assert!(user_message.contains("http://localhost:11434/v1/chat/completions"));
        assert!(!user_message.contains("retry 1/3"));
        assert!(!user_message.contains("All model providers/models failed"));
    }

    #[tokio::test]
    async fn execute_turn_scopes_cost_context_so_usage_is_persisted() {
        use crate::agent::agent::Agent;
        use crate::agent::dispatcher::NativeToolDispatcher;
        use crate::cost::CostTracker;
        use crate::observability::{NoopObserver, Observer};
        use async_trait::async_trait;
        use std::collections::HashMap;
        use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
        use zeroclaw_api::model_provider::ModelProvider;
        use zeroclaw_memory::Memory;
        use zeroclaw_providers::ChatRequest;

        // Minimal provider that returns a final answer carrying non-zero token
        // usage on the non-streaming `chat` path (the default the engine takes
        // when the provider does not advertise streaming).
        struct UsageProvider {
            session_context_seen: SessionContextObservation,
        }

        #[async_trait]
        impl ModelProvider for UsageProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("ok".into())
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_providers::ChatResponse> {
                let session_context = (
                    zeroclaw_api::TOOL_LOOP_SESSION_ID
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                    zeroclaw_api::TOOL_LOOP_SESSION_KEY
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                );
                *self.session_context_seen.lock().unwrap() = Some(session_context);
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(1_000),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(200),
                        ..Default::default()
                    }),
                    reasoning_content: None,
                })
            }
        }

        impl Attributable for UsageProvider {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "mock-provider"
            }
        }

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed"),
        );
        let workspace = tempfile::TempDir::new().expect("temp dir");
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    track_per_agent: true,
                    ..zeroclaw_config::schema::CostConfig::default()
                },
                workspace.path(),
            )
            .expect("cost tracker should initialize"),
        );
        let pricing = Arc::new(HashMap::from([(
            "mock-provider".to_string(),
            HashMap::from([
                ("test-model.input".to_string(), 3.0),
                ("test-model.output".to_string(), 15.0),
            ]),
        )]));
        let cost_context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing)
            .with_agent_alias("rpc-agent");

        let session_context_seen = Arc::new(std::sync::Mutex::new(None));
        let agent = Agent::builder()
            .model_provider(Box::new(UsageProvider {
                session_context_seen: Arc::clone(&session_context_seen),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem)
            .observer(Arc::from(NoopObserver {}) as Arc<dyn Observer>)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .model_provider_name("mock-provider".into())
            .agent_alias("rpc-agent".into())
            .build()
            .expect("agent builder should succeed");

        let outcome = execute_turn(
            Arc::new(Mutex::new(agent)),
            "hello".to_string(),
            CancellationToken::new(),
            TurnAttribution {
                session_key: Some("s1".into()),
                session_id: None,
                agent_alias: "rpc-agent".into(),
                model_provider: "mock-provider".into(),
                model: "test-model".into(),
                channel: "rpc",
                local_file_diffs: false,
            },
            Some(cost_context),
            None,
            None,
            None,
            None,
            noop,
        )
        .await
        .expect("turn should complete");
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "turn should complete normally"
        );

        let summary = tracker.get_summary().expect("cost summary");
        assert_eq!(
            summary.request_count, 1,
            "execute_turn must scope the cost context so the turn's usage is \
             persisted (#5221)"
        );
        assert_eq!(summary.total_tokens, 1_200);
        assert_eq!(
            *session_context_seen.lock().unwrap(),
            Some((None, Some("s1".into()))),
            "a missing caller-visible ID must not be inferred from the storage key"
        );
        let agent_summary = tracker
            .get_summary_for_agent("rpc-agent")
            .expect("agent-scoped summary");
        assert_eq!(
            agent_summary.request_count, 1,
            "the agent alias must flow through to the persisted cost record"
        );
    }

    #[tokio::test]
    async fn execute_turn_scopes_session_prompt_tools_inside_the_spawned_task() {
        use crate::agent::agent::Agent;
        use crate::agent::dispatcher::XmlToolDispatcher;
        use crate::observability::{NoopObserver, Observer};
        use crate::tools::SessionPromptSetTool;
        use async_trait::async_trait;
        use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
        use zeroclaw_api::model_provider::ModelProvider;
        use zeroclaw_memory::Memory;
        use zeroclaw_providers::{ChatRequest, ChatResponse};

        struct ScriptedProvider {
            responses: std::sync::Mutex<Vec<ChatResponse>>,
            session_context_seen: SessionContextHistory,
        }

        #[async_trait]
        impl ModelProvider for ScriptedProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("unused".into())
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                let session_context = (
                    zeroclaw_api::TOOL_LOOP_SESSION_ID
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                    zeroclaw_api::TOOL_LOOP_SESSION_KEY
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                );
                self.session_context_seen
                    .lock()
                    .unwrap()
                    .push(session_context);
                Ok(self.responses.lock().unwrap().remove(0))
            }
        }

        impl Attributable for ScriptedProvider {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }

            fn alias(&self) -> &str {
                "session-prompt-test"
            }
        }

        let workspace = tempfile::TempDir::new().expect("workspace");
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..Default::default()
        };
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                .expect("memory creation"),
        );
        let session_context_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = ScriptedProvider {
            session_context_seen: Arc::clone(&session_context_seen),
            responses: std::sync::Mutex::new(vec![
                ChatResponse {
                    text: Some(
                        r#"<tool_call>
{"name":"session_prompt_set","arguments":{"id":"task","content":"persisted marker"}}
</tool_call>"#
                            .into(),
                    ),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                },
                ChatResponse {
                    text: Some("done".into()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                },
            ]),
        };
        let full_config = zeroclaw_config::schema::Config {
            session_prompt_approval: zeroclaw_config::schema::SessionPromptApproval::Disabled,
            ..Default::default()
        };
        let agent = Agent::builder()
            .model_provider(Box::new(provider))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(SessionPromptSetTool::new(Arc::new(
                    zeroclaw_config::policy::SecurityPolicy::default(),
                )))],
            ))
            .memory(memory)
            .observer(Arc::from(NoopObserver {}) as Arc<dyn Observer>)
            .tool_dispatcher(Box::new(XmlToolDispatcher))
            .workspace_dir(workspace.path().to_path_buf())
            .model_name("test-model".into())
            .model_provider_name("session-prompt-test".into())
            .agent_alias("rpc-agent".into())
            .provider_switch_config(crate::agent::agent::ProviderSwitchConfig {
                config: Some(Arc::new(full_config)),
                live_config: None,
                live: None,
            })
            .build()
            .expect("agent build");
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(workspace.path())
                .expect("session backend"),
        );

        let outcome = execute_turn(
            Arc::new(Mutex::new(agent)),
            "remember this".to_string(),
            CancellationToken::new(),
            TurnAttribution {
                session_key: Some("rpc_alpha".into()),
                session_id: Some("alpha".into()),
                local_file_diffs: false,
                agent_alias: "rpc-agent".into(),
                model_provider: "session-prompt-test".into(),
                model: "test-model".into(),
                channel: "rpc",
            },
            None,
            Some(SessionPromptAdmission {
                backend: backend.clone(),
                owner: backend.admit_session_prompt_owner("rpc_alpha").unwrap(),
            }),
            None,
            None,
            None,
            noop,
        )
        .await
        .expect("turn must complete");

        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        let prompts = backend.list_session_prompts("rpc_alpha").unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].id, "task");
        assert_eq!(prompts[0].content, "persisted marker");
        assert_eq!(
            *session_context_seen.lock().unwrap(),
            vec![
                (Some("alpha".into()), Some("rpc_alpha".into())),
                (Some("alpha".into()), Some("rpc_alpha".into())),
            ],
            "the spawned turn must preserve caller identity separately from its storage key"
        );
    }

    #[tokio::test]
    async fn execute_turn_scopes_local_file_diffs_inside_spawn_without_history_payload() {
        for local_file_diffs in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let workspace = dir.path().canonicalize().unwrap();
            let previous = "private-old-sentinel\n";
            let written = "replacement\n";
            std::fs::write(workspace.join("note.txt"), previous).unwrap();
            let security = Arc::new(crate::security::SecurityPolicy {
                autonomy: zeroclaw_config::autonomy::AutonomyLevel::Supervised,
                workspace_dir: workspace.clone(),
                ..crate::security::SecurityPolicy::default()
            });
            let provider = TwoCallToolProvider {
                first: ChatResponse {
                    text: None,
                    tool_calls: vec![ToolCall {
                        id: "write-1".into(),
                        name: "file_write".into(),
                        arguments: serde_json::json!({"path": "note.txt", "content": written})
                            .to_string(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                },
                second: ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                },
                done: std::sync::atomic::AtomicBool::new(false),
                alias: "local-diff-test",
            };
            let agent = Agent::builder()
                .model_provider(Box::new(provider))
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![
                        Box::new(crate::tools::FileWriteTool::new(security.clone())),
                        Box::new(crate::tools::FileReadTool::new(security)),
                    ],
                ))
                .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
                .observer(Arc::new(NoopObserver {}))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(workspace)
                .build()
                .unwrap();
            let events = Arc::new(StdMutex::new(Vec::new()));
            let received = events.clone();
            // An outer true scope must not grant permission to a false
            // attribution. Conversely the spawned task must receive true.
            let outcome = zeroclaw_api::local_file_diff::LOCAL_FILE_DIFFS_ALLOWED
                .scope(
                    true,
                    execute_turn(
                        Arc::new(Mutex::new(agent)),
                        "write note".into(),
                        CancellationToken::new(),
                        TurnAttribution {
                            local_file_diffs,
                            ..TurnAttribution::default()
                        },
                        None,
                        None,
                        None,
                        None,
                        None,
                        move |event| {
                            received.lock().unwrap().push(event);
                            std::future::ready(())
                        },
                    ),
                )
                .await
                .unwrap();
            let TurnOutcome::Completed { messages, .. } = outcome else {
                panic!("file write turn must complete");
            };
            assert!(!format!("{messages:?}").contains("private-old-sentinel"));
            let events = events.lock().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, TurnEvent::LocalFileDiff { .. }))
                    .count(),
                usize::from(local_file_diffs)
            );
            for event in events.iter() {
                match event {
                    TurnEvent::LocalFileDiff { diff, .. } => {
                        assert_eq!(diff.previous(), previous);
                        assert_eq!(diff.written(), written);
                    }
                    TurnEvent::ToolResult { output, .. } => {
                        assert!(!output.contains("private-old-sentinel"))
                    }
                    _ => {}
                }
            }
        }
    }

    /// Regression: the drain callback must resolve `model_context_window`
    /// from the embedded `provider_ref` via config, not by reacquiring the
    /// agent mutex. `execute_turn` holds `agent.lock()` for the whole turn;
    /// if the callback tried to lock the agent again the drain would stall
    /// after the first Usage event.
    ///
    /// This test drives the **real `execute_turn` RPC boundary** — the same
    /// function production dispatch calls — with a Usage-producing provider
    /// and a callback that reads config + resolves the window. It proves
    /// both the Usage and Chunk notifications complete while `execute_turn`
    /// owns the agent lock, and the callback resolves the correct context
    /// window from config without deadlock.
    #[tokio::test]
    async fn execute_turn_drain_callback_resolves_window_without_relocking_agent() {
        use crate::agent::agent::Agent;
        use crate::agent::dispatcher::NativeToolDispatcher;
        use crate::observability::{NoopObserver, Observer};
        use async_trait::async_trait;
        use std::sync::Arc;
        use std::sync::Mutex as StdMutex;
        use tokio::sync::Mutex;
        use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
        use zeroclaw_api::model_provider::ModelProvider;
        use zeroclaw_config::schema::Config;
        use zeroclaw_memory::Memory;
        use zeroclaw_providers::ChatRequest;

        // Minimal provider that returns usage on the chat path.
        struct UsageProvider;

        #[async_trait]
        impl ModelProvider for UsageProvider {
            async fn chat_with_system(
                &self,
                _system: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("ok".into())
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_providers::ChatResponse> {
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("hello world".into()),
                    tool_calls: vec![],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(500),
                        cached_input_tokens: None,
                        output_tokens: Some(100),
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    }),
                    reasoning_content: None,
                })
            }
        }

        impl Attributable for UsageProvider {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "openai.default"
            }
        }

        // Build a config with a provider that has context_window set.
        let mut config = Config::default();
        let entry = config
            .providers
            .models
            .ensure("openai", "default")
            .expect("ensure provider");
        entry.context_window = Some(128_000);
        entry.model = Some("test-model".to_string());
        let config: Arc<parking_lot::RwLock<Config>> = Arc::new(config.into());

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed"),
        );

        let agent = Agent::builder()
            .model_provider(Box::new(UsageProvider))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem)
            .observer(Arc::from(NoopObserver {}) as Arc<dyn Observer>)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .model_provider_name("openai.default".into())
            .agent_alias("rpc-agent".into())
            .build()
            .expect("agent builder should succeed");

        // Collect notification-type info from the drain callback.
        let usage_count = Arc::new(StdMutex::new(0usize));
        let chunk_count = Arc::new(StdMutex::new(0usize));
        let resolved_window = Arc::new(StdMutex::new(None::<u64>));

        let cfg_for_cb = Arc::clone(&config);
        let uc = Arc::clone(&usage_count);
        let cc = Arc::clone(&chunk_count);
        let rw = Arc::clone(&resolved_window);

        let outcome = execute_turn(
            Arc::new(Mutex::new(agent)),
            "hello".to_string(),
            CancellationToken::new(),
            TurnAttribution {
                session_key: Some("drain-test".into()),
                session_id: None,
                agent_alias: "rpc-agent".into(),
                model_provider: "openai.default".into(),
                model: "test-model".into(),
                channel: "rpc",
                local_file_diffs: false,
            },
            None,
            None,
            None,
            None,
            None,
            move |event| {
                let cfg = Arc::clone(&cfg_for_cb);
                let uc = Arc::clone(&uc);
                let cc = Arc::clone(&cc);
                let rw = Arc::clone(&rw);
                async move {
                    match &event {
                        TurnEvent::Usage {
                            provider_ref,
                            model,
                            ..
                        } => {
                            *uc.lock().unwrap() += 1;
                            // Resolve model_context_window from the embedded
                            // provider_ref via config.read() — NOT via the
                            // agent mutex. This is the drain fix path.
                            let cfg = cfg.read();
                            let window = cfg
                                .model_provider_context_window_opt(provider_ref, model)
                                .map(|v| v as u64);
                            *rw.lock().unwrap() = window;
                        }
                        TurnEvent::Chunk { .. } => {
                            *cc.lock().unwrap() += 1;
                        }
                        _ => {}
                    }
                }
            },
        )
        .await
        .expect("turn should complete without deadlocking");

        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "turn must complete normally while the drain callback resolves the window from config"
        );
        assert_eq!(
            *usage_count.lock().unwrap(),
            1,
            "exactly one Usage event must drain through the callback"
        );
        assert!(
            *chunk_count.lock().unwrap() >= 1,
            "at least one Chunk event must drain AFTER the Usage event — \
             proves the callback did not stall the drain by reacquiring the agent mutex"
        );
        assert_eq!(
            *resolved_window.lock().unwrap(),
            Some(128_000),
            "the drain callback must resolve model_context_window from the \
             provider_ref via config, not the agent mutex"
        );
    }

    /// Regression: drive the **real `execute_turn` RPC
    /// boundary** with an interleaved Usage → ToolCall → ToolResult → Usage
    /// → final Chunk sequence — the exact flow production dispatch sees — and
    /// assert the drain completes every notification while `execute_turn` owns
    /// the agent lock, across the full 2×2 matrix of provider configuration:
    ///
    ///   (`max_context_tokens` ∈ {Some, None}) × (`context_window` ∈ {Some, None})
    ///
    /// The matrix is a negative control on the trim-budget axis: the drain
    /// callback resolves `model_context_window` from the embedded
    /// `provider_ref` via config (`model_provider_context_window_opt`), which
    /// returns the provider's `context_window` and ONLY that. It must never
    /// substitute the runtime profile's `max_context_tokens` budget — neither
    /// when the provider has no `context_window` (the legacy 32k stub leak) nor
    /// when the provider has one (no cross-contamination). The four cells
    /// prove the resolved window tracks the provider column exclusively,
    /// independent of the profile row.
    #[tokio::test]
    async fn execute_turn_drain_resolves_window_across_provider_config_matrix_through_tool_turn() {
        use crate::agent::agent::Agent;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        for cell in MatrixCell::ALL {
            // Build a config with this provider's context_window. Each case
            // uses a distinct (type, alias) so cell configs never collide.
            let (type_key, alias_key) = cell
                .provider_ref
                .split_once('.')
                .expect("provider_ref is type.alias");
            let mut config = zeroclaw_config::schema::Config::default();
            {
                let entry = config
                    .providers
                    .models
                    .ensure(type_key, alias_key)
                    .expect("ensure provider for matrix cell");
                entry.model = Some("matrix-model".to_string());
                if let Some(window) = cell.context_window {
                    entry.context_window = Some(window as usize);
                }
            }

            let memory_cfg = zeroclaw_config::schema::MemoryConfig {
                backend: "none".into(),
                ..zeroclaw_config::schema::MemoryConfig::default()
            };
            let mem: Arc<dyn Memory> = Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                    .expect("memory creation should succeed"),
            );

            // Two scripted responses: call 1 carries a tool call + usage;
            // call 2 carries final text + usage. The drain sees the full
            // interleaved sequence through the real execute_turn boundary.
            let first = ChatResponse {
                text: Some(String::new()),
                tool_calls: vec![ToolCall {
                    id: "tc-matrix".into(),
                    name: "echo".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                usage: Some(token_usage(10, 5)),
                reasoning_content: None,
            };
            let second = ChatResponse {
                text: Some("matrix done".into()),
                tool_calls: vec![],
                usage: Some(token_usage(20, 8)),
                reasoning_content: None,
            };

            let provider = TwoCallToolProvider {
                first,
                second,
                done: std::sync::atomic::AtomicBool::new(false),
                alias: cell.provider_ref,
            };

            let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let agent = Agent::builder()
                .model_provider(Box::new(provider))
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![Box::new(CountingTool {
                        name: "echo",
                        calls: Arc::clone(&tool_calls),
                    })],
                ))
                .memory(mem)
                .observer(Arc::from(NoopObserver {}) as Arc<dyn Observer>)
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(std::path::PathBuf::from("/tmp"))
                .model_name("matrix-model".into())
                .model_provider_name(cell.provider_ref.into())
                .agent_alias("rpc-matrix".into())
                .build()
                .expect("agent builder should succeed");

            let counters = DrainCounters::new();
            let cfg_for_cb: Arc<parking_lot::RwLock<zeroclaw_config::schema::Config>> =
                Arc::new(config.into());
            let cfg_arc = Arc::clone(&cfg_for_cb);
            let dc = Arc::clone(&counters);

            let outcome = execute_turn(
                Arc::new(Mutex::new(agent)),
                "matrix".to_string(),
                CancellationToken::new(),
                TurnAttribution {
                    session_key: Some("drain-matrix-test".into()),
                    session_id: None,
                    agent_alias: "rpc-matrix".into(),
                    model_provider: cell.provider_ref.into(),
                    model: "matrix-model".into(),
                    channel: "rpc",
                    local_file_diffs: false,
                },
                None,
                None,
                None,
                None,
                None,
                move |event| {
                    let cfg = Arc::clone(&cfg_arc);
                    let dc = Arc::clone(&dc);
                    async move {
                        match &event {
                            TurnEvent::Usage {
                                provider_ref,
                                model,
                                ..
                            } => {
                                *dc.usage_count.lock().unwrap() += 1;
                                let before_second = dc
                                    .saw_second_usage
                                    .load(std::sync::atomic::Ordering::SeqCst);
                                dc.saw_second_usage
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                dc.provider_refs_seen
                                    .lock()
                                    .unwrap()
                                    .push(provider_ref.clone());
                                let cfg = cfg.read();
                                let window = cfg
                                    .model_provider_context_window_opt(provider_ref, model)
                                    .map(|v| v as u64);
                                dc.resolved_windows.lock().unwrap().push(window);
                                if before_second {
                                    *dc.chunk_after_second_usage.lock().unwrap() = false;
                                }
                            }
                            TurnEvent::ToolCall { id, .. } => {
                                if id == "tc-matrix" {
                                    *dc.tool_call_seen.lock().unwrap() = true;
                                }
                            }
                            TurnEvent::ToolResult { id, .. } => {
                                if id == "tc-matrix" {
                                    *dc.tool_result_seen.lock().unwrap() = true;
                                }
                            }
                            TurnEvent::Chunk { delta }
                                if delta.contains("matrix done")
                                    && dc
                                        .saw_second_usage
                                        .load(std::sync::atomic::Ordering::SeqCst) =>
                            {
                                *dc.chunk_after_second_usage.lock().unwrap() = true;
                            }
                            _ => {}
                        }
                    }
                },
            )
            .await
            .expect("turn should complete without deadlocking across the matrix");

            assert!(
                matches!(outcome, TurnOutcome::Completed { .. }),
                "{}: turn must complete normally (TurnOutcome::Completed) \
                 through execute_turn; got a non-Completed outcome \
                 (Cancelled or Err) — the drain stalled or errored",
                cell.label,
            );

            assert_eq!(
                *counters.usage_count.lock().unwrap(),
                2,
                "{}: exactly two Usage events must drain through the callback \
                 (one per LLM call); a relock would stall after the first",
                cell.label,
            );

            let refs: Vec<String> = counters.provider_refs_seen.lock().unwrap().clone();
            assert_eq!(
                refs.len(),
                2,
                "{}: expected two provider_ref observations, got {:?}",
                cell.label,
                refs,
            );
            assert!(
                refs.iter().all(|r| r == cell.provider_ref),
                "{}: every Usage event's provider_ref must be `{}`, got {:?}",
                cell.label,
                cell.provider_ref,
                refs,
            );

            assert!(
                *counters.tool_call_seen.lock().unwrap(),
                "{}: ToolCall event must drain through the callback",
                cell.label,
            );
            assert!(
                *counters.tool_result_seen.lock().unwrap(),
                "{}: ToolResult event must drain through the callback",
                cell.label,
            );
            assert_eq!(
                tool_calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{}: the echo tool must run exactly once between the two \
                 Usage events",
                cell.label,
            );

            assert!(
                *counters.chunk_after_second_usage.lock().unwrap(),
                "{}: a final Chunk must arrive after the second Usage event, \
                 proving the drain did not stall at the RPC callback boundary",
                cell.label,
            );

            let windows: Vec<Option<u64>> = counters.resolved_windows.lock().unwrap().clone();
            assert_eq!(
                windows.len(),
                2,
                "{}: expected two resolved-window observations, got {:?}",
                cell.label,
                windows,
            );
            for (i, w) in windows.iter().enumerate() {
                assert_eq!(
                    *w,
                    cell.expected_resolved,
                    "{}: Usage #{} resolved model_context_window = {:?}, \
                     expected {:?} (provider context_window = {:?}, profile \
                     max_context_tokens = {:?}); the drain callback must \
                     resolve the live provider window via config, never \
                     substitute the trim budget when the provider has none, \
                     and never cross-contaminate when it has one",
                    cell.label,
                    i + 1,
                    w,
                    cell.expected_resolved,
                    cell.context_window,
                    cell.max_context_tokens,
                );
            }
        }
    }

    /// Regression test for REQ-W1: proves the production RPC forwarding
    /// boundary (`notification_for_turn_event` → `RpcOutbound::send_raw`)
    /// correctly serializes the full interleaved event sequence through a
    /// real outbound writer while `execute_turn` owns the agent lock.
    ///
    /// The test constructs a real `RpcOutbound` backed by a bounded mpsc
    /// channel, spawns a collector task that drains the writer, drives a
    /// turn with `TwoCallToolProvider` (which yields Usage → ToolCall →
    /// ToolResult → Usage → Chunk), and asserts the frames arrive in the
    /// correct order and contain the expected JSON-RPC structure.
    #[tokio::test]
    async fn execute_turn_forwards_serialized_notifications_through_real_outbound_writer() {
        use crate::rpc::dispatch::forward_turn_event;
        use tokio::sync::mpsc;
        use zeroclaw_api::jsonrpc::RpcOutbound;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config, MemoryConfig};

        // Build a config with a known context_window for the provider.
        let mut config = Config::default();
        let provider_entry = config
            .providers
            .models
            .ensure("openai", "default")
            .expect("ensure provider entry");
        provider_entry.context_window = Some(128_000);
        provider_entry.model = Some("w1-model".to_string());
        config.agents.insert(
            "rpc-w1".to_string(),
            AliasedAgentConfig {
                model_provider: zeroclaw_config::providers::ModelProviderRef::new("openai.default"),
                ..AliasedAgentConfig::default()
            },
        );
        let agent_config = config
            .resolved_agent_config("rpc-w1")
            .expect("test agent config should resolve");

        let memory_cfg = MemoryConfig {
            backend: "none".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed"),
        );

        // Build the real outbound: bounded mpsc channel + RpcOutbound.
        let (writer_tx, mut writer_rx) = mpsc::channel::<String>(64);
        let rpc = Arc::new(RpcOutbound::new(writer_tx));

        // Spawn receiver: collect all frames into a Vec<String>.
        let received = Arc::new(StdMutex::new(Vec::<String>::new()));
        let recv_received = Arc::clone(&received);
        let collector = zeroclaw_spawn::spawn!(async move {
            while let Some(frame) = writer_rx.recv().await {
                recv_received.lock().unwrap().push(frame);
            }
        });

        // Two scripted responses: call 1 carries a tool call + usage;
        // call 2 carries final text + usage. The drain sees the full
        // interleaved sequence through the real execute_turn boundary.
        let first = ChatResponse {
            text: Some(String::new()),
            tool_calls: vec![ToolCall {
                id: "tc-w1".into(),
                name: "echo".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            usage: Some(token_usage(100, 50)),
            reasoning_content: None,
        };
        let second = ChatResponse {
            text: Some("w1 done".into()),
            tool_calls: vec![],
            usage: Some(token_usage(200, 80)),
            reasoning_content: None,
        };

        let provider = TwoCallToolProvider {
            first,
            second,
            done: std::sync::atomic::AtomicBool::new(false),
            alias: "openai.default",
        };

        let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent = Agent::builder()
            .model_provider(Box::new(provider))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(CountingTool {
                    name: "echo",
                    calls: Arc::clone(&tool_calls),
                })],
            ))
            .memory(mem)
            .observer(Arc::from(NoopObserver {}) as Arc<dyn Observer>)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("w1-model".into())
            .model_provider_name("openai.default".into())
            .agent_alias("rpc-w1".into())
            .config(agent_config)
            .build()
            .expect("agent builder should succeed");

        // Drive the turn through execute_turn, forwarding each event
        // through the real RPC boundary using forward_turn_event.
        let rpc_for_drop = Arc::clone(&rpc);
        let outcome = execute_turn(
            Arc::new(Mutex::new(agent)),
            "w1".to_string(),
            CancellationToken::new(),
            TurnAttribution {
                session_key: Some("w1-test".into()),
                session_id: None,
                agent_alias: "rpc-w1".into(),
                model_provider: "openai.default".into(),
                model: "w1-model".into(),
                channel: "rpc",
                local_file_diffs: false,
            },
            None,
            None,
            None,
            None,
            None,
            move |event| {
                let rpc = Arc::clone(&rpc);
                async move {
                    // Forward through the real RPC boundary.
                    forward_turn_event(&rpc, "w1-test", &event).await;
                }
            },
        )
        .await
        .expect("turn should complete without deadlocking");

        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "turn must complete normally"
        );

        // Drop the rpc to close the writer channel, then await collector.
        drop(rpc_for_drop);
        let _ = collector.await;

        // Verify the serialized frames.
        let frames = received.lock().unwrap().clone();
        assert!(!frames.is_empty(), "at least one frame must be forwarded");

        // Parse each frame as JSON and verify the sequence:
        // Usage → ToolCall → ToolResult → Usage → Chunk
        let mut seen_usage_1 = false;
        let mut seen_tool_call = false;
        let mut seen_tool_result = false;
        let mut seen_usage_2 = false;
        let mut seen_chunk = false;

        for frame in &frames {
            let v: serde_json::Value = serde_json::from_str(frame)
                .unwrap_or_else(|_| panic!("frame must be valid JSON: {}", frame));

            // Verify it's a JSON-RPC notification with method "session/update".
            assert_eq!(
                v.get("jsonrpc").and_then(|x| x.as_str()),
                Some("2.0"),
                "frame must be JSON-RPC 2.0: {}",
                frame
            );
            assert_eq!(
                v.get("method").and_then(|x| x.as_str()),
                Some("session/update"),
                "frame must be session/update notification: {}",
                frame
            );

            // Check the params for the specific event type.
            if let Some(params) = v.get("params")
                && let Some(update_type) = params.get("type").and_then(|x| x.as_str())
            {
                match update_type {
                    "context_usage" => {
                        if !seen_usage_1 {
                            seen_usage_1 = true;
                            assert!(
                                params.get("input_tokens").is_some(),
                                "context_usage must have input_tokens"
                            );
                            assert!(
                                params.get("max_context_tokens").is_some(),
                                "context_usage must have max_context_tokens"
                            );
                            assert!(
                                params.get("model_context_window").is_some(),
                                "context_usage must have model_context_window"
                            );
                        } else {
                            seen_usage_2 = true;
                            assert!(
                                params.get("input_tokens").is_some(),
                                "second context_usage must have input_tokens"
                            );
                        }
                    }
                    "tool_call" => {
                        seen_tool_call = true;
                        assert_eq!(
                            params.get("tool_call_id").and_then(|x| x.as_str()),
                            Some("tc-w1"),
                            "tool_call must have correct id"
                        );
                        assert_eq!(
                            params.get("name").and_then(|x| x.as_str()),
                            Some("echo"),
                            "tool_call must have correct name"
                        );
                    }
                    "tool_result" => {
                        seen_tool_result = true;
                        assert_eq!(
                            params.get("tool_call_id").and_then(|x| x.as_str()),
                            Some("tc-w1"),
                            "tool_result must have correct id"
                        );
                    }
                    "agent_message_chunk" => {
                        seen_chunk = true;
                        assert!(
                            params.get("text").is_some(),
                            "agent_message_chunk must have text"
                        );
                    }
                    _ => {}
                }
            }
        }

        // Assert the required sequence occurred.
        assert!(seen_usage_1, "must see first Usage (context_usage)");
        assert!(seen_tool_call, "must see ToolCall (tool_call)");
        assert!(seen_tool_result, "must see ToolResult (tool_result)");
        assert!(seen_usage_2, "must see second Usage (context_usage)");
        assert!(seen_chunk, "must see Chunk (agent_message_chunk)");

        // Verify the tool actually ran exactly once.
        assert_eq!(
            tool_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "echo tool must run exactly once between the two Usage events"
        );
    }

    /// A forced listener teardown drops the prompt future while it is joining
    /// the turn task. The turn task must stay owned across that drop, and the
    /// connection it belongs to must stay counted until the task's cleanup has
    /// actually returned.
    ///
    /// Without the owning guard the handle is moved out before the join, so the
    /// drop detaches the task: cleanup never starts and the count never falls.
    /// Requesting an abort is not enough either, which is why the assertion is
    /// on cleanup having ended rather than on the abort having been issued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropped_prompt_keeps_the_turn_task_owned_until_its_cleanup_ends() {
        use crate::agent::agent::Agent;
        use crate::agent::dispatcher::NativeToolDispatcher;
        use crate::observability::{NoopObserver, Observer};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
        use zeroclaw_api::model_provider::ModelProvider;
        use zeroclaw_memory::Memory;

        /// Finite cleanup that outlives the forced deadline: it starts when the
        /// provider future is dropped and returns only when the test releases
        /// it, the same shape as the listeners' `HoldOnDrop` fixture.
        struct HoldOnDrop {
            unwind_started: Arc<AtomicBool>,
            unwind_ended: Arc<AtomicBool>,
            release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }

        impl Drop for HoldOnDrop {
            fn drop(&mut self) {
                self.unwind_started.store(true, Ordering::SeqCst);
                // Bounded so a failing assertion elsewhere cannot park this
                // worker thread for the life of the test binary.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                let (lock, cvar) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return;
                    }
                    released = cvar.wait_timeout(released, remaining).unwrap().0;
                }
                self.unwind_ended.store(true, Ordering::SeqCst);
            }
        }

        struct HeldProvider {
            started: Arc<AtomicBool>,
            unwind_started: Arc<AtomicBool>,
            unwind_ended: Arc<AtomicBool>,
            release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }

        #[async_trait]
        impl ModelProvider for HeldProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                let _cleanup = HoldOnDrop {
                    unwind_started: Arc::clone(&self.unwind_started),
                    unwind_ended: Arc::clone(&self.unwind_ended),
                    release: Arc::clone(&self.release),
                };
                self.started.store(true, Ordering::SeqCst);
                std::future::pending::<()>().await;
                Ok("unreachable".to_string())
            }
        }

        impl Attributable for HeldProvider {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "held-provider"
            }
        }

        async fn wait_for(label: &str, condition: impl Fn() -> bool) {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !condition() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{label}"));
        }

        let started = Arc::new(AtomicBool::new(false));
        let unwind_started = Arc::new(AtomicBool::new(false));
        let unwind_ended = Arc::new(AtomicBool::new(false));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed"),
        );
        let agent = Agent::builder()
            .model_provider(Box::new(HeldProvider {
                started: Arc::clone(&started),
                unwind_started: Arc::clone(&unwind_started),
                unwind_ended: Arc::clone(&unwind_ended),
                release: Arc::clone(&release),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem)
            .observer(Arc::from(NoopObserver {}) as Arc<dyn Observer>)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .model_provider_name("held-provider".into())
            .agent_alias("rpc-agent".into())
            .build()
            .expect("agent builder should succeed");

        let connections = Arc::new(AtomicUsize::new(0));
        let activity = crate::rpc::ConnectionActivity::new(Arc::clone(&connections));
        assert_eq!(
            connections.load(Ordering::Relaxed),
            1,
            "the accepted connection must be counted before any prompt runs"
        );

        let cancel = CancellationToken::new();
        let turn_cancel = cancel.clone();
        let prompt_task = zeroclaw_spawn::spawn!(async move {
            let _ = execute_turn(
                Arc::new(Mutex::new(agent)),
                "hold".to_string(),
                turn_cancel,
                TurnAttribution {
                    session_key: Some("forced-drop".into()),
                    session_id: None,
                    agent_alias: "rpc-agent".into(),
                    model_provider: "held-provider".into(),
                    model: "test-model".into(),
                    channel: "rpc",
                    local_file_diffs: false,
                },
                None,
                None,
                Some(activity),
                None,
                None,
                noop,
            )
            .await;
        });

        wait_for("the prompt must reach the provider", || {
            started.load(Ordering::SeqCst)
        })
        .await;

        // The connection generation ends, then the listener's forced deadline
        // drops the prompt while it is still joining the turn task.
        cancel.cancel();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        prompt_task.abort();
        let _ = prompt_task.await;

        wait_for(
            "a dropped prompt must abort the turn task it owns, not detach it",
            || unwind_started.load(Ordering::SeqCst),
        )
        .await;
        assert!(
            !unwind_ended.load(Ordering::SeqCst),
            "the fixture must still be holding cleanup at this point"
        );
        assert_eq!(
            connections.load(Ordering::Relaxed),
            1,
            "the connection must stay counted while its turn task unwinds"
        );

        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        wait_for(
            "the connection must be released once cleanup returns",
            || connections.load(Ordering::Relaxed) == 0,
        )
        .await;
        assert!(
            unwind_ended.load(Ordering::SeqCst),
            "the count may only reach zero after the turn task's cleanup ended"
        );
    }
}

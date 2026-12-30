//! Private, poll-owned provider-attempt collection.
//!
//! A dispatch node exists only after its future or stream has actually been
//! polled.  Composite providers mark their current node before dispatching a
//! child; the immutable close-time projection then contains physical leaves
//! only, expanded when a provider reports multiple model attempts in one
//! response. This deliberately carries no request payload or error text.

use super::{
    AccountedAttempt, AttemptChargeability, AttemptUsageOutcome, InvalidUsageReason,
    UNATTRIBUTED_MODEL,
};
use crate::traits::{StreamEvent, StreamResult, TokenUsage};
use futures_util::StreamExt as _;
use parking_lot::Mutex;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use std::cell::RefCell;
use std::sync::Arc;
use zeroclaw_api::model_provider::AnthropicIncompleteError;

tokio::task_local! {
    // Goal-owned tools must not start model work whose usage the Goal cannot
    // settle. This task-local requirement does not propagate to spawned work,
    // which its owning host must separately refuse or account. Lift each
    // temporary refusal only after admission and exactly-once usage settlement
    // are proven for that caller; retain the dispatch check as a backstop.
    static GOAL_TOOL_USAGE_REQUIRED: ();
    static ACTIVE_COLLECTOR: Arc<Mutex<CollectorState>>;
    static POLL_STACK: RefCell<Vec<(usize, DispatchNodeId)>>;
    static ROUTE_STACK: RefCell<Vec<(usize, Arc<RouteIdentity>)>>;
    static CAP_STREAM_EDGE: (usize, DispatchNodeId, Arc<CapRouteStep>);
    static CAP_CHAT_INPUT: (usize, DispatchNodeId, RefCell<Option<CapRecovery>>);
    static CAP_CHAT_CURRENT: (usize, CapRecovery);
    static CAP_BRANCH: (usize, DispatchNodeId, Arc<Mutex<Option<DispatchNodeId>>>);
}

pub(super) async fn scope_goal_tool_usage<F: std::future::Future>(future: F) -> F::Output {
    GOAL_TOOL_USAGE_REQUIRED.scope((), future).await
}

pub(super) fn goal_tool_usage_required() -> bool {
    GOAL_TOOL_USAGE_REQUIRED.try_with(|()| ()).is_ok()
}

#[derive(Debug, thiserror::Error)]
#[error("Goal tool model call has no admitted usage collector")]
pub(super) struct UnaccountedGoalToolCall;

pub(super) fn require_goal_tool_collector() -> Result<(), crate::traits::NonRetryableProviderError>
{
    if goal_tool_usage_required() && ACTIVE_COLLECTOR.try_with(|_| ()).is_err() {
        return Err(unaccounted_goal_tool_error());
    }
    Ok(())
}

pub(super) fn refuse_goal_tool_private_collector()
-> Result<(), crate::traits::NonRetryableProviderError> {
    if goal_tool_usage_required() {
        return Err(unaccounted_goal_tool_error());
    }
    Ok(())
}

fn unaccounted_goal_tool_error() -> crate::traits::NonRetryableProviderError {
    crate::traits::NonRetryableProviderError::with_source(
        "Goal tool model call was not sent because its usage cannot be accounted",
        UnaccountedGoalToolCall,
    )
}

/// Immutable identity of a configured wrapper, independent of its display
/// name, served model or address before it is moved into the provider graph.
#[derive(Clone, Debug, Default)]
pub(crate) struct CapRouteOwner(Arc<()>);

impl CapRouteOwner {
    pub(crate) fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug)]
pub(crate) enum CapRouteStep {
    Reliable {
        owner: CapRouteOwner,
        model_slot: usize,
        entry_index: usize,
        requested: String,
        current: String,
        served: String,
        candidate: String,
        sole: bool,
    },
    Forward {
        owner: CapRouteOwner,
        requested: String,
        served: String,
        entry_index: usize,
    },
}

#[derive(Debug, Default)]
struct StructuredStream {
    incoming: Option<Arc<CapRouteStep>>,
    native_observed: bool,
    /// Set by a child only while this node's current poll is on the stack.
    returned_child: Option<DispatchNodeId>,
    receiver: usize,
    requested: String,
}

#[derive(Debug)]
struct CapHop {
    receiver: usize,
    requested: String,
    outgoing: Option<Arc<CapRouteStep>>,
}

#[derive(Debug)]
struct CapOrigin {
    hops: Vec<CapHop>,
    provider: String,
    error: AnthropicIncompleteError,
}

#[derive(Clone, Debug)]
pub(crate) struct CapCursor {
    origin: Arc<CapOrigin>,
    index: usize,
    pub(crate) sole: bool,
}

impl CapCursor {
    pub(crate) fn step(&self) -> Option<&CapRouteStep> {
        self.origin.hops[self.index].outgoing.as_deref()
    }

    pub(crate) fn next(mut self) -> Self {
        self.index += 1;
        self
    }

    pub(crate) fn has_reliable_child(&self) -> bool {
        self.origin.hops[self.index + 1..]
            .iter()
            .any(|hop| matches!(hop.outgoing.as_deref(), Some(CapRouteStep::Reliable { .. })))
    }

    pub(crate) fn origin(&self) -> (&str, &AnthropicIncompleteError) {
        (&self.origin.provider, &self.origin.error)
    }

    fn matches_receiver(&self, receiver: usize, requested: &str) -> bool {
        self.origin
            .hops
            .get(self.index)
            .is_some_and(|hop| hop.receiver == receiver && hop.requested == requested)
    }

    pub(crate) fn mismatch(&self) -> anyhow::Error {
        anyhow::Error::new(self.origin.error.clone()).context(CapRouteMismatch)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("native completion recovery route no longer matches the observed stream")]
pub(crate) struct CapRouteMismatch;

#[derive(Clone, Debug)]
pub(crate) enum CapRecovery {
    Witnessed(CapCursor),
    Fresh,
}

pub(crate) fn cap_recovery_current() -> Option<CapRecovery> {
    let key = ACTIVE_COLLECTOR.try_with(collector_key).ok()?;
    CAP_CHAT_CURRENT
        .try_with(|(scope, recovery)| (*scope == key).then(|| recovery.clone()))
        .ok()
        .flatten()
}

pub(crate) async fn with_cap_recovery<F: std::future::Future>(
    recovery: Option<CapRecovery>,
    future: F,
) -> F::Output {
    if recovery.is_none() {
        return future.await;
    }
    let parent = ACTIVE_COLLECTOR
        .try_with(|collector| {
            let key = collector_key(collector);
            current_node(key).map(|parent| (key, parent))
        })
        .ok()
        .flatten();
    if let Some((key, parent)) = parent {
        CAP_CHAT_INPUT
            .scope((key, parent, RefCell::new(recovery)), future)
            .await
    } else {
        future.await
    }
}

/// The outer dispatch consumes the prepared route once. Each actual child
/// gets a separately scoped grant for its occurrence, not the parent's slot.
pub(crate) fn cap_recovery_for_chat(
    receiver: usize,
    model: &str,
) -> anyhow::Result<Option<CapRecovery>> {
    let Ok(key) = ACTIVE_COLLECTOR.try_with(collector_key) else {
        return Ok(None);
    };
    let parent = current_node(key);
    let recovery = if parent.is_none() {
        ACTIVE_COLLECTOR
            .try_with(|collector| collector.lock().cap_prepared.take())
            .ok()
            .flatten()
            .map(CapRecovery::Witnessed)
    } else {
        match CAP_CHAT_INPUT
            .try_with(|(scope, from, input)| {
                (*scope == key && parent == Some(*from))
                    .then(|| input.borrow_mut().take())
                    .flatten()
            })
            .ok()
            .flatten()
        {
            Some(recovery) => Some(recovery),
            None => match cap_recovery_current() {
                Some(CapRecovery::Witnessed(cursor)) => return Err(cursor.mismatch()),
                recovery => recovery,
            },
        }
    };
    if let Some(CapRecovery::Witnessed(cursor)) = &recovery
        && !cursor.matches_receiver(receiver, model)
    {
        return Err(cursor.mismatch());
    }
    Ok(recovery)
}

pub(crate) struct CapBranchResult {
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) delegated: bool,
}

pub(crate) fn mark_cap_walk() {
    let _ = ACTIVE_COLLECTOR.try_with(|collector| {
        if let Some(id) = current_node(collector_key(collector))
            && let Some(node) = collector.lock().nodes.get_mut(id.0)
        {
            node.cap_walk = true;
        }
    });
}

/// Prove what happened under this particular child dispatch, not what happened
/// elsewhere in the collector since the parent started its call.
pub(crate) async fn cap_recovery_branch<F: std::future::Future>(
    recovery: Option<CapRecovery>,
    future: F,
) -> (F::Output, Option<CapBranchResult>) {
    if recovery.is_none() {
        return (future.await, None);
    }
    let context = ACTIVE_COLLECTOR
        .try_with(|collector| {
            let key = collector_key(collector);
            current_node(key).map(|parent| (Arc::clone(collector), key, parent))
        })
        .ok()
        .flatten();
    let Some((collector, key, parent)) = context else {
        return (future.await, None);
    };
    let root = Arc::new(Mutex::new(None));
    let result = CAP_BRANCH
        .scope(
            (key, parent, Arc::clone(&root)),
            with_cap_recovery(recovery, future),
        )
        .await;
    let Some(root) = *root.lock() else {
        return (result, None);
    };
    let state = collector.lock();
    let actual = state
        .nodes
        .iter()
        .enumerate()
        .skip(root.0)
        .rev()
        .find_map(|(index, node)| {
            if node.composite || node.suppressed {
                return None;
            }
            let mut at = DispatchNodeId(index);
            let mut delegated = false;
            while at.0 > root.0 {
                let node = state.nodes.get(at.0)?;
                delegated |= node.cap_walk;
                at = node.parent?;
            }
            (at == root).then(|| CapBranchResult {
                provider: node.provider_ref.clone(),
                model: node.model.clone(),
                delegated: delegated || state.nodes[root.0].cap_walk,
            })
        });
    (result, actual)
}

pub(crate) fn poll_cap_chat<T>(recovery: Option<&CapRecovery>, poll: impl FnOnce() -> T) -> T {
    if let Some(recovery) = recovery
        && let Ok(key) = ACTIVE_COLLECTOR.try_with(collector_key)
    {
        return CAP_CHAT_CURRENT.sync_scope((key, recovery.clone()), poll);
    }
    poll()
}

pub(crate) fn cap_forward(
    owner: &CapRouteOwner,
    requested: &str,
    served: &str,
    selected_index: usize,
) -> anyhow::Result<Option<CapRecovery>> {
    match cap_recovery_current() {
        Some(CapRecovery::Witnessed(cursor)) => {
            if !matches!(cursor.step(), Some(CapRouteStep::Forward {
                owner: actual, requested: before, served: after, entry_index,
            }) if owner.matches(actual) && requested == before && served == after
                && *entry_index == selected_index)
            {
                return Err(cursor.mismatch());
            }
            Ok(Some(CapRecovery::Witnessed(cursor.next())))
        }
        recovery => Ok(recovery),
    }
}

#[derive(Debug)]
struct RouteIdentity {
    provider_ref: String,
    model: String,
}

fn collector_key(collector: &Arc<Mutex<CollectorState>>) -> usize {
    Arc::as_ptr(collector) as usize
}

fn current_node(key: usize) -> Option<DispatchNodeId> {
    POLL_STACK
        .try_with(|stack| {
            stack
                .borrow()
                .iter()
                .rev()
                .find_map(|(scope, node)| (*scope == key).then_some(*node))
        })
        .ok()
        .flatten()
}

struct PollFrame(usize, DispatchNodeId);
impl Drop for PollFrame {
    fn drop(&mut self) {
        let _ = POLL_STACK.try_with(|stack| {
            let popped = stack.borrow_mut().pop();
            debug_assert_eq!(popped, Some((self.0, self.1)));
        });
    }
}

struct RouteFrame(bool);
impl Drop for RouteFrame {
    fn drop(&mut self) {
        if self.0 {
            let _ = ROUTE_STACK.try_with(|routes| {
                routes.borrow_mut().pop();
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DispatchNodeId(usize);

/// One earlier attempt reported inside a completed provider response.
#[derive(Debug, Clone)]
pub(crate) struct IterationRecord {
    pub(crate) model: Option<String>,
    pub(crate) usage: Option<TokenUsage>,
    pub(crate) well_formed: bool,
    pub(crate) chargeability: AttemptChargeability,
}

/// The returned attempt and whether its usage observations agree and
/// earlier entries cover the visible handoffs.
#[derive(Debug, Clone)]
pub(crate) struct TerminalRecord {
    pub(crate) model: Option<String>,
    pub(crate) settled: bool,
    pub(crate) malformed: bool,
    pub(crate) observation: Option<TokenUsage>,
    pub(crate) chargeability: AttemptChargeability,
}

/// Payload-free usage observations attached by the wire owner after decoding.
#[derive(Debug, Clone)]
pub(crate) struct UsageChain {
    pub(crate) prior: Vec<IterationRecord>,
    pub(crate) terminal: TerminalRecord,
}

#[derive(Debug)]
struct Node {
    parent: Option<DispatchNodeId>,
    provider_ref: String,
    model: String,
    composite: bool,
    suppressed: bool,
    finalized: bool,
    string_usage_eligible: bool,
    native_incomplete: bool,
    /// A successful stream reported malformed or incomplete usage. Subsequent
    /// ordinary usage events must not turn its lower bound into a final total.
    stream_usage_untrusted: bool,
    /// The wire owner proved final usage for this rejected attempt.
    /// Later lower-bound observations cannot replace it.
    native_final: bool,
    outcome: Option<AttemptUsageOutcome>,
    chain: Option<UsageChain>,
    stream: Option<Box<StructuredStream>>,
    cap_walk: bool,
}

/// Keep decoded invalid observations while treating complete usage on an
/// unfinished leaf as a lower bound.
fn unfinished_observation(outcome: AttemptUsageOutcome) -> AttemptUsageOutcome {
    match outcome {
        AttemptUsageOutcome::Complete(usage) => AttemptUsageOutcome::OutcomeUnknown {
            observed: Some(usage),
        },
        invalid @ AttemptUsageOutcome::Invalid { .. } => invalid,
        other => AttemptUsageOutcome::OutcomeUnknown {
            observed: other.observed_usage(),
        },
    }
}

/// One usage outcome and its attribution from an expanded transport leaf.
struct ExpandedOutcome {
    model: Option<String>,
    outcome: AttemptUsageOutcome,
    chargeability: AttemptChargeability,
}

/// Project one transport leaf into its reported model attempts. `None` is an
/// unknown model, distinct from a real model named `(unattributed)`.
fn expanded_outcomes(node: &Node) -> Vec<ExpandedOutcome> {
    let Some(chain) = &node.chain else {
        return vec![ExpandedOutcome {
            model: Some(node.model.clone()),
            outcome: node
                .outcome
                .clone()
                .unwrap_or(AttemptUsageOutcome::OutcomeUnknown { observed: None }),
            chargeability: AttemptChargeability::Billable,
        }];
    };

    let mut attempts = Vec::with_capacity(chain.prior.len() + 1);
    for entry in &chain.prior {
        let mut outcome = classify_usage(entry.usage.clone());
        if node.string_usage_eligible
            && !entry.well_formed
            && let Some(observed) = &entry.usage
        {
            outcome = AttemptUsageOutcome::Invalid {
                observed: observed.clone(),
                reason: InvalidUsageReason::MalformedUsage,
            };
        } else if entry.model.is_none() || !entry.well_formed {
            outcome = match outcome {
                AttemptUsageOutcome::Complete(usage) => AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(usage),
                },
                other => other,
            };
        }
        if !node.finalized || node.native_incomplete {
            outcome = unfinished_observation(outcome);
        }
        attempts.push(ExpandedOutcome {
            model: entry.model.clone(),
            outcome,
            chargeability: entry.chargeability,
        });
    }

    let mut terminal = if node.native_incomplete {
        node.outcome
            .clone()
            .unwrap_or(AttemptUsageOutcome::OutcomeUnknown { observed: None })
    } else if node.string_usage_eligible
        && chain.terminal.malformed
        && let Some(observed) = &chain.terminal.observation
    {
        AttemptUsageOutcome::Invalid {
            observed: observed.clone(),
            reason: InvalidUsageReason::MalformedUsage,
        }
    } else if chain.terminal.settled {
        node.outcome
            .clone()
            .unwrap_or(AttemptUsageOutcome::OutcomeUnknown { observed: None })
    } else if node.string_usage_eligible
        && let Some(AttemptUsageOutcome::Invalid { observed, reason }) = &node.outcome
    {
        // Ambiguous model attribution does not erase a malformed-wire
        // diagnosis already established by the decoder.
        AttemptUsageOutcome::Invalid {
            observed: chain
                .terminal
                .observation
                .as_ref()
                .unwrap_or(observed)
                .clone(),
            reason: *reason,
        }
    } else {
        match classify_usage(chain.terminal.observation.clone()) {
            AttemptUsageOutcome::Complete(usage) => AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(usage),
            },
            other => other,
        }
    };
    if !node.finalized
        && !node.native_incomplete
        && !matches!(terminal, AttemptUsageOutcome::Invalid { .. })
    {
        // A decoded terminal observation remains a lower bound when valid,
        // or retains its invalid counters and reason.
        terminal = match terminal.observed_usage() {
            Some(observed) => AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(observed),
            },
            None => unfinished_observation(classify_usage(chain.terminal.observation.clone())),
        };
    }
    attempts.push(ExpandedOutcome {
        model: chain.terminal.model.clone(),
        outcome: terminal,
        chargeability: chain.terminal.chargeability,
    });
    attempts
}

#[derive(Debug, Default)]
struct CollectorState {
    closed: bool,
    logical_success: bool,
    capture_string_usage: bool,
    nodes: Vec<Node>,
    returned_cap: Option<(DispatchNodeId, DispatchNodeId)>,
    cap_prepared: Option<CapCursor>,
    cap_used: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CallAccountingCollector {
    state: Arc<Mutex<CollectorState>>,
}

impl CallAccountingCollector {
    pub(crate) fn with_string_usage() -> Self {
        let collector = Self::default();
        collector.state.lock().capture_string_usage = true;
        collector
    }

    pub(crate) fn prepare_cap(&self, error: &AnthropicIncompleteError) -> bool {
        if !error.recovery_eligible
            || !ACTIVE_COLLECTOR
                .try_with(|active| Arc::ptr_eq(active, &self.state))
                .unwrap_or(false)
        {
            return false;
        }
        let mut state = self.state.lock();
        let Some((root, leaf)) = state.returned_cap.take() else {
            return false;
        };
        if state.closed
            || state.cap_used
            || state.nodes.iter().enumerate().any(|(index, node)| {
                index != root.0 && node.parent.is_none() && node.stream.is_some()
            })
        {
            return false;
        }
        let Some(hops) = state.cap_hops(root, leaf) else {
            return false;
        };
        state.cap_used = true;
        state.cap_prepared = Some(CapCursor {
            origin: Arc::new(CapOrigin {
                hops,
                provider: state.nodes[leaf.0].provider_ref.clone(),
                error: error.clone(),
            }),
            index: 0,
            sole: true,
        });
        true
    }

    pub(crate) async fn scope<F: std::future::Future>(&self, future: F) -> F::Output {
        ACTIVE_COLLECTOR
            .scope(
                Arc::clone(&self.state),
                POLL_STACK.scope(
                    RefCell::new(Vec::new()),
                    ROUTE_STACK.scope(RefCell::new(Vec::new()), future),
                ),
            )
            .await
    }

    pub(crate) fn mark_logical_success(&self) {
        let mut state = self.state.lock();
        if !state.closed {
            state.logical_success = true;
        }
    }

    pub(crate) fn close(&self) -> (Vec<AccountedAttempt>, Option<(String, String)>) {
        self.close_filtered(false)
    }

    pub(crate) fn close_native_incomplete(&self) -> Vec<AccountedAttempt> {
        self.close_filtered(true).0
    }

    fn close_filtered(
        &self,
        native_incomplete_only: bool,
    ) -> (Vec<AccountedAttempt>, Option<(String, String)>) {
        let (nodes, logical_success) = {
            let mut state = self.state.lock();
            if state.closed {
                return (Vec::new(), None);
            }
            state.closed = true;
            state.cap_prepared = None;
            for node in &mut state.nodes {
                if !node.finalized && !node.native_incomplete {
                    node.outcome = Some(AttemptUsageOutcome::OutcomeUnknown {
                        observed: node
                            .outcome
                            .as_ref()
                            .and_then(AttemptUsageOutcome::observed_usage),
                    });
                }
            }
            (std::mem::take(&mut state.nodes), state.logical_success)
        };
        let successful_route = if logical_success && !native_incomplete_only {
            nodes
                .iter()
                .rev()
                .find(|node| {
                    node.finalized
                        && !node.composite
                        && !node.suppressed
                        && !node.native_incomplete
                        && !matches!(
                            node.outcome,
                            Some(AttemptUsageOutcome::RejectedBeforeGeneration)
                        )
                })
                .map(|node| (node.provider_ref.clone(), node.model.clone()))
        } else {
            None
        };
        let attempts = nodes
            .into_iter()
            .filter(|node| {
                !node.composite
                    && !node.suppressed
                    && (!native_incomplete_only || node.native_incomplete)
            })
            .flat_map(|node| {
                let provider_ref = node.provider_ref.clone();
                expanded_outcomes(&node)
                    .into_iter()
                    .map(
                        move |ExpandedOutcome {
                                  model,
                                  outcome,
                                  chargeability,
                              }| {
                            let model_attributed = model.is_some();
                            AccountedAttempt::new(
                                provider_ref.clone(),
                                model.unwrap_or_else(|| UNATTRIBUTED_MODEL.to_string()),
                                model_attributed,
                                outcome,
                                chargeability,
                            )
                        },
                    )
                    .collect::<Vec<_>>()
            })
            .collect();
        (attempts, successful_route)
    }
}

impl CollectorState {
    fn cap_hops(&self, root: DispatchNodeId, leaf: DispatchNodeId) -> Option<Vec<CapHop>> {
        let mut result = Vec::new();
        let mut id = leaf;
        let mut outgoing = None;
        let mut has_reliable = false;
        loop {
            let node = self.nodes.get(id.0)?;
            let stream = node.stream.as_ref()?;
            if node.suppressed || (id != leaf && !node.composite) {
                return None;
            }
            result.push(CapHop {
                receiver: stream.receiver,
                requested: stream.requested.clone(),
                outgoing,
            });
            if id == root {
                break;
            }
            let parent = node.parent?;
            // A verified stream path is a chain of single-child dispatches,
            // not a candidate chosen from several competing producers.
            if self
                .nodes
                .iter()
                .filter(|other| other.parent == Some(parent))
                .count()
                != 1
            {
                return None;
            }
            let step = stream.incoming.as_ref()?;
            let (requested, served) = match step.as_ref() {
                CapRouteStep::Reliable {
                    requested, served, ..
                }
                | CapRouteStep::Forward {
                    requested, served, ..
                } => (requested, served),
            };
            let parent_stream = self.nodes.get(parent.0)?.stream.as_ref()?;
            if requested != &parent_stream.requested || served != &stream.requested {
                return None;
            }
            has_reliable |= matches!(step.as_ref(), CapRouteStep::Reliable { .. });
            outgoing = Some(Arc::clone(step));
            id = parent;
        }
        result.reverse();
        has_reliable.then_some(result)
    }
}

/// A first-poll lease.  It owns no lock while an inner provider is polled.
pub(crate) struct AttemptLease {
    collector: Arc<Mutex<CollectorState>>,
    node: DispatchNodeId,
}

pub(crate) enum AttemptState {
    Unstarted { provider_ref: String, model: String },
    Active(AttemptLease),
    Disabled,
}

impl AttemptState {
    pub(crate) fn unstarted(provider_ref: String, model: String) -> Self {
        Self::Unstarted {
            provider_ref,
            model,
        }
    }

    pub(crate) fn start(&mut self) {
        self.start_kind(None);
    }

    pub(crate) fn start_structured(&mut self, receiver: usize) {
        self.start_kind(Some(receiver));
    }

    fn start_kind(&mut self, structured: Option<usize>) {
        if !matches!(self, Self::Unstarted { .. }) {
            return;
        }
        let Self::Unstarted {
            provider_ref,
            model,
        } = std::mem::replace(self, Self::Disabled)
        else {
            unreachable!("the unstarted guard above must hold");
        };
        *self = match AttemptLease::begin_kind(provider_ref, model, structured) {
            Some(lease) => Self::Active(lease),
            None => Self::Disabled,
        };
    }

    pub(crate) fn lease(&self) -> Option<&AttemptLease> {
        match self {
            Self::Active(lease) => Some(lease),
            Self::Unstarted { .. } | Self::Disabled => None,
        }
    }
}

impl AttemptLease {
    /// Only a String dispatch poll may opt its own node into observation.
    pub(crate) fn enable_string_usage(&self) {
        let mut state = self.collector.lock();
        if state.closed || !state.capture_string_usage {
            return;
        }
        if let Some(node) = state.nodes.get_mut(self.node.0)
            && !node.finalized
        {
            node.string_usage_eligible = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn begin(provider_ref: String, model: String) -> Option<Self> {
        Self::begin_kind(provider_ref, model, None)
    }

    fn begin_kind(provider_ref: String, model: String, structured: Option<usize>) -> Option<Self> {
        ACTIVE_COLLECTOR
            .try_with(|collector| {
                let mut state = collector.lock();
                if state.closed {
                    return None;
                }
                let key = collector_key(collector);
                let synchronous_parent = POLL_STACK
                    .try_with(|stack| {
                        stack
                            .borrow()
                            .iter()
                            .rev()
                            .find_map(|(stack_key, node)| (*stack_key == key).then_some(*node))
                    })
                    .ok()
                    .flatten();
                let parent = synchronous_parent;
                let node = DispatchNodeId(state.nodes.len());
                let _ = CAP_BRANCH.try_with(|(scope, from, root)| {
                    if *scope == key && parent == Some(*from) {
                        let mut root = root.lock();
                        if root.is_none() {
                            *root = Some(node);
                        }
                    }
                });
                let route = ROUTE_STACK
                    .try_with(|routes| {
                        routes.borrow().iter().rev().find_map(|(route_key, route)| {
                            (*route_key == key)
                                .then(|| (route.provider_ref.clone(), route.model.clone()))
                        })
                    })
                    .ok()
                    .flatten();
                let stream = structured.map(|receiver| {
                    let incoming = CAP_STREAM_EDGE
                        .try_with(|(scope, from, step)| {
                            (*scope == key && parent == Some(*from)).then(|| Arc::clone(step))
                        })
                        .ok()
                        .flatten();
                    Box::new(StructuredStream {
                        incoming,
                        receiver,
                        requested: model.clone(),
                        ..Default::default()
                    })
                });
                let (provider_ref, model) = route.unwrap_or((provider_ref, model));
                state.nodes.push(Node {
                    parent,
                    provider_ref,
                    model,
                    composite: false,
                    suppressed: false,
                    finalized: false,
                    string_usage_eligible: false,
                    native_incomplete: false,
                    stream_usage_untrusted: false,
                    native_final: false,
                    outcome: None,
                    chain: None,
                    stream,
                    cap_walk: false,
                });
                if let Some(parent) = parent {
                    state.nodes[parent.0].composite = true;
                }
                Some(Self {
                    collector: Arc::clone(collector),
                    node,
                })
            })
            .ok()
            .flatten()
    }

    pub(crate) fn poll_scope<R>(&self, poll: impl FnOnce() -> R) -> R {
        let key = collector_key(&self.collector);
        let _ = POLL_STACK.try_with(|stack| stack.borrow_mut().push((key, self.node)));
        let _frame = PollFrame(key, self.node);
        poll()
    }

    pub(crate) fn poll_structured(
        &self,
        poll: impl FnOnce() -> std::task::Poll<Option<StreamResult<StreamEvent>>>,
    ) -> std::task::Poll<Option<StreamResult<StreamEvent>>> {
        if let Some(stream) = self
            .collector
            .lock()
            .nodes
            .get_mut(self.node.0)
            .and_then(|node| node.stream.as_mut())
        {
            stream.returned_child = None;
        }
        let result = self.poll_scope(poll);
        if matches!(&result, std::task::Poll::Ready(Some(Err(
            crate::traits::StreamError::AnthropicIncomplete(error)
        ))) if error.recovery_eligible)
        {
            let mut state = self.collector.lock();
            let Some(node) = state.nodes.get(self.node.0) else {
                return result;
            };
            let Some(stream) = &node.stream else {
                return result;
            };
            let leaf = if node.composite {
                stream.returned_child
            } else if stream.native_observed && !node.suppressed {
                Some(self.node)
            } else {
                None
            };
            if let Some(leaf) = leaf {
                if let Some(parent) = node.parent {
                    if stream.incoming.is_some()
                        && let Some(parent) = state.nodes[parent.0].stream.as_mut()
                    {
                        parent.returned_child = Some(leaf);
                    }
                } else {
                    state.returned_cap = Some((self.node, leaf));
                }
            }
        }
        result
    }

    pub(crate) fn finish_response(&self, usage: Option<TokenUsage>) {
        let mut state = self.collector.lock();
        if state.closed {
            return;
        }
        if let Some(node) = state.nodes.get_mut(self.node.0) {
            if !node.native_incomplete {
                node.outcome = Some(classify_usage(usage));
            }
            node.finalized = true;
        }
    }

    pub(crate) fn finish_string_response(&self) {
        let mut state = self.collector.lock();
        if state.closed {
            return;
        }
        if let Some(node) = state.nodes.get_mut(self.node.0) {
            if !node.native_incomplete && (!node.string_usage_eligible || node.outcome.is_none()) {
                node.outcome = Some(AttemptUsageOutcome::Missing);
            }
            node.finalized = true;
        }
    }

    pub(crate) fn finish_error_with_usage(&self, usage: Option<TokenUsage>) {
        let Some(usage) = usage else {
            self.set_unknown();
            return;
        };
        match classify_usage(Some(usage)) {
            AttemptUsageOutcome::Complete(usage) => self.set_unknown_with_observed(Some(usage)),
            AttemptUsageOutcome::Invalid { .. }
            | AttemptUsageOutcome::Missing
            | AttemptUsageOutcome::RejectedBeforeGeneration
            | AttemptUsageOutcome::OutcomeUnknown { .. } => self.set_unknown_with_observed(None),
        }
    }

    pub(crate) fn record_native_incomplete(&self, usage: Option<TokenUsage>) {
        observe_native_incomplete(
            &self.collector,
            self.node,
            usage,
            false,
            NativeUsageEvidence::LowerBound,
        );
    }

    pub(crate) fn observe_stream_usage(&self, usage: TokenUsage) {
        self.set_outcome(classify_usage(Some(usage)));
    }

    pub(crate) fn finish_stream(&self) {
        let mut state = self.collector.lock();
        if state.closed {
            return;
        }
        let Some(node) = state.nodes.get_mut(self.node.0) else {
            return;
        };
        if node.outcome.is_none() {
            node.outcome = Some(AttemptUsageOutcome::Missing);
        }
        node.finalized = true;
        if node.parent.is_none() {
            state.logical_success = true;
        }
    }

    pub(crate) fn set_unknown(&self) {
        self.set_unknown_with_observed(None);
    }

    fn set_unknown_with_observed(&self, observed: Option<TokenUsage>) {
        let mut state = self.collector.lock();
        if state.closed {
            return;
        }
        let Some(node) = state.nodes.get_mut(self.node.0) else {
            return;
        };
        if !node.finalized && !node.native_incomplete {
            if node.string_usage_eligible
                && matches!(node.outcome, Some(AttemptUsageOutcome::Invalid { .. }))
            {
                // A rejected String response can still contain an invalid
                // usage observation with trustworthy independent dimensions.
                node.finalized = true;
                return;
            }
            node.outcome = Some(AttemptUsageOutcome::OutcomeUnknown {
                observed: observed.or_else(|| {
                    node.outcome
                        .as_ref()
                        .and_then(AttemptUsageOutcome::observed_usage)
                }),
            });
        }
    }

    fn set_outcome(&self, outcome: AttemptUsageOutcome) {
        let mut state = self.collector.lock();
        if state.closed {
            return;
        }
        if let Some(node) = state.nodes.get_mut(self.node.0)
            && !node.finalized
            && !node.native_incomplete
            && !node.stream_usage_untrusted
        {
            node.outcome = Some(outcome);
        }
    }
}

/// Record an observation only on the currently polled eligible physical leaf.
pub(crate) fn observe_string_outcome(outcome: AttemptUsageOutcome) {
    let _ = ACTIVE_COLLECTOR.try_with(|collector| {
        let key = collector_key(collector);
        let node = POLL_STACK
            .try_with(|stack| {
                stack
                    .borrow()
                    .iter()
                    .rev()
                    .find_map(|(stack_key, node)| (*stack_key == key).then_some(*node))
            })
            .ok()
            .flatten();
        let Some(node) = node else { return };
        let mut state = collector.lock();
        if state.closed {
            return;
        }
        if let Some(node) = state.nodes.get_mut(node.0)
            && node.string_usage_eligible
            && !node.composite
            && !node.suppressed
            && !node.finalized
            && !node.native_incomplete
        {
            node.outcome = Some(outcome);
        }
    });
}

pub(crate) fn observe_string_usage(usage: Option<TokenUsage>) {
    if usage.is_some() {
        observe_string_outcome(classify_usage(usage));
    }
}

pub(crate) fn observe_malformed_string_usage(observed: TokenUsage) {
    observe_invalid_string_usage(observed, InvalidUsageReason::MalformedUsage);
}

pub(crate) fn observe_invalid_string_usage(observed: TokenUsage, reason: InvalidUsageReason) {
    observe_string_outcome(AttemptUsageOutcome::Invalid { observed, reason });
}

pub(crate) fn string_usage_observation_enabled() -> bool {
    let mut eligible = false;
    with_current_open_leaf(|node| eligible = node.string_usage_eligible);
    eligible
}

pub(crate) fn has_open_attempt() -> bool {
    let mut open = false;
    with_current_open_leaf(|_| open = true);
    open
}

/// A wire owner can recover independent counts after strict JSON decoding
/// rejects a response. This is not a second response parser or a retry.
pub(crate) trait ObserveRejectedStringWire {
    fn observe_rejected_usage(wire: &serde_json::Value);
}

pub(crate) fn observe_rejected_string_wire<T: ObserveRejectedStringWire>(body: &[u8]) {
    if string_usage_observation_enabled()
        && let Ok(wire) = serde_json::from_slice(body)
    {
        T::observe_rejected_usage(&wire);
    }
}

pub(crate) fn observe_completed_string_wire_rejection<T: ObserveRejectedStringWire>(body: &[u8]) {
    observe_rejected_string_wire::<T>(body);
    finish_current_string_attempt_after_completed_response();
}

pub(crate) struct StringWireResponse<T>(pub(crate) T);

impl<'de, T> Deserialize<'de> for StringWireResponse<T>
where
    T: DeserializeOwned + ObserveRejectedStringWire,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !string_usage_observation_enabled() {
            return T::deserialize(deserializer).map(Self);
        }
        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        let decoded = serde_json::from_str::<T>(raw.get());
        if decoded.is_err() {
            observe_rejected_string_wire::<T>(raw.get().as_bytes());
        }
        decoded.map(Self).map_err(serde::de::Error::custom)
    }
}

/// Decode the three legacy OpenAI-style String usage objects independently so
/// a bad optional field cannot break text parsing or erase valid dimensions.
/// As with the structured response, a null optional field is absent, not zero.
pub(crate) fn observe_raw_string_usage(raw: Option<&serde_json::Value>, cached: bool) {
    observe_string_usage_fields(
        raw,
        "prompt_tokens",
        "completion_tokens",
        cached.then_some("prompt_tokens_details"),
    );
}

pub(crate) fn observe_responses_string_usage(raw: Option<&serde_json::Value>) {
    observe_string_usage_fields(
        raw,
        "input_tokens",
        "output_tokens",
        Some("input_tokens_details"),
    );
}

pub(crate) fn observe_string_usage_fields(
    raw: Option<&serde_json::Value>,
    input_field: &str,
    output_field: &str,
    cache_field: Option<&str>,
) {
    if let Some(observation) =
        project_string_usage_fields(raw, input_field, output_field, cache_field)
    {
        observe_string_outcome(observation);
    }
}

pub(crate) fn project_string_usage_fields(
    raw: Option<&serde_json::Value>,
    input_field: &str,
    output_field: &str,
    cache_field: Option<&str>,
) -> Option<AttemptUsageOutcome> {
    let raw = raw.filter(|value| !value.is_null())?;
    fn number(value: Option<&serde_json::Value>, malformed: &mut bool) -> Option<u64> {
        match value {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(n) => Some(n),
                None => {
                    *malformed = true;
                    None
                }
            },
        }
    }
    let mut malformed = false;
    let object = raw.as_object();
    let input = number(object.and_then(|o| o.get(input_field)), &mut malformed);
    let output = number(object.and_then(|o| o.get(output_field)), &mut malformed);
    let cache = match cache_field.and_then(|key| object.and_then(|o| o.get(key))) {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Object(details)) => {
            number(details.get("cached_tokens"), &mut malformed)
        }
        Some(_) => {
            malformed = true;
            None
        }
    };
    if object.is_none() {
        malformed = true;
    }
    let usage = TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cache,
        ..Default::default()
    };
    Some(if malformed {
        AttemptUsageOutcome::Invalid {
            observed: usage,
            reason: InvalidUsageReason::MalformedUsage,
        }
    } else {
        classify_usage(Some(usage))
    })
}

/// A non-owning capability to publish native-stream usage evidence on the
/// exact first-polled attempt, including from a detached stream reader.
/// Unlike the poll lease, dropping this handle never settles the attempt.
pub(crate) struct NativeIncompleteObserver {
    collector: Arc<Mutex<CollectorState>>,
    node: DispatchNodeId,
}

impl NativeIncompleteObserver {
    pub(crate) fn current() -> Option<Self> {
        ACTIVE_COLLECTOR
            .try_with(|collector| {
                let key = collector_key(collector);
                let node = POLL_STACK
                    .try_with(|stack| {
                        stack
                            .borrow()
                            .iter()
                            .rev()
                            .find_map(|(stack_key, node)| (*stack_key == key).then_some(*node))
                    })
                    .ok()
                    .flatten()?;
                Some(Self {
                    collector: Arc::clone(collector),
                    node,
                })
            })
            .ok()
            .flatten()
    }

    pub(crate) fn record(&self, usage: Option<TokenUsage>) {
        observe_native_incomplete(
            &self.collector,
            self.node,
            usage,
            true,
            NativeUsageEvidence::LowerBound,
        );
    }

    /// Retain known usage from a successful stream without certifying it as
    /// complete or treating the response as a rejected output-limit attempt.
    pub(crate) fn record_untrusted_stream_usage(&self, usage: Option<TokenUsage>) {
        let mut state = self.collector.lock();
        if state.closed {
            return;
        }
        if let Some(node) = state.nodes.get_mut(self.node.0)
            && !node.finalized
            && !node.native_incomplete
        {
            node.stream_usage_untrusted = true;
            node.outcome = Some(AttemptUsageOutcome::OutcomeUnknown {
                observed: usage.or_else(|| {
                    node.outcome
                        .as_ref()
                        .and_then(AttemptUsageOutcome::observed_usage)
                }),
            });
        }
    }

    /// Called by the wire reader only after it verifies the terminal envelope.
    pub(crate) fn record_final(&self, usage: Option<TokenUsage>) {
        observe_native_incomplete(
            &self.collector,
            self.node,
            usage,
            true,
            NativeUsageEvidence::Final,
        );
    }
}

/// Record final usage from a decoded JSON response, not from its propagated error.
pub(crate) fn record_current_final_output_limit_usage(usage: Option<TokenUsage>) {
    if let Some(observer) = NativeIncompleteObserver::current() {
        observe_native_incomplete(
            &observer.collector,
            observer.node,
            usage,
            false,
            NativeUsageEvidence::Final,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeUsageEvidence {
    LowerBound,
    Final,
}

fn observe_native_incomplete(
    collector: &Mutex<CollectorState>,
    node: DispatchNodeId,
    usage: Option<TokenUsage>,
    producer: bool,
    evidence: NativeUsageEvidence,
) {
    let mut state = collector.lock();
    if state.closed {
        return;
    }
    if let Some(node) = state.nodes.get_mut(node.0)
        && !node.composite
        && !node.suppressed
        && !node.finalized
    {
        node.native_incomplete = true;
        if producer && let Some(stream) = node.stream.as_mut() {
            stream.native_observed = true;
        }
        if node.native_final {
            return;
        }
        if usage.is_some() || node.outcome.is_none() {
            let classified = match usage {
                Some(usage) if usage.cache_creation_input_tokens.is_some() => {
                    classify_reported_usage(usage)
                }
                usage => classify_usage(usage),
            };
            node.outcome = Some(match classified {
                AttemptUsageOutcome::Complete(usage) if evidence == NativeUsageEvidence::Final => {
                    node.native_final = true;
                    AttemptUsageOutcome::Complete(usage)
                }
                AttemptUsageOutcome::Complete(usage) => AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(usage),
                },
                invalid @ AttemptUsageOutcome::Invalid { .. } => invalid,
                _ => AttemptUsageOutcome::OutcomeUnknown { observed: None },
            });
        }
    }
}

pub(crate) fn exact_route_future<F>(
    provider_ref: String,
    model: String,
    future: F,
) -> impl std::future::Future<Output = F::Output>
where
    F: std::future::Future,
{
    let mut future = Box::pin(future);
    let route = Arc::new(RouteIdentity {
        provider_ref,
        model,
    });
    futures_util::future::poll_fn(move |cx| {
        let key = ACTIVE_COLLECTOR.try_with(collector_key).ok();
        let pushed = if let Some(key) = key {
            ROUTE_STACK
                .try_with(|routes| routes.borrow_mut().push((key, Arc::clone(&route))))
                .is_ok()
        } else {
            false
        };
        let _frame = RouteFrame(pushed);
        future.as_mut().poll(cx)
    })
}

pub(crate) fn exact_route_stream<T>(
    provider_ref: String,
    model: String,
    stream: futures_util::stream::BoxStream<'static, T>,
) -> futures_util::stream::BoxStream<'static, T>
where
    T: Send + 'static,
{
    let mut stream = stream;
    let route = Arc::new(RouteIdentity {
        provider_ref,
        model,
    });
    futures_util::stream::poll_fn(move |cx| {
        let key = ACTIVE_COLLECTOR.try_with(collector_key).ok();
        let pushed = if let Some(key) = key {
            ROUTE_STACK
                .try_with(|routes| routes.borrow_mut().push((key, Arc::clone(&route))))
                .is_ok()
        } else {
            false
        };
        let _frame = RouteFrame(pushed);
        stream.as_mut().poll_next(cx)
    })
    .boxed()
}

/// Recognized forwarding is installed only while the selected child is
/// polled. A first-poll child can't inherit an edge from a different parent.
pub(crate) fn cap_route_stream(
    step: CapRouteStep,
    mut stream: futures_util::stream::BoxStream<'static, StreamResult<StreamEvent>>,
) -> futures_util::stream::BoxStream<'static, StreamResult<StreamEvent>> {
    let step = Arc::new(step);
    futures_util::stream::poll_fn(move |cx| {
        let parent = ACTIVE_COLLECTOR
            .try_with(|collector| {
                let key = collector_key(collector);
                current_node(key).map(|parent| (key, parent))
            })
            .ok()
            .flatten();
        mark_current_composite();
        if let Some((key, parent)) = parent {
            CAP_STREAM_EDGE.sync_scope((key, parent, Arc::clone(&step)), || {
                stream.as_mut().poll_next(cx)
            })
        } else {
            stream.as_mut().poll_next(cx)
        }
    })
    .boxed()
}

impl Drop for AttemptLease {
    fn drop(&mut self) {
        self.set_unknown();
    }
}

/// Mark the currently polled dispatch provider as a composite.  Calls outside
/// a scoped dispatch are intentionally harmless for ordinary trait callers.
pub(crate) fn mark_current_composite() {
    let _ = ACTIVE_COLLECTOR.try_with(|collector| {
        let key = collector_key(collector);
        let node = current_node(key);
        let Some(node) = node else {
            return;
        };
        let mut state = collector.lock();
        if !state.closed
            && let Some(current) = state.nodes.get_mut(node.0)
        {
            current.composite = true;
        }
    });
}

/// Suppress the currently polled dispatch attempt so synthetic no-replay
/// returns (such as unwrapped refusal replays) do not bill a second physical attempt.
pub(crate) fn suppress_current_attempt() {
    let _ = ACTIVE_COLLECTOR.try_with(|collector| {
        let key = collector_key(collector);
        let node = POLL_STACK
            .try_with(|stack| {
                stack
                    .borrow()
                    .iter()
                    .rev()
                    .find_map(|(stack_key, node)| (*stack_key == key).then_some(*node))
            })
            .ok()
            .flatten();
        let Some(node) = node else {
            return;
        };
        let mut state = collector.lock();
        if !state.closed
            && let Some(current) = state.nodes.get_mut(node.0)
        {
            current.suppressed = true;
            current.finalized = true;
            current.outcome = None;
        }
    });
}

/// Attach a decoded response's usage chain to the currently polled leaf.
/// Only the wire owner may call this, after it has received the entire body.
/// The first attachment wins; calls outside an open leaf are harmless.
pub(crate) fn attach_current_attempt_usage_chain(chain: UsageChain) {
    with_current_open_leaf(|node| {
        if node.chain.is_none() {
            node.chain = Some(chain);
        }
    });
}

pub(crate) fn attach_current_string_attempt_usage_chain(chain: UsageChain) {
    with_current_open_leaf(|node| {
        if node.string_usage_eligible && node.chain.is_none() {
            node.chain = Some(chain);
        }
    });
}

pub(crate) fn finish_current_string_attempt_after_completed_response() {
    with_current_open_leaf(|node| {
        if node.string_usage_eligible {
            node.outcome.get_or_insert(AttemptUsageOutcome::Missing);
            node.finalized = true;
        }
    });
}

/// Finalize a complete wire response that the adapter returns as an error.
pub(crate) fn finish_current_attempt_after_completed_response(usage: Option<TokenUsage>) {
    finish_current_attempt_with_outcome(classify_usage(usage));
}

/// Settle a wire-validated terminal observation on the polling task, even
/// when the stream itself was read by a detached transport task.
pub(crate) fn finish_current_attempt_with_outcome(outcome: AttemptUsageOutcome) {
    if matches!(outcome, AttemptUsageOutcome::RejectedBeforeGeneration) {
        return finish_current_attempt_rejected_before_generation();
    }
    with_current_open_leaf(|node| {
        node.outcome = Some(outcome);
        node.finalized = true;
    });
}

/// Finalize only the current physical attempt, without creating a usage row.
/// Transport adapters must have confirmed rejection before generation.
pub(crate) fn finish_current_attempt_rejected_before_generation() {
    with_current_open_leaf(|node| {
        if node.outcome.is_none() && node.chain.is_none() {
            node.outcome = Some(AttemptUsageOutcome::RejectedBeforeGeneration);
            node.finalized = true;
        }
    });
}

fn with_current_open_leaf(action: impl FnOnce(&mut Node)) {
    let _ = ACTIVE_COLLECTOR.try_with(|collector| {
        let key = collector_key(collector);
        let Some(node) = current_node(key) else {
            return;
        };
        let mut state = collector.lock();
        if !state.closed
            && let Some(current) = state.nodes.get_mut(node.0)
            && !current.composite
            && !current.suppressed
            && !current.finalized
            && !current.native_incomplete
            && !current.stream_usage_untrusted
        {
            action(current);
        }
    });
}

/// Attach a runtime-observed final stream usage snapshot to the latest open
/// physical leaf. This does not manufacture a node; it only preserves the
/// lower bound already observed by the stream consumer.
pub(crate) fn record_stream_interruption_usage(usage: TokenUsage) {
    let _ = ACTIVE_COLLECTOR.try_with(|collector| {
        let mut state = collector.lock();
        if state.closed {
            return;
        }
        if let Some(node) = state
            .nodes
            .iter_mut()
            .rev()
            .find(|node| !node.composite && !node.finalized)
            && !node.native_incomplete
            && !node.stream_usage_untrusted
        {
            node.outcome = Some(match classify_usage(Some(usage)) {
                AttemptUsageOutcome::Complete(usage) => AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(usage),
                },
                AttemptUsageOutcome::Invalid { .. } => {
                    AttemptUsageOutcome::OutcomeUnknown { observed: None }
                }
                AttemptUsageOutcome::Missing
                | AttemptUsageOutcome::RejectedBeforeGeneration
                | AttemptUsageOutcome::OutcomeUnknown { .. } => {
                    AttemptUsageOutcome::OutcomeUnknown { observed: None }
                }
            });
        }
    });
}

/// Reclassify the latest finalized stream leaf when runtime rejects an
/// otherwise terminal transport result semantically. This is not a late stream
/// event: the response can no longer be accepted, but its valid usage remains
/// an interrupted lower bound. A native-incomplete leaf keeps the wire
/// owner's classification.
pub(crate) fn record_stream_semantic_rejection_usage(usage: TokenUsage) {
    let _ = ACTIVE_COLLECTOR.try_with(|collector| {
        let mut state = collector.lock();
        if state.closed {
            return;
        }
        state.logical_success = false;
        if let Some(node) = state.nodes.iter_mut().rev().find(|node| !node.composite)
            && !node.native_incomplete
        {
            let usage = if node.stream_usage_untrusted {
                // The final stream event can differ from the provider's retained
                // observation. Validate what was measured, not the final event.
                let Some(AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(observed),
                }) = &node.outcome
                else {
                    return;
                };
                observed.clone()
            } else {
                usage
            };
            node.outcome = Some(match classify_usage(Some(usage)) {
                AttemptUsageOutcome::Complete(usage) => AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(usage),
                },
                invalid @ AttemptUsageOutcome::Invalid { .. } => invalid,
                AttemptUsageOutcome::Missing
                | AttemptUsageOutcome::RejectedBeforeGeneration
                | AttemptUsageOutcome::OutcomeUnknown { .. } => {
                    AttemptUsageOutcome::OutcomeUnknown { observed: None }
                }
            });
        }
    });
}

/// Compatibility-only live projection used to retain typed terminal-error
/// usage while the provider future is still unwinding.  The collector nodes,
/// not Reliable, remain the sole attempt store.
pub(crate) fn current_billable_usage() -> Option<TokenUsage> {
    ACTIVE_COLLECTOR
        .try_with(|collector| {
            let state = collector.lock();
            let mut total: Option<TokenUsage> = None;
            for node in &state.nodes {
                if node.composite || node.suppressed {
                    continue;
                }
                for expanded in expanded_outcomes(node) {
                    let usage = match expanded.outcome {
                        AttemptUsageOutcome::Complete(usage)
                        | AttemptUsageOutcome::OutcomeUnknown {
                            observed: Some(usage),
                        } => usage,
                        _ => continue,
                    };
                    // An incomplete observation cannot participate in this
                    // compatibility total, but must not erase other attempts.
                    let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens)
                    else {
                        continue;
                    };
                    let cached = usage.cached_input_tokens.unwrap_or(0);
                    let creation = usage.cache_creation_input_tokens.unwrap_or(0);
                    match &mut total {
                        Some(total) => {
                            total.input_tokens = total.input_tokens?.checked_add(input);
                            total.output_tokens = total.output_tokens?.checked_add(output);
                            total.cached_input_tokens =
                                total.cached_input_tokens?.checked_add(cached);
                            total.cache_creation_input_tokens =
                                total.cache_creation_input_tokens?.checked_add(creation);
                            // Same absent-vs-reported-zero rule as `accumulate_usage`.
                            crate::reliable::merge_reported_usage_carriers(total, &usage);
                        }
                        None => {
                            total = Some(TokenUsage {
                                input_tokens: Some(input),
                                output_tokens: Some(output),
                                cached_input_tokens: Some(cached),
                                cache_creation_input_tokens: Some(creation),
                                reasoning_tokens: usage.reasoning_tokens,
                                provider_total_tokens: usage.provider_total_tokens,
                                provider_cost_usd: usage
                                    .provider_cost_usd
                                    .filter(|cost| cost.is_finite()),
                            });
                        }
                    }
                }
            }
            total
        })
        .ok()
        .flatten()
}

pub(crate) fn classify_usage(usage: Option<TokenUsage>) -> AttemptUsageOutcome {
    let Some(usage) = usage else {
        return AttemptUsageOutcome::Missing;
    };
    if usage.input_tokens.is_none()
        && usage.output_tokens.is_none()
        && usage.cached_input_tokens.is_none()
        && usage.cache_creation_input_tokens.is_none()
    {
        return AttemptUsageOutcome::Missing;
    }
    classify_reported_usage(usage)
}

fn classify_reported_usage(usage: TokenUsage) -> AttemptUsageOutcome {
    let Some(input) = usage.input_tokens else {
        return AttemptUsageOutcome::Invalid {
            observed: usage,
            reason: InvalidUsageReason::MissingInput,
        };
    };
    let Some(output) = usage.output_tokens else {
        return AttemptUsageOutcome::Invalid {
            observed: usage,
            reason: InvalidUsageReason::MissingOutput,
        };
    };
    // Ordinary pricing clamps writes to the remaining input. Keep the raw
    // split so Goal settlement can reject it without losing the observation.
    if usage
        .cached_input_tokens
        .is_some_and(|cached| cached > input)
    {
        return AttemptUsageOutcome::Invalid {
            observed: usage,
            reason: InvalidUsageReason::CachedInputExceedsInput,
        };
    }
    if input.checked_add(output).is_none() {
        return AttemptUsageOutcome::Invalid {
            observed: usage,
            reason: InvalidUsageReason::TotalOverflow,
        };
    }
    AttemptUsageOutcome::Complete(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string_test_usage() -> TokenUsage {
        TokenUsage {
            input_tokens: Some(8),
            output_tokens: Some(3),
            cached_input_tokens: Some(1),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn string_observation_is_opt_in_and_uses_current_leaf() {
        for enabled in [false, true] {
            let collector = if enabled {
                CallAccountingCollector::with_string_usage()
            } else {
                CallAccountingCollector::default()
            };
            collector
                .scope(async {
                    let lease = AttemptLease::begin("p".into(), "m".into()).unwrap();
                    lease.enable_string_usage();
                    lease.poll_scope(|| observe_string_usage(Some(string_test_usage())));
                    lease.finish_string_response();
                })
                .await;
            let (attempts, _) = collector.close();
            if enabled {
                assert!(
                    matches!(attempts[0].outcome(), AttemptUsageOutcome::Complete(usage) if usage.input_tokens == Some(8) && usage.output_tokens == Some(3))
                );
            } else {
                assert!(matches!(
                    attempts[0].outcome(),
                    AttemptUsageOutcome::Missing
                ));
            }
        }
    }

    #[tokio::test]
    async fn string_invalid_unknown_drop_and_late_observation() {
        let collector = CallAccountingCollector::with_string_usage();
        collector
            .scope(async {
                let invalid = AttemptLease::begin("p".into(), "invalid".into()).unwrap();
                invalid.enable_string_usage();
                invalid.poll_scope(|| observe_malformed_string_usage(string_test_usage()));
                invalid.finish_string_response();
                invalid.poll_scope(|| observe_string_usage(Some(string_test_usage())));
                let failed = AttemptLease::begin("p".into(), "failed".into()).unwrap();
                failed.enable_string_usage();
                failed.poll_scope(|| observe_string_usage(Some(string_test_usage())));
                failed.finish_error_with_usage(None);
                let dropped = AttemptLease::begin("p".into(), "dropped".into()).unwrap();
                dropped.enable_string_usage();
                dropped.poll_scope(|| observe_string_usage(Some(string_test_usage())));
                drop(dropped);
            })
            .await;
        let (attempts, _) = collector.close();
        assert!(matches!(
            attempts[0].outcome(),
            AttemptUsageOutcome::Invalid {
                reason: InvalidUsageReason::MalformedUsage,
                ..
            }
        ));
        for attempt in &attempts[1..] {
            assert!(
                matches!(attempt.outcome(), AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) } if usage.input_tokens == Some(8))
            );
        }
        observe_string_usage(Some(string_test_usage()));
        assert!(collector.close().0.is_empty());
    }

    #[tokio::test]
    async fn raw_string_usage_preserves_partial_malformed_dimensions() {
        let collector = CallAccountingCollector::with_string_usage();
        collector
            .scope(async {
                let lease = AttemptLease::begin("p".into(), "m".into()).unwrap();
                lease.enable_string_usage();
                lease.poll_scope(|| {
                    observe_raw_string_usage(
                        Some(&serde_json::json!({
                            "prompt_tokens": 8, "completion_tokens": "bad",
                            "prompt_tokens_details": {"cached_tokens": 2}, "ignored": []
                        })),
                        true,
                    )
                });
                lease.finish_string_response();
            })
            .await;
        let (attempts, _) = collector.close();
        assert!(
            matches!(attempts[0].outcome(), AttemptUsageOutcome::Invalid {
            observed, reason: InvalidUsageReason::MalformedUsage
        } if observed.input_tokens == Some(8) && observed.output_tokens.is_none()
            && observed.cached_input_tokens == Some(2))
        );
    }

    #[tokio::test]
    async fn raw_string_usage_distinguishes_absent_partial_invalid_and_zero() {
        let cases = [
            (None, 0),
            (Some(serde_json::Value::Null), 0),
            (Some(serde_json::json!({"prompt_tokens": 8})), 1),
            (
                Some(serde_json::json!({"prompt_tokens": -1, "completion_tokens": 3})),
                2,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": "8", "completion_tokens": 3})),
                2,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": 3.5, "completion_tokens": 3})),
                2,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": 1.8e19, "completion_tokens": 3})),
                2,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": {}, "completion_tokens": 3})),
                2,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": [], "completion_tokens": 3})),
                2,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": 0, "completion_tokens": 0})),
                3,
            ),
            (
                Some(
                    serde_json::json!({"prompt_tokens": 8, "completion_tokens": 3, "prompt_tokens_details": {"cached_tokens": 9}}),
                ),
                4,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": u64::MAX, "completion_tokens": 1})),
                5,
            ),
            (
                Some(
                    serde_json::json!({"prompt_tokens": 8, "completion_tokens": 3, "prompt_tokens_details": null}),
                ),
                6,
            ),
            (
                Some(
                    serde_json::json!({"prompt_tokens": 8, "completion_tokens": 3, "prompt_tokens_details": {"cached_tokens": null}}),
                ),
                6,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": null, "completion_tokens": 3})),
                7,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": 8, "completion_tokens": null})),
                8,
            ),
            (
                Some(serde_json::json!({"prompt_tokens": null, "completion_tokens": null})),
                0,
            ),
            (Some(serde_json::json!({})), 0),
            (
                Some(
                    serde_json::json!({"prompt_tokens": 8, "completion_tokens": 3, "prompt_tokens_details": []}),
                ),
                9,
            ),
            (
                Some(
                    serde_json::json!({"prompt_tokens": 8, "completion_tokens": 3, "prompt_tokens_details": "bad"}),
                ),
                9,
            ),
            (
                Some(
                    serde_json::json!({"prompt_tokens": 8, "completion_tokens": 3, "prompt_tokens_details": 7}),
                ),
                9,
            ),
        ];
        for (raw, expected) in cases {
            let collector = CallAccountingCollector::with_string_usage();
            collector
                .scope(async {
                    let lease = AttemptLease::begin("p".into(), "m".into()).unwrap();
                    lease.enable_string_usage();
                    lease.poll_scope(|| observe_raw_string_usage(raw.as_ref(), true));
                    lease.finish_string_response();
                })
                .await;
            let (attempts, _) = collector.close();
            let outcome = attempts[0].outcome();
            assert!(match expected {
                0 => matches!(outcome, AttemptUsageOutcome::Missing),
                1 => matches!(
                    outcome,
                    AttemptUsageOutcome::Invalid {
                        reason: InvalidUsageReason::MissingOutput,
                        ..
                    }
                ),
                2 =>
                    matches!(outcome, AttemptUsageOutcome::Invalid { reason: InvalidUsageReason::MalformedUsage, observed } if observed.output_tokens == Some(3)),
                3 =>
                    matches!(outcome, AttemptUsageOutcome::Complete(usage) if usage.input_tokens == Some(0) && usage.output_tokens == Some(0)),
                4 => matches!(
                    outcome,
                    AttemptUsageOutcome::Invalid {
                        reason: InvalidUsageReason::CachedInputExceedsInput,
                        ..
                    }
                ),
                5 => matches!(
                    outcome,
                    AttemptUsageOutcome::Invalid {
                        reason: InvalidUsageReason::TotalOverflow,
                        ..
                    }
                ),
                6 => matches!(outcome, AttemptUsageOutcome::Complete(usage)
                    if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
                        && usage.cached_input_tokens.is_none()),
                7 => matches!(outcome, AttemptUsageOutcome::Invalid {
                    reason: InvalidUsageReason::MissingInput, observed
                } if observed.output_tokens == Some(3)),
                8 => matches!(outcome, AttemptUsageOutcome::Invalid {
                    reason: InvalidUsageReason::MissingOutput, observed
                } if observed.input_tokens == Some(8)),
                9 => matches!(outcome, AttemptUsageOutcome::Invalid {
                    reason: InvalidUsageReason::MalformedUsage, observed
                } if observed.input_tokens == Some(8) && observed.output_tokens == Some(3)),
                _ => false,
            });
        }
    }

    #[tokio::test]
    async fn string_observer_ignores_composite_suppressed_and_closed_nodes() {
        let collector = CallAccountingCollector::with_string_usage();
        collector
            .scope(async {
                observe_string_usage(Some(string_test_usage())); // no current poll
                let structured = AttemptLease::begin("p".into(), "structured".into()).unwrap();
                structured.poll_scope(|| observe_string_usage(Some(string_test_usage())));
                structured.finish_string_response();
                let composite = AttemptLease::begin("p".into(), "composite".into()).unwrap();
                composite.enable_string_usage();
                composite.poll_scope(|| {
                    mark_current_composite();
                    observe_string_usage(Some(string_test_usage()));
                });
                composite.finish_string_response();
                let suppressed = AttemptLease::begin("p".into(), "suppressed".into()).unwrap();
                suppressed.enable_string_usage();
                suppressed.poll_scope(|| {
                    suppress_current_attempt();
                    observe_string_usage(Some(string_test_usage()));
                });
                let closed = AttemptLease::begin("p".into(), "closed".into()).unwrap();
                closed.enable_string_usage();
                let (attempts, _) = collector.close();
                assert_eq!(attempts.len(), 2);
                assert!(matches!(
                    attempts[0].outcome(),
                    AttemptUsageOutcome::Missing
                ));
                assert!(matches!(
                    attempts[1].outcome(),
                    AttemptUsageOutcome::OutcomeUnknown { observed: None }
                ));
                closed.poll_scope(|| observe_string_usage(Some(string_test_usage())));
            })
            .await;
        assert!(collector.close().0.is_empty());
    }

    fn chain_usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..TokenUsage::default()
        }
    }

    fn test_chain() -> UsageChain {
        UsageChain {
            prior: vec![
                IterationRecord {
                    model: Some(UNATTRIBUTED_MODEL.to_string()),
                    usage: Some(chain_usage(10, 1)),
                    well_formed: true,
                    chargeability: AttemptChargeability::Billable,
                },
                IterationRecord {
                    model: None,
                    usage: Some(chain_usage(20, 2)),
                    well_formed: true,
                    chargeability: AttemptChargeability::Billable,
                },
            ],
            terminal: TerminalRecord {
                model: Some(UNATTRIBUTED_MODEL.to_string()),
                settled: true,
                malformed: false,
                observation: Some(chain_usage(30, 3)),
                chargeability: AttemptChargeability::Billable,
            },
        }
    }

    #[tokio::test]
    async fn untrusted_stream_accounting_keeps_initial_lower_bound() {
        for semantic_rejection in [false, true] {
            let collector = CallAccountingCollector::default();
            collector
                .scope(async {
                    let lease = AttemptLease::begin("provider".into(), "model".into()).unwrap();
                    let observer = lease.poll_scope(NativeIncompleteObserver::current).unwrap();
                    observer.record_untrusted_stream_usage(Some(chain_usage(8, 3)));
                    lease.observe_stream_usage(chain_usage(20, 10));
                    record_stream_interruption_usage(TokenUsage::default());
                    lease.poll_scope(|| {
                        finish_current_attempt_after_completed_response(Some(chain_usage(20, 10)))
                    });
                    lease.finish_stream();
                    if semantic_rejection {
                        record_stream_semantic_rejection_usage(TokenUsage::default());
                    }
                })
                .await;
            let (attempts, _) = collector.close();
            assert!(matches!(attempts.as_slice(), [attempt]
                if matches!(attempt.outcome(), AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                    if usage.input_tokens == Some(8) && usage.output_tokens == Some(3))));
        }
    }

    #[tokio::test]
    async fn semantic_rejection_validates_untrusted_stream_counts() {
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for (input, output, invalid) in [
            (Some(8), None, Some(InvalidUsageReason::MissingOutput)),
            (None, Some(3), Some(InvalidUsageReason::MissingInput)),
            (
                Some(u64::MAX),
                Some(1),
                Some(InvalidUsageReason::TotalOverflow),
            ),
            (Some(8), Some(0), None),
            (Some(8), Some(3), None),
            (None, None, None),
        ] {
            for reject in [false, true] {
                let collector = CallAccountingCollector::default();
                collector
                    .scope(async {
                        let lease = AttemptLease::begin("provider".into(), "model".into()).unwrap();
                        lease
                            .poll_scope(NativeIncompleteObserver::current)
                            .unwrap()
                            .record_untrusted_stream_usage(
                                (input.is_some() || output.is_some()).then_some(TokenUsage {
                                    input_tokens: input,
                                    output_tokens: output,
                                    ..TokenUsage::default()
                                }),
                            );
                        lease.finish_stream();
                        if reject {
                            record_stream_semantic_rejection_usage(TokenUsage {
                                input_tokens: input.or(Some(0)),
                                output_tokens: output,
                                ..TokenUsage::default()
                            });
                        }
                    })
                    .await;
                let (attempts, _) = collector.close();
                let [attempt] = attempts.as_slice() else {
                    panic!("expected one stream attempt: {attempts:?}");
                };
                let (observed, reason) = match attempt.outcome() {
                    AttemptUsageOutcome::Invalid { observed, reason } => {
                        (Some(observed), Some(*reason))
                    }
                    AttemptUsageOutcome::OutcomeUnknown { observed } => (observed.as_ref(), None),
                    other => panic!("unexpected outcome: {other:?}"),
                };
                actual.push((
                    reject,
                    observed.and_then(|usage| usage.input_tokens),
                    observed.and_then(|usage| usage.output_tokens),
                    reason,
                ));
                expected.push((reject, input, output, invalid.filter(|_| reject)));
            }
        }
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn semantic_rejection_preserves_wire_classified_native_incomplete_usage() {
        use crate::dispatch::CallAccountingState;

        for (final_usage, output, expected) in [
            (true, Some(3), CallAccountingState::Complete),
            (false, Some(3), CallAccountingState::OutcomeUnknown),
            (true, None, CallAccountingState::Invalid),
        ] {
            for replacement in [
                None,
                Some(chain_usage(100, 12)),
                Some(TokenUsage {
                    input_tokens: Some(100),
                    ..TokenUsage::default()
                }),
                Some(TokenUsage::default()),
            ] {
                let rejected = replacement.is_some();
                let collector = CallAccountingCollector::default();
                collector
                    .scope(async {
                        let lease = AttemptLease::begin("provider".into(), "model".into()).unwrap();
                        let observer = lease.poll_scope(NativeIncompleteObserver::current).unwrap();
                        let usage = Some(TokenUsage {
                            input_tokens: Some(8),
                            output_tokens: output,
                            ..TokenUsage::default()
                        });
                        if final_usage {
                            observer.record_final(usage);
                        } else {
                            observer.record(usage);
                        }
                        lease.finish_stream();
                        collector.mark_logical_success();
                        if let Some(replacement) = replacement {
                            record_stream_semantic_rejection_usage(replacement);
                        }
                    })
                    .await;
                assert_eq!(collector.state.lock().logical_success, !rejected);
                let (attempts, route) = collector.close();
                if rejected {
                    assert!(route.is_none());
                }
                let [attempt] = attempts.as_slice() else {
                    panic!("expected exactly one native-incomplete attempt: {attempts:?}");
                };
                let (actual, usage) = match attempt.outcome() {
                    AttemptUsageOutcome::Complete(usage) => (CallAccountingState::Complete, usage),
                    AttemptUsageOutcome::OutcomeUnknown {
                        observed: Some(usage),
                    } => (CallAccountingState::OutcomeUnknown, usage),
                    AttemptUsageOutcome::Invalid {
                        observed,
                        reason: InvalidUsageReason::MissingOutput,
                    } => (CallAccountingState::Invalid, observed),
                    other => panic!("unexpected native-incomplete outcome: {other:?}"),
                };
                assert_eq!(actual, expected, "rejected: {rejected}");
                assert_eq!((usage.input_tokens, usage.output_tokens), (Some(8), output));
            }
        }
    }

    #[tokio::test]
    async fn chain_chargeability_survives_close_and_rejected_projection() {
        use crate::dispatch::AccountedCallReport;

        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                let mut chain = test_chain();
                chain.prior[0].chargeability = AttemptChargeability::NotBilled;
                chain.prior[1].chargeability = AttemptChargeability::Unknown;
                lease.poll_scope(|| {
                    attach_current_attempt_usage_chain(chain);
                    finish_current_attempt_after_completed_response(Some(chain_usage(30, 3)));
                });
                collector.mark_logical_success();
            })
            .await;
        let (attempts, route) = collector.close();
        assert_eq!(
            attempts
                .iter()
                .map(AccountedAttempt::chargeability)
                .collect::<Vec<_>>(),
            vec![
                AttemptChargeability::NotBilled,
                AttemptChargeability::Unknown,
                AttemptChargeability::Billable
            ]
        );
        let report = AccountedCallReport::new(None).with_attempts(attempts, route);
        let rejected = report.rejected_attempts();
        assert_eq!(rejected.len(), 2);
        assert_eq!(rejected[0].chargeability(), AttemptChargeability::NotBilled);
        assert_eq!(rejected[1].chargeability(), AttemptChargeability::Unknown);
        assert_eq!(
            rejected[0]
                .clone()
                .with_usage(chain_usage(10, 1))
                .chargeability(),
            AttemptChargeability::NotBilled
        );
        assert!(collector.close().0.is_empty());
    }

    #[tokio::test]
    async fn chain_expansion_preserves_order_attribution_and_billable_total() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                lease.poll_scope(|| {
                    attach_current_attempt_usage_chain(test_chain());
                    // A later attachment must not replace the wire owner's first one.
                    attach_current_attempt_usage_chain(UsageChain {
                        prior: Vec::new(),
                        terminal: TerminalRecord {
                            model: None,
                            settled: false,
                            malformed: false,
                            observation: None,
                            chargeability: AttemptChargeability::Billable,
                        },
                    });
                    finish_current_attempt_after_completed_response(Some(chain_usage(30, 3)));
                    let total = current_billable_usage().expect("billable chain");
                    assert_eq!(
                        (total.input_tokens, total.output_tokens),
                        (Some(60), Some(6))
                    );
                });
                collector.mark_logical_success();
            })
            .await;

        let (attempts, route) = collector.close();
        assert_eq!(route, Some(("provider".into(), "route".into())));
        assert_eq!(attempts.len(), 3);
        assert_eq!(
            attempts.iter().map(|a| a.model()).collect::<Vec<_>>(),
            vec![UNATTRIBUTED_MODEL; 3]
        );
        assert_eq!(
            attempts
                .iter()
                .map(|a| a.is_model_attributed())
                .collect::<Vec<_>>(),
            vec![true, false, true]
        );
        assert!(matches!(
            attempts[0].outcome(),
            AttemptUsageOutcome::Complete(_)
        ));
        assert!(matches!(
            attempts[1].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(_) }
        ));
        assert!(matches!(
            attempts[2].outcome(),
            AttemptUsageOutcome::Complete(_)
        ));
        let report = super::super::AccountedCallReport::new(None).with_attempts(attempts, route);
        assert_eq!(
            report
                .rejected_attempts()
                .iter()
                .map(|a| a.is_model_attributed())
                .collect::<Vec<_>>(),
            vec![true, false]
        );
    }

    #[tokio::test]
    async fn dropped_chain_keeps_valid_decoded_usage_as_unknown_lower_bounds() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                lease.poll_scope(|| attach_current_attempt_usage_chain(test_chain()));
                // Dropping the unfinished lease simulates cancellation after decode.
            })
            .await;
        let (attempts, route) = collector.close();
        assert!(route.is_none());
        assert_eq!(attempts.len(), 3);
        for (attempt, input) in attempts.iter().zip([10, 20, 30]) {
            assert!(
                matches!(attempt.outcome(), AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(TokenUsage { input_tokens: Some(actual), .. })
            } if *actual == input)
            );
        }
    }

    #[tokio::test]
    async fn dropped_chain_preserves_invalid_decoded_observations() {
        use crate::dispatch::{AccountedCallReport, CallAccountingState};

        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                let mut chain = test_chain();
                chain.prior[0].usage.as_mut().unwrap().output_tokens = None;
                chain.terminal.settled = false;
                chain.terminal.observation.as_mut().unwrap().output_tokens = None;
                lease.poll_scope(|| {
                    attach_current_attempt_usage_chain(chain);
                    let total = current_billable_usage().unwrap();
                    assert_eq!(
                        (total.input_tokens, total.output_tokens),
                        (Some(20), Some(2))
                    );
                });
            })
            .await;
        let (attempts, route) = collector.close();
        assert!(route.is_none());
        assert_eq!(attempts.len(), 3);
        for (attempt, input) in [(&attempts[0], 10), (&attempts[2], 30)] {
            assert!(matches!(
                attempt.outcome(),
                AttemptUsageOutcome::Invalid {
                    observed: TokenUsage { input_tokens: Some(actual), output_tokens: None, .. },
                    reason: InvalidUsageReason::MissingOutput,
                } if *actual == input
            ));
        }
        assert!(matches!(
            attempts[1].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(_) }
        ));
        let report = AccountedCallReport::new(None).with_attempts(attempts, route);
        assert_eq!(
            report.accounting_state(),
            CallAccountingState::OutcomeUnknown
        );
    }

    #[tokio::test]
    async fn dropped_chain_accounting_state_tracks_valid_observations() {
        use crate::dispatch::{AccountedCallReport, CallAccountingState};

        for settled in [false, true] {
            let collector = CallAccountingCollector::default();
            collector
                .scope(async {
                    let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                    let mut chain = test_chain();
                    chain.prior.truncate(1);
                    chain.prior[0].usage.as_mut().unwrap().output_tokens = None;
                    chain.terminal.settled = settled;
                    if !settled {
                        chain.terminal.observation.as_mut().unwrap().output_tokens = None;
                    }
                    lease.poll_scope(|| attach_current_attempt_usage_chain(chain));
                })
                .await;
            let (attempts, route) = collector.close();
            assert!(route.is_none());
            let report = AccountedCallReport::new(None).with_attempts(attempts, route);
            if settled {
                assert_eq!(
                    report.accounting_state(),
                    CallAccountingState::OutcomeUnknown
                );
                assert!(matches!(
                    report.attempts()[1].outcome(),
                    AttemptUsageOutcome::OutcomeUnknown {
                        observed: Some(TokenUsage {
                            input_tokens: Some(30),
                            output_tokens: Some(3),
                            ..
                        })
                    }
                ));
            } else {
                assert_eq!(report.accounting_state(), CallAccountingState::Invalid);
            }
        }
    }

    #[tokio::test]
    async fn native_output_limit_recovery_requires_one_returned_root() {
        use std::task::Poll;
        use zeroclaw_api::model_provider::{AnthropicIncompleteReason, StreamError};

        for competing_root in [false, true] {
            let collector = CallAccountingCollector::default();
            let cap = AnthropicIncompleteError::new(
                AnthropicIncompleteReason::OutputLimit,
                None,
                true,
                None,
            );
            assert!(!collector.prepare_cap(&cap), "outside owning scope");
            collector
                .scope(async {
                    let root =
                        AttemptLease::begin_kind("wrapper".into(), "requested".into(), Some(10))
                            .unwrap();
                    let mut waiting = true;
                    let mut leaf = AttemptState::unstarted("leaf".into(), "served".into());
                    let producer_cap = cap.clone();
                    let mut child = cap_route_stream(
                        CapRouteStep::Reliable {
                            owner: CapRouteOwner::default(),
                            model_slot: 0,
                            entry_index: 1,
                            requested: "requested".into(),
                            current: "requested".into(),
                            served: "served".into(),
                            candidate: "leaf".into(),
                            sole: false,
                        },
                        futures_util::stream::poll_fn(move |_cx| {
                            if std::mem::take(&mut waiting) {
                                return Poll::Pending;
                            }
                            leaf.start_structured(20);
                            leaf.lease().unwrap().poll_structured(|| {
                                NativeIncompleteObserver::current().unwrap().record(None);
                                Poll::Ready(Some(Err(StreamError::AnthropicIncomplete(Box::new(
                                    producer_cap.clone(),
                                )))))
                            })
                        })
                        .boxed(),
                    );
                    let pending = std::future::poll_fn(|cx| {
                        Poll::Ready(
                            root.poll_structured(|| child.as_mut().poll_next(cx))
                                .is_pending(),
                        )
                    })
                    .await;
                    assert!(pending);
                    assert!(!collector.prepare_cap(&cap), "no returned physical result");
                    if competing_root {
                        let other =
                            AttemptLease::begin_kind("other".into(), "other".into(), Some(30))
                                .unwrap();
                        assert!(other.poll_structured(|| Poll::Ready(None)).is_ready());
                    }
                    let error = std::future::poll_fn(|cx| {
                        root.poll_structured(|| child.as_mut().poll_next(cx))
                    })
                    .await
                    .unwrap()
                    .unwrap_err();
                    let StreamError::AnthropicIncomplete(cap) = error else {
                        panic!("expected the returned cap");
                    };
                    assert_eq!(collector.prepare_cap(&cap), !competing_root);
                    assert!(!collector.prepare_cap(&cap), "one preparation per result");
                    if !competing_root {
                        let wrong = cap_recovery_for_chat(10, "different model").unwrap_err();
                        assert!(wrong.downcast_ref::<CapRouteMismatch>().is_some());
                    }
                    assert!(cap_recovery_for_chat(10, "requested").unwrap().is_none());
                })
                .await;
        }
    }

    #[tokio::test]
    async fn semantic_rejection_downgrades_only_the_settled_terminal() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                lease.poll_scope(|| {
                    attach_current_attempt_usage_chain(test_chain());
                    finish_current_attempt_after_completed_response(Some(chain_usage(30, 3)));
                    record_stream_semantic_rejection_usage(chain_usage(30, 3));
                });
            })
            .await;
        let (attempts, route) = collector.close();
        assert!(route.is_none());
        assert!(matches!(
            attempts[0].outcome(),
            AttemptUsageOutcome::Complete(_)
        ));
        assert!(matches!(
            attempts[1].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(_) }
        ));
        assert!(matches!(
            attempts[2].outcome(),
            AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(TokenUsage {
                    input_tokens: Some(30),
                    output_tokens: Some(3),
                    ..
                })
            }
        ));
    }

    #[tokio::test]
    async fn untrusted_success_stream_keeps_lower_bound_through_later_observations() {
        for semantic_rejection in [false, true] {
            let collector = CallAccountingCollector::default();
            collector
                .scope(async {
                    let lease = AttemptLease::begin("provider".into(), "model".into()).unwrap();
                    let observer = lease.poll_scope(NativeIncompleteObserver::current).unwrap();
                    observer.record_untrusted_stream_usage(Some(chain_usage(8, 3)));
                    lease.observe_stream_usage(chain_usage(20, 10));
                    record_stream_interruption_usage(TokenUsage::default());
                    lease.poll_scope(|| {
                        finish_current_attempt_after_completed_response(Some(chain_usage(20, 10)))
                    });
                    lease.finish_stream();
                    if semantic_rejection {
                        record_stream_semantic_rejection_usage(TokenUsage::default());
                    }
                })
                .await;
            let (attempts, route) = collector.close();
            assert_eq!(attempts.len(), 1);
            assert_eq!(route.is_some(), !semantic_rejection);
            assert!(matches!(
                attempts[0].outcome(),
                AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(TokenUsage {
                        input_tokens: Some(8),
                        output_tokens: Some(3),
                        ..
                    })
                }
            ));
        }
    }

    #[tokio::test]
    async fn chain_attachment_ignores_suppressed_composite_and_finalized_leaves() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                for state in ["suppressed", "composite", "finalized"] {
                    let lease = AttemptLease::begin("provider".into(), state.into()).unwrap();
                    lease.poll_scope(|| {
                        match state {
                            "suppressed" => suppress_current_attempt(),
                            "composite" => mark_current_composite(),
                            "finalized" => finish_current_attempt_after_completed_response(Some(
                                chain_usage(7, 1),
                            )),
                            _ => unreachable!(),
                        }
                        attach_current_attempt_usage_chain(test_chain());
                    });
                }
            })
            .await;
        let (attempts, _) = collector.close();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].model(), "finalized");
        assert!(matches!(
            attempts[0].outcome(),
            AttemptUsageOutcome::Complete(_)
        ));
        attach_current_attempt_usage_chain(test_chain()); // No scoped leaf: no-op.
    }

    #[tokio::test]
    async fn chain_attachment_ignores_native_incomplete_leaf() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                lease.record_native_incomplete(Some(chain_usage(7, 1)));
                lease.poll_scope(|| attach_current_attempt_usage_chain(test_chain()));
            })
            .await;
        let (attempts, _) = collector.close();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].model(), "route");
        assert!(matches!(
            attempts[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(_) }
        ));
    }

    #[tokio::test]
    async fn native_output_limit_preserves_cache_write_only_invalid_observation() {
        use crate::dispatch::AccountedChatScope;

        for abandon in [false, true] {
            for creation in [None, Some(1)] {
                let scope = AccountedChatScope::new();
                scope
                    .scope(async {
                        let lease = AttemptLease::begin("anthropic.primary".into(), "model".into())
                            .unwrap();
                        lease.record_native_incomplete(creation.map(|count| TokenUsage {
                            cache_creation_input_tokens: Some(count),
                            ..TokenUsage::default()
                        }));
                    })
                    .await;
                let report;
                let abandoned;
                let attempts = if abandon {
                    abandoned = scope.take_abandoned_anthropic_incomplete();
                    abandoned.as_slice()
                } else {
                    report = scope.take();
                    report.attempts()
                };
                let [attempt] = attempts else {
                    panic!("expected exactly one rejected attempt: {attempts:?}");
                };
                match (creation, attempt.outcome()) {
                    (None, AttemptUsageOutcome::OutcomeUnknown { observed: None }) => {}
                    (
                        Some(count),
                        AttemptUsageOutcome::Invalid {
                            observed,
                            reason: InvalidUsageReason::MissingInput,
                        },
                    ) => {
                        assert_eq!(observed.cache_creation_input_tokens, Some(count));
                        assert_eq!(observed.input_tokens, None);
                    }
                    other => panic!("unexpected observation (abandon={abandon}): {other:?}"),
                }
                assert!(scope.take_abandoned_anthropic_incomplete().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn native_output_limit_final_usage_is_immutable_and_never_inferred() {
        use crate::dispatch::{AccountedChatScope, CallAccountingState};

        record_current_final_output_limit_usage(Some(chain_usage(8, 3)));
        for (abandoned, final_first) in [(false, true), (true, false), (false, false)] {
            let scope = AccountedChatScope::new();
            let observer = scope
                .scope(async {
                    let lease =
                        AttemptLease::begin("anthropic.primary".into(), "model".into()).unwrap();
                    let observer = lease.poll_scope(NativeIncompleteObserver::current).unwrap();
                    if final_first {
                        observer.record_final(Some(chain_usage(8, 3)));
                        lease.record_native_incomplete(Some(chain_usage(8, 1)));
                    } else {
                        observer.record(Some(chain_usage(8, 1)));
                        lease.poll_scope(|| {
                            record_current_final_output_limit_usage(Some(chain_usage(8, 3)));
                        });
                    }
                    observer.record(Some(chain_usage(8, 2)));
                    observer
                })
                .await;
            if abandoned {
                let attempts = scope.take_abandoned_anthropic_incomplete();
                assert!(matches!(attempts.as_slice(), [attempt] if matches!(
                    attempt.outcome(), AttemptUsageOutcome::Complete(usage)
                        if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
                )));
            } else {
                let report = scope.take();
                assert_eq!(report.accounting_state(), CallAccountingState::Complete);
                assert!(report.accepted_route().is_none());
                assert!(matches!(report.attempts(), [attempt] if matches!(
                    attempt.outcome(), AttemptUsageOutcome::Complete(usage)
                        if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
                )));
                assert_eq!(report.rejected_attempts().len(), 1);
            }
            observer.record_final(Some(chain_usage(20, 10)));
            assert!(scope.take().attempts().is_empty());
        }

        for late_lower_bound in [false, true] {
            let scope = AccountedChatScope::new();
            scope
                .scope(async {
                    let lease =
                        AttemptLease::begin("anthropic.primary".into(), "model".into()).unwrap();
                    let observer = lease.poll_scope(NativeIncompleteObserver::current).unwrap();
                    observer.record_final(Some(TokenUsage {
                        input_tokens: Some(8),
                        ..TokenUsage::default()
                    }));
                    if late_lower_bound {
                        observer.record(Some(chain_usage(8, 1)));
                    }
                })
                .await;
            let report = scope.take();
            let [attempt] = report.attempts() else {
                panic!("expected one physical cap");
            };
            if late_lower_bound {
                assert!(matches!(
                    attempt.outcome(), AttemptUsageOutcome::OutcomeUnknown { observed: Some(usage) }
                        if usage.input_tokens == Some(8) && usage.output_tokens == Some(1)
                ));
            } else {
                assert!(matches!(
                    attempt.outcome(),
                    AttemptUsageOutcome::Invalid {
                        reason: InvalidUsageReason::MissingOutput,
                        ..
                    }
                ));
            }
        }
    }

    #[tokio::test]
    async fn string_finish_cannot_replace_native_terminal_evidence() {
        let collector = CallAccountingCollector::with_string_usage();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "model".into()).unwrap();
                lease.enable_string_usage();
                lease.poll_scope(|| {
                    record_current_final_output_limit_usage(Some(chain_usage(8, 3)));
                    observe_malformed_string_usage(chain_usage(13, 5));
                });
                lease.finish_string_response();
            })
            .await;

        let (attempts, route) = collector.close();
        assert!(route.is_none());
        assert!(matches!(
            attempts.as_slice(),
            [attempt] if matches!(
                attempt.outcome(),
                AttemptUsageOutcome::Complete(usage)
                    if usage.input_tokens == Some(8) && usage.output_tokens == Some(3)
            )
        ));
    }

    #[tokio::test]
    async fn abandoned_string_chain_keeps_malformed_terminal_reason() {
        let collector = CallAccountingCollector::with_string_usage();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "model".into()).unwrap();
                lease.enable_string_usage();
                let mut chain = test_chain();
                chain.terminal.malformed = true;
                chain.terminal.observation = Some(chain_usage(8, 3));
                lease.poll_scope(|| attach_current_attempt_usage_chain(chain));
            })
            .await;

        let (attempts, route) = collector.close();
        assert!(route.is_none());
        assert_eq!(attempts.len(), 3);
        assert!(matches!(
            attempts[2].outcome(),
            AttemptUsageOutcome::Invalid {
                reason: InvalidUsageReason::MalformedUsage,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn incomplete_chain_preserves_invalid_terminal_and_prior_lower_bounds() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                lease.poll_scope(|| attach_current_attempt_usage_chain(test_chain()));
                lease.record_native_incomplete(Some(TokenUsage {
                    cache_creation_input_tokens: Some(1),
                    ..TokenUsage::default()
                }));
            })
            .await;

        let (attempts, route) = collector.close();
        assert!(route.is_none());
        assert_eq!(attempts.len(), 3);
        assert!(attempts[..2].iter().all(|attempt| matches!(
            attempt.outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(_) }
        )));
        assert!(matches!(
            attempts[2].outcome(),
            AttemptUsageOutcome::Invalid {
                reason: InvalidUsageReason::MissingInput,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn incomplete_chain_preserves_invalid_prior_observation() {
        use crate::dispatch::{AccountedCallReport, CallAccountingState};

        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                let mut chain = test_chain();
                chain.prior[0].usage.as_mut().unwrap().output_tokens = None;
                chain.prior[0].model = Some("model-a".into());
                chain.prior[1].model = Some("model-b".into());
                chain.terminal.model = Some("model-c".into());
                lease.poll_scope(|| attach_current_attempt_usage_chain(chain));
                lease.record_native_incomplete(Some(chain_usage(7, 1)));
                let total = current_billable_usage().unwrap();
                assert_eq!(
                    (total.input_tokens, total.output_tokens),
                    (Some(27), Some(3))
                );
            })
            .await;
        let (attempts, _) = collector.close();
        assert_eq!(attempts.len(), 3);
        assert!(matches!(
            attempts[0].outcome(),
            AttemptUsageOutcome::Invalid {
                observed: TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: None,
                    ..
                },
                reason: InvalidUsageReason::MissingOutput,
            }
        ));
        assert!(attempts[1..].iter().all(|attempt| matches!(
            attempt.outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: Some(_) }
        )));
        let report = AccountedCallReport::new(None).with_attempts(attempts, None);
        assert_eq!(
            report.accounting_state(),
            CallAccountingState::OutcomeUnknown
        );
        assert_eq!(
            report
                .rejected_attempts()
                .iter()
                .map(|a| a.model())
                .collect::<Vec<_>>(),
            vec!["model-b", "model-c"]
        );
    }

    #[tokio::test]
    async fn incomplete_chain_preserves_partial_prior_when_abandoned() {
        use crate::dispatch::AccountedChatScope;

        for abandon in [false, true] {
            for variant in 0..3 {
                let scope = AccountedChatScope::new();
                scope
                    .scope(async {
                        let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                        let mut chain = test_chain();
                        chain.prior[0].usage = match variant {
                            0 => Some(TokenUsage {
                                input_tokens: Some(100),
                                ..TokenUsage::default()
                            }),
                            1 => Some(TokenUsage {
                                output_tokens: Some(10),
                                ..TokenUsage::default()
                            }),
                            _ => None,
                        };
                        lease.poll_scope(|| attach_current_attempt_usage_chain(chain));
                        lease.record_native_incomplete(Some(chain_usage(7, 1)));
                    })
                    .await;
                let attempts = if abandon {
                    scope.take_abandoned_anthropic_incomplete()
                } else {
                    scope.take().attempts().to_vec()
                };
                assert_eq!(attempts.len(), 3);
                for (attempt, expected) in attempts[1..].iter().zip([20, 7]) {
                    assert!(
                        matches!(attempt.outcome(), AttemptUsageOutcome::OutcomeUnknown {
                        observed: Some(TokenUsage { input_tokens: Some(actual), .. }),
                    } if *actual == expected)
                    );
                }
                if variant == 2 {
                    assert!(matches!(
                        attempts[0].outcome(),
                        AttemptUsageOutcome::OutcomeUnknown { observed: None }
                    ));
                } else if variant == 1 {
                    assert!(matches!(
                        attempts[0].outcome(),
                        AttemptUsageOutcome::Invalid {
                            observed: TokenUsage {
                                input_tokens: None,
                                output_tokens: Some(10),
                                ..
                            },
                            reason: InvalidUsageReason::MissingInput,
                        }
                    ));
                } else {
                    assert!(matches!(
                        attempts[0].outcome(),
                        AttemptUsageOutcome::Invalid {
                            observed: TokenUsage {
                                input_tokens: Some(100),
                                output_tokens: None,
                                ..
                            },
                            reason: InvalidUsageReason::MissingOutput,
                        }
                    ));
                }
                assert!(scope.take_abandoned_anthropic_incomplete().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn finalized_chain_retains_invalid_prior_observation() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                let mut chain = test_chain();
                chain.prior[0].usage.as_mut().unwrap().output_tokens = None;
                chain.prior[1].model = Some("model-b".into());
                lease.poll_scope(|| {
                    attach_current_attempt_usage_chain(chain);
                    finish_current_attempt_after_completed_response(Some(chain_usage(30, 3)));
                });
            })
            .await;
        let (attempts, _) = collector.close();
        assert_eq!(attempts.len(), 3);
        assert!(matches!(
            attempts[0].outcome(),
            AttemptUsageOutcome::Invalid {
                observed: TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: None,
                    ..
                },
                reason: InvalidUsageReason::MissingOutput,
            }
        ));
        assert!(
            attempts[1..]
                .iter()
                .all(|attempt| matches!(attempt.outcome(), AttemptUsageOutcome::Complete(_)))
        );
    }

    #[tokio::test]
    async fn incomplete_chain_with_only_invalid_attempts_stays_invalid() {
        use crate::dispatch::{AccountedCallReport, CallAccountingState};

        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                let mut chain = test_chain();
                chain.prior.truncate(1);
                chain.prior[0].usage.as_mut().unwrap().output_tokens = None;
                lease.poll_scope(|| attach_current_attempt_usage_chain(chain));
                lease.record_native_incomplete(Some(TokenUsage {
                    cache_creation_input_tokens: Some(1),
                    ..TokenUsage::default()
                }));
            })
            .await;
        let (attempts, route) = collector.close();
        let report = AccountedCallReport::new(None).with_attempts(attempts, route);
        assert_eq!(report.accounting_state(), CallAccountingState::Invalid);
        assert!(matches!(
            report.attempts()[1].outcome(),
            AttemptUsageOutcome::Invalid {
                observed: TokenUsage {
                    cache_creation_input_tokens: Some(1),
                    ..
                },
                reason: InvalidUsageReason::MissingInput,
            }
        ));
        assert!(
            report
                .attempts()
                .iter()
                .all(|attempt| matches!(attempt.outcome(), AttemptUsageOutcome::Invalid { .. }))
        );
    }

    #[tokio::test]
    async fn incomplete_chain_with_valid_or_missing_prior_stays_unknown() {
        use crate::dispatch::{AccountedCallReport, CallAccountingState};

        for missing in [false, true] {
            let collector = CallAccountingCollector::default();
            collector
                .scope(async {
                    let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                    let mut chain = test_chain();
                    chain.prior[0].usage.as_mut().unwrap().output_tokens = None;
                    if missing {
                        chain.prior[1].usage = None;
                    }
                    lease.poll_scope(|| attach_current_attempt_usage_chain(chain));
                    lease.record_native_incomplete(Some(TokenUsage {
                        cache_creation_input_tokens: Some(1),
                        ..TokenUsage::default()
                    }));
                })
                .await;
            let (attempts, route) = collector.close();
            let report = AccountedCallReport::new(None).with_attempts(attempts, route);
            assert_eq!(
                report.accounting_state(),
                CallAccountingState::OutcomeUnknown
            );
            assert!(
                report
                    .attempts()
                    .iter()
                    .all(|attempt| !matches!(attempt.outcome(), AttemptUsageOutcome::Complete(_)))
            );
        }
    }

    #[tokio::test]
    async fn incomplete_chain_billable_projection_counts_each_observation_once() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                lease.poll_scope(|| attach_current_attempt_usage_chain(test_chain()));
                lease.record_native_incomplete(Some(chain_usage(7, 1)));
                let total = current_billable_usage().expect("observed usage");
                assert_eq!(
                    (total.input_tokens, total.output_tokens),
                    (Some(37), Some(4))
                );
            })
            .await;
    }

    #[tokio::test]
    async fn incomplete_stream_observation_does_not_erase_other_usage() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let first = AttemptLease::begin("provider".into(), "first".into()).unwrap();
                first.poll_scope(|| {
                    finish_current_attempt_after_completed_response(Some(chain_usage(10, 2)));
                });
                let second = AttemptLease::begin("provider".into(), "second".into()).unwrap();
                second.poll_scope(|| {
                    NativeIncompleteObserver::current()
                        .unwrap()
                        .record_untrusted_stream_usage(Some(TokenUsage {
                            output_tokens: Some(3),
                            ..TokenUsage::default()
                        }));
                });
                let total = current_billable_usage().expect("first attempt remains observable");
                assert_eq!(
                    (total.input_tokens, total.output_tokens),
                    (Some(10), Some(2))
                );
            })
            .await;
    }

    #[tokio::test]
    async fn expanded_usage_keeps_carriers_only_when_all_billable_attempts_report_them() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let first = AttemptLease::begin("provider".into(), "first".into()).unwrap();
                first.poll_scope(|| {
                    finish_current_attempt_after_completed_response(Some(TokenUsage {
                        reasoning_tokens: Some(30),
                        provider_total_tokens: Some(50),
                        provider_cost_usd: Some(0.01),
                        ..chain_usage(10, 2)
                    }));
                });
                let second = AttemptLease::begin("provider".into(), "second".into()).unwrap();
                second.poll_scope(|| {
                    attach_current_attempt_usage_chain(test_chain());
                    finish_current_attempt_after_completed_response(Some(chain_usage(30, 3)));
                    let total = current_billable_usage().unwrap();
                    assert_eq!(
                        (total.input_tokens, total.output_tokens),
                        (Some(70), Some(8))
                    );
                    assert_eq!(total.reasoning_tokens, None);
                    assert_eq!(total.provider_total_tokens, None);
                    assert_eq!(total.provider_cost_usd, None);
                });
            })
            .await;
    }

    #[tokio::test]
    async fn expanded_usage_retains_reported_zero_carriers_for_only_billable_terminal() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease = AttemptLease::begin("provider".into(), "route".into()).unwrap();
                lease.poll_scope(|| {
                    let mut chain = test_chain();
                    for prior in &mut chain.prior {
                        prior.usage = None;
                    }
                    attach_current_attempt_usage_chain(chain);
                    finish_current_attempt_after_completed_response(Some(TokenUsage {
                        reasoning_tokens: Some(0),
                        provider_total_tokens: Some(12),
                        provider_cost_usd: Some(0.0),
                        ..chain_usage(30, 3)
                    }));
                    let total = current_billable_usage().unwrap();
                    assert_eq!(total.reasoning_tokens, Some(0));
                    assert_eq!(total.provider_total_tokens, Some(12));
                    assert_eq!(total.provider_cost_usd, Some(0.0));
                });
            })
            .await;
        let (attempts, _) = collector.close();
        let AttemptUsageOutcome::Complete(terminal) = attempts[2].outcome() else {
            panic!("terminal must retain its complete usage");
        };
        assert_eq!(terminal.reasoning_tokens, Some(0));
        assert_eq!(terminal.provider_total_tokens, Some(12));
        assert_eq!(terminal.provider_cost_usd, Some(0.0));
    }

    #[test]
    fn cache_write_split_preserves_ordinary_usage_but_not_excess_reads() {
        let usage = TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_input_tokens: Some(20),
            cache_creation_input_tokens: Some(120),
            ..Default::default()
        };
        assert!(matches!(
            classify_usage(Some(usage.clone())),
            AttemptUsageOutcome::Complete(_)
        ));
        assert!(matches!(
            classify_usage(Some(TokenUsage {
                cached_input_tokens: Some(120),
                ..usage
            })),
            AttemptUsageOutcome::Invalid {
                reason: InvalidUsageReason::CachedInputExceedsInput,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn cache_write_split_keeps_only_observed_interrupted_usage() {
        for observed in [false, true] {
            let collector = CallAccountingCollector::default();
            let lease = collector
                .scope(async { AttemptLease::begin("provider".into(), "model".into()).unwrap() })
                .await;
            if observed {
                lease.observe_stream_usage(TokenUsage {
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cached_input_tokens: Some(20),
                    cache_creation_input_tokens: Some(120),
                    ..Default::default()
                });
            }
            let (report, _) = collector.close();
            assert_eq!(report.len(), 1);
            let AttemptUsageOutcome::OutcomeUnknown { observed: usage } = report[0].outcome()
            else {
                panic!("an interrupted stream must not be promoted to complete");
            };
            assert_eq!(usage.is_some(), observed);
        }
    }

    #[test]
    fn usage_classification_preserves_missing_zero_and_invalid_distinctions() {
        assert!(matches!(classify_usage(None), AttemptUsageOutcome::Missing));
        assert!(matches!(
            classify_usage(Some(TokenUsage {
                input_tokens: None,
                output_tokens: None,
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            })),
            AttemptUsageOutcome::Missing
        ));
        assert!(matches!(
            classify_usage(Some(TokenUsage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                cached_input_tokens: Some(0),
                cache_creation_input_tokens: None,
                ..Default::default()
            })),
            AttemptUsageOutcome::Complete(_)
        ));
        assert!(matches!(
            classify_usage(Some(TokenUsage {
                input_tokens: None,
                output_tokens: Some(1),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            })),
            AttemptUsageOutcome::Invalid {
                reason: InvalidUsageReason::MissingInput,
                ..
            }
        ));
        assert!(matches!(
            classify_usage(Some(TokenUsage {
                input_tokens: Some(1),
                output_tokens: Some(1),
                cached_input_tokens: Some(2),
                cache_creation_input_tokens: None,
                ..Default::default()
            })),
            AttemptUsageOutcome::Invalid {
                reason: InvalidUsageReason::CachedInputExceedsInput,
                ..
            }
        ));
        assert!(matches!(
            classify_usage(Some(TokenUsage {
                input_tokens: Some(u64::MAX),
                output_tokens: Some(1),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            })),
            AttemptUsageOutcome::Invalid {
                reason: InvalidUsageReason::TotalOverflow,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn close_finalizes_pending_once_and_rejects_late_writes() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;

        let (report, successful_route) = collector.close();
        assert_eq!(report.len(), 1);
        assert!(successful_route.is_none());
        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
        lease.observe_stream_usage(TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        });
        assert!(collector.close().0.is_empty());
    }

    #[tokio::test]
    async fn close_turns_unfinished_usage_snapshot_into_unknown_lower_bound() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;
        lease.observe_stream_usage(TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            cached_input_tokens: Some(1),
            cache_creation_input_tokens: None,
            ..Default::default()
        });

        let (report, _) = collector.close();
        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(2),
                    cached_input_tokens: Some(1),
                    cache_creation_input_tokens: None,
                    ..
                })
            }
        ));
    }

    #[tokio::test]
    async fn close_turns_unfinished_invalid_usage_into_unknown_without_a_lower_bound() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;
        lease.observe_stream_usage(TokenUsage {
            input_tokens: None,
            output_tokens: Some(2),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        });

        let (report, _) = collector.close();
        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
    }

    #[tokio::test]
    async fn runtime_interruption_cannot_restore_invalid_usage_after_an_unresolved_stream_end() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease =
                    AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                        .expect("scoped first poll creates a lease");
                let invalid = TokenUsage {
                    input_tokens: None,
                    output_tokens: Some(2),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                };
                lease.observe_stream_usage(invalid.clone());
                lease.set_unknown();
                record_stream_interruption_usage(invalid);
            })
            .await;

        let (report, _) = collector.close();
        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
    }

    #[tokio::test]
    async fn poll_scope_restores_the_stack_after_a_completed_poll() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let lease =
                    AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                        .expect("scoped first poll creates a lease");
                lease.poll_scope(|| ());
                let key = collector_key(&lease.collector);
                assert!(
                    POLL_STACK
                        .try_with(|stack| {
                            stack
                                .borrow()
                                .iter()
                                .all(|(stack_key, _)| *stack_key != key)
                        })
                        .expect("collector scope installs a poll stack")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn final_stream_outcome_ignores_later_usage_snapshots() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;
        lease.finish_stream();
        lease.observe_stream_usage(TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        });

        let (report, _) = collector.close();
        assert!(matches!(report[0].outcome(), AttemptUsageOutcome::Missing));
    }

    #[tokio::test]
    async fn unfinished_stream_replaces_cumulative_usage_snapshot_before_close() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;

        lease.observe_stream_usage(TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            cached_input_tokens: Some(1),
            cache_creation_input_tokens: None,
            ..Default::default()
        });
        lease.observe_stream_usage(TokenUsage {
            input_tokens: Some(15),
            output_tokens: Some(3),
            cached_input_tokens: Some(2),
            cache_creation_input_tokens: None,
            ..Default::default()
        });

        let (report, _) = collector.close();
        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(TokenUsage {
                    input_tokens: Some(15),
                    output_tokens: Some(3),
                    cached_input_tokens: Some(2),
                    cache_creation_input_tokens: None,
                    ..
                })
            }
        ));
    }

    #[tokio::test]
    async fn close_wins_against_a_late_stream_write() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;

        let (report, _) = collector.close();
        lease.observe_stream_usage(TokenUsage {
            input_tokens: Some(99),
            output_tokens: Some(1),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        });

        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
        assert!(
            collector.close().0.is_empty(),
            "late writes cannot reopen a report"
        );
    }

    #[tokio::test]
    async fn aborted_task_dropping_a_started_lease_reports_unknown() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;
        let task = zeroclaw_spawn::spawn!(async move {
            let _lease = lease;
            futures_util::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        let _ = task.await;

        let (report, _) = collector.close();
        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
        ));
    }

    #[tokio::test]
    async fn close_and_late_write_race_is_atomic_and_never_reopens() {
        let collector = CallAccountingCollector::default();
        let lease = collector
            .scope(async {
                AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                    .expect("scoped first poll creates a lease")
            })
            .await;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let writer_barrier = Arc::clone(&barrier);
        let writer = std::thread::spawn(move || {
            writer_barrier.wait();
            lease.observe_stream_usage(TokenUsage {
                input_tokens: Some(9),
                output_tokens: Some(1),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            });
        });

        barrier.wait();
        let (report, _) = collector.close();
        writer.join().expect("writer thread must finish");

        assert_eq!(report.len(), 1);
        assert!(matches!(
            report[0].outcome(),
            AttemptUsageOutcome::OutcomeUnknown { observed: None }
                | AttemptUsageOutcome::OutcomeUnknown { observed: Some(_) }
        ));
        assert!(
            collector.close().0.is_empty(),
            "closed collector cannot reopen"
        );
    }

    #[tokio::test]
    async fn current_billable_usage_preserves_optional_carriers_and_mixed_reporting() {
        let collector = CallAccountingCollector::default();
        collector
            .scope(async {
                let first =
                    AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                        .expect("first lease");
                first.finish_error_with_usage(Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(2),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: None,
                    reasoning_tokens: Some(30),
                    provider_total_tokens: Some(50),
                    provider_cost_usd: Some(0.01),
                }));

                let second =
                    AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                        .expect("second lease");
                second.finish_error_with_usage(Some(TokenUsage {
                    input_tokens: Some(5),
                    output_tokens: Some(1),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: None,
                    reasoning_tokens: Some(0),
                    provider_total_tokens: Some(12),
                    provider_cost_usd: Some(0.0),
                }));

                let unanimous = current_billable_usage().expect("billable aggregate");
                assert_eq!(unanimous.input_tokens, Some(15));
                assert_eq!(unanimous.reasoning_tokens, Some(30));
                assert_eq!(unanimous.provider_total_tokens, Some(62));
                assert_eq!(unanimous.provider_cost_usd, Some(0.01));

                let third =
                    AttemptLease::begin("configured.provider".to_string(), "model".to_string())
                        .expect("third lease");
                third.finish_error_with_usage(Some(TokenUsage {
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: None,
                    reasoning_tokens: None,
                    provider_total_tokens: None,
                    provider_cost_usd: None,
                }));

                let mixed = current_billable_usage().expect("mixed aggregate");
                assert_eq!(mixed.input_tokens, Some(16));
                assert_eq!(mixed.reasoning_tokens, None);
                assert_eq!(mixed.provider_total_tokens, None);
                assert_eq!(mixed.provider_cost_usd, None);
            })
            .await;
    }
}

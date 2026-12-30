//! Shared context for the per-iteration turn step functions. Most fields are
//! immutable for the turn; `serving_provider_name` and `serving_model` are
//! mutated per iteration when vision routing selects a different provider.

use super::events::DraftEvent;
use crate::approval::ApprovalManager;
use crate::hooks::HookRunner;
use crate::observability::Observer;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::agent::TurnEvent;
use zeroclaw_api::channel::Channel;
use zeroclaw_config::schema::{PacingConfig, ResolvedContextLimits, StreamReasoningMode};

pub(crate) struct TurnCtx<'a> {
    pub(crate) observer: &'a dyn Observer,
    pub(crate) provider_name: &'a str,
    pub(crate) model: &'a str,
    pub(crate) context_limits: ResolvedContextLimits,
    pub(crate) temperature: Option<f64>,
    pub(crate) approval: Option<&'a ApprovalManager>,
    /// The resolved operator policy for persistent-session-prompt mutations.
    /// This is computed once at turn entry from global config and the effective
    /// agent's risk profile; model output cannot alter it.
    pub(crate) session_prompt_approval_required: bool,
    pub(crate) channel_name: &'a str,
    pub(crate) channel_reply_target: Option<&'a str>,
    /// Alias of the channel instance the turn came from, from its ingress
    /// envelope. `channel` cannot name it: that handle may be an approval
    /// route to another channel.
    pub(crate) channel_alias: Option<&'a str>,
    /// Thread of the inbound message, from the turn's ingress envelope, for
    /// prompts sent back to `channel_reply_target`.
    pub(crate) channel_thread_ts: Option<&'a str>,
    pub(crate) cancellation_token: Option<&'a CancellationToken>,
    /// The substituted root Goal lifetime closes admission and interrupts
    /// tools, but dispatched provider work must drain for accounting.
    pub(crate) dispatch_drains_goal_root_stop: bool,
    pub(crate) on_delta: Option<&'a Sender<DraftEvent>>,
    pub(crate) event_tx: Option<&'a Sender<TurnEvent>>,
    pub(crate) hooks: Option<&'a HookRunner>,
    pub(crate) dedup_exempt_tools: &'a [String],
    pub(crate) pacing: &'a PacingConfig,
    pub(crate) strict_tool_parsing: bool,
    pub(crate) channel: Option<&'a dyn Channel>,
    pub(crate) draft_reasoning: StreamReasoningMode,
    pub(crate) turn_id: &'a str,
    pub(crate) agent_alias: Option<&'a str>,
    /// The delegating agent's alias when this loop is a nested cross-agent
    /// execution (a live SOP step naming a different agent): `agent_alias` is
    /// the EFFECTIVE agent whose policy/tools execute; this keeps the parent
    /// correlation on every emitted record. `None` for ordinary turns.
    pub(crate) parent_agent_alias: Option<&'a str>,
    /// Per-iteration override for the provider that served the current LLM
    /// call when vision routing resolved a different provider. Owned `String`
    /// because the vision-resolved name's lifetime is the iteration scope.
    /// This is only used for vision routing without Reliable wrapping;
    /// when Reliable produces an AcceptedRoute, the AcceptedRoute tuple is
    /// the authoritative identity and this field is ignored.
    pub(crate) serving_provider_name: Option<String>,
    /// Per-iteration override for the model that served the current LLM call
    /// when vision routing selected a different model. This is only used for
    /// vision routing without Reliable wrapping; when Reliable produces an
    /// AcceptedRoute, the AcceptedRoute tuple is the authoritative identity
    /// and this field is ignored.
    pub(crate) serving_model: Option<String>,
}

/// Lightweight metadata for turn-level event emission.
/// Built at emission call sites from the turn's borrows — not a cached duplicate.
/// The values are borrows from the turn mint site; the mint site stays the
/// single source of truth for the `(channel, agent_alias, turn_id)` triple.
#[derive(Clone, Copy, Debug)]
pub struct TurnMeta<'a> {
    pub agent_alias: Option<&'a str>,
    pub parent_agent_alias: Option<&'a str>,
    pub turn_id: &'a str,
    pub channel_name: &'a str,
}

impl<'a> TurnCtx<'a> {
    /// Materialize the route-specific view for one provider call. The base
    /// context remains the turn metadata owner; provider/model/limits are
    /// resolved at the call boundary so a vision override cannot inherit the
    /// starting text route's policy or attribution.
    pub(crate) fn for_route<'b>(
        &'b self,
        provider_name: &'b str,
        model: &'b str,
        context_limits: ResolvedContextLimits,
    ) -> TurnCtx<'b>
    where
        'a: 'b,
    {
        TurnCtx {
            observer: self.observer,
            provider_name,
            model,
            context_limits,
            temperature: self.temperature,
            approval: self.approval,
            session_prompt_approval_required: self.session_prompt_approval_required,
            channel_name: self.channel_name,
            channel_reply_target: self.channel_reply_target,
            channel_alias: self.channel_alias,
            channel_thread_ts: self.channel_thread_ts,
            cancellation_token: self.cancellation_token,
            dispatch_drains_goal_root_stop: self.dispatch_drains_goal_root_stop,
            on_delta: self.on_delta,
            event_tx: self.event_tx,
            hooks: self.hooks,
            dedup_exempt_tools: self.dedup_exempt_tools,
            pacing: self.pacing,
            strict_tool_parsing: self.strict_tool_parsing,
            channel: self.channel,
            draft_reasoning: self.draft_reasoning,
            turn_id: self.turn_id,
            agent_alias: self.agent_alias,
            parent_agent_alias: self.parent_agent_alias,
            serving_provider_name: Some(provider_name.to_string()),
            serving_model: Some(model.to_string()),
        }
    }

    pub(crate) fn dispatch_cancellation_token(&self) -> Option<&'a CancellationToken> {
        if self.dispatch_drains_goal_root_stop {
            None
        } else {
            self.cancellation_token
        }
    }

    pub(crate) fn meta(&self) -> TurnMeta<'a> {
        TurnMeta {
            agent_alias: self.agent_alias,
            parent_agent_alias: self.parent_agent_alias,
            turn_id: self.turn_id,
            channel_name: self.channel_name,
        }
    }
}

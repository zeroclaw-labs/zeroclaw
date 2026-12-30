//! The agent turn engine, decomposed into single-purpose step modules.

pub(crate) mod approval_gate;
pub(crate) mod call_prep;
pub(crate) mod context;
pub(crate) mod context_recovery;
pub(crate) mod delivery_defaults;
pub(crate) mod elicitation;
pub(crate) mod events;
pub(crate) mod execution;
pub(crate) mod history_append;
pub(crate) mod history_window;
pub(crate) mod knobs;
pub(crate) mod max_iter;
pub(crate) mod media_degrade;
mod native_replies;
pub(crate) mod outcome;
pub(crate) mod parse_response;
pub(crate) mod post_exec;
pub(crate) mod progress;
pub(crate) mod protocol_detect;
pub(crate) mod provider_call;
pub(crate) use zeroclaw_infra::redact;
pub(crate) mod repetition;
pub(crate) mod results_collect;
pub(crate) mod steering;
pub(crate) mod stream_consume;
pub(crate) mod stream_guard;
pub(crate) mod summary_compaction;
pub(crate) mod tool_specs;
pub(crate) mod vision_route;

pub(crate) use call_prep::{PreparedToolCalls, prepare_tool_calls};
pub(crate) use context::{TurnCtx, TurnMeta};
pub(crate) use context_recovery::{
    ContextRecovery, record_llm_failure, try_recover_context_overflow,
};
#[cfg(test)]
pub(crate) use delivery_defaults::maybe_inject_channel_delivery_defaults;
pub use events::{
    DRAFT_PLACEHOLDER, DraftEvent, PROGRESS_MIN_INTERVAL_MS, ProgressEvent, REASONING_FULL_PREFIX,
    StreamDelta, THINKING_STATUS_PREFIX, is_thinking_status_text, thinking_status_label_round,
    thinking_status_round, thinking_status_text,
};
pub use execution::{
    ResolvedAgentExecution, ResolvedIo, ResolvedModelAccess, ResolvedRuntimeKnobs,
};
pub(crate) use history_window::preflight_history_maintenance;
pub use knobs::{LoopKnobs, MaxIterationBehavior, SummaryCompaction};
pub(crate) use max_iter::finish_after_max_iterations;
pub(crate) use native_replies::NativeReplyTrace;
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub use outcome::MalformedToolProtocolExhausted;
#[doc(hidden)]
pub use outcome::current_model_switch_state;
pub use outcome::{
    ContextWindowExceeded, SystemPromptFloorExceedsBudget, append_safeguard_fallback_notice,
    context_window_exceeded_from_error, is_semantic_empty_terminal_completion,
    semantic_empty_terminal_completion_message, terminal_completion_error_message,
};
pub use outcome::{
    ModelSwitchCallback, ModelSwitchRequested, ServedRoute, ServedRouteSink, ToolLoopCancelled,
    is_model_switch_requested, is_tool_loop_cancelled,
};
pub(crate) use outcome::{SteeringPending, StreamCancelledAfterOutput};
pub(crate) use outcome::{
    current_provider_allowlist, model_switch_provider_allowed,
    scope_model_switch_provider_allowlist, scope_model_switch_state,
};
#[cfg(test)]
pub(crate) use parse_response::build_native_assistant_history;
pub(crate) use parse_response::{
    interpret_chat_response, record_accepted_chat_response, resolve_display_text,
    unforwarded_narration,
};
pub(crate) use post_exec::record_executed_outcomes;
use provider_call::call_provider_with_live_reply;
pub(crate) use provider_call::{
    ProviderCallOutcome, announce_budget_warning, announce_llm_request, enforce_tool_loop_budget,
};
pub use redact::scrub_credentials;
pub(crate) use results_collect::{check_identical_output_abort, collect_tool_results};
pub use steering::{
    SteeringAdmission, SteeringAdmit, SteeringInput, SteeringPosture, drain_steering_messages,
};
#[cfg(test)]
pub(crate) use stream_consume::consume_provider_streaming_response;
#[cfg(test)]
use tool_specs::IterationToolSpecs;
pub(crate) use tool_specs::build_iteration_tool_specs;
pub(crate) use vision_route::{VisionProviderSource, prepare_messages_for_iteration};

use crate::agent::execution_tree_budget::{ExecutionTreeBudget, ExecutionTreeReservation};
use crate::agent::system_prompt::{NATIVE_TOOLS_TASK_FRAMING, NO_TOOLS_TASK_FRAMING};
use crate::agent::tool_execution::{
    ToolDispatchContext, execute_tools_parallel, execute_tools_sequential,
    should_execute_tools_in_parallel,
};
use crate::live_config_authority::AgentExecutionAdmission;
use crate::security::ingress::{IngressPolicy, ingress_policy, steering_policy};
use crate::util::truncate_with_ellipsis;
use anyhow::Result;
use std::collections::{HashSet, VecDeque};
use std::io::Write as _;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::agent::TurnEvent;
use zeroclaw_api::channel::Channel;
use zeroclaw_api::ingress::{IngressContext, IngressDecision, Transport};
use zeroclaw_providers::multimodal::ImagePreparationPolicy;
use zeroclaw_providers::{ChatMessage, ModelProvider};

/// Position of an engine-injected recalled-memory block within the target
/// user message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryPlacement {
    #[default]
    Prefix,
    Suffix,
}

/// The injector's exact raw-history position, carried through prefix trims.
#[derive(Clone)]
pub struct MemoryPreamble {
    pub preamble: String,
    pub index: usize,
    pub placement: MemoryPlacement,
}

impl MemoryPreamble {
    pub fn strip_from<'a>(&self, content: &'a str) -> &'a str {
        match self.placement {
            MemoryPlacement::Prefix => content.strip_prefix(&self.preamble).unwrap_or(content),
            MemoryPlacement::Suffix => content.strip_suffix(&self.preamble).unwrap_or(content),
        }
    }

    /// Remove this turn's recalled context from its recorded user row.
    ///
    /// The caller must preserve or remap `index` through history trims. A
    /// missing row, non-user role, or mismatched placement leaves history unchanged;
    /// this method never searches other rows. Returns whether bytes were removed.
    pub fn strip_from_history(&self, history: &mut [ChatMessage]) -> bool {
        let Some(message) = history.get_mut(self.index) else {
            return false;
        };
        if message.role != "user" {
            return false;
        }
        let stripped = self.strip_from(&message.content);
        if stripped.len() == message.content.len() {
            return false;
        }
        message.content = stripped.to_owned();
        true
    }
}

#[cfg(test)]
mod memory_preamble_lifetime_tests {
    use super::*;

    #[test]
    fn recorded_memory_strips_only_its_exact_user_position() {
        let mut history = vec![
            ChatMessage::user("recalled\n\noriginal"),
            ChatMessage::user("recalled\n\noriginal"),
            ChatMessage::assistant("candidate"),
        ];
        let untouched = history[0].clone();
        let record = MemoryPreamble {
            preamble: "recalled\n\n".into(),
            placement: MemoryPlacement::Prefix,
            index: 1,
        };
        assert!(record.strip_from_history(&mut history));
        assert_eq!(history[0].content, untouched.content);
        assert_eq!(history[1].content, "original");
        assert_eq!(history[2].content, "candidate");
    }

    #[test]
    fn recorded_memory_strips_only_the_injected_suffix() {
        let mut history = [ChatMessage::user("memory original memory")];
        let record = MemoryPreamble {
            preamble: " memory".into(),
            placement: MemoryPlacement::Suffix,
            index: 0,
        };
        assert!(record.strip_from_history(&mut history));
        assert_eq!(history[0].content, "memory original");
        assert!(!record.strip_from_history(&mut history));
    }

    #[test]
    fn recorded_memory_does_not_search_for_a_matching_row() {
        for (index, role, content) in [
            (0, "assistant", "recalled\n\noriginal"),
            (0, "user", "a different prefix"),
            (usize::MAX, "user", "recalled\n\noriginal"),
        ] {
            let mut history = vec![ChatMessage {
                role: role.into(),
                content: content.into(),
            }];
            let before = serde_json::to_value(&history).unwrap();
            let record = MemoryPreamble {
                preamble: "recalled\n\n".into(),
                placement: MemoryPlacement::Prefix,
                index,
            };
            assert!(!record.strip_from_history(&mut history));
            assert_eq!(serde_json::to_value(history).unwrap(), before);
        }
    }

    #[test]
    fn recorded_memory_strip_uses_the_trimmed_position() {
        let mut history = vec![
            ChatMessage::system("policy"),
            ChatMessage::user("older request"),
            ChatMessage::assistant("older answer"),
            ChatMessage::user("recalled\n\nretained request"),
            ChatMessage::assistant("retained answer"),
        ];
        let mut record = Some(MemoryPreamble {
            preamble: "recalled\n\n".into(),
            placement: MemoryPlacement::Prefix,
            index: 3,
        });
        let mut breadcrumb = false;
        let trim = surface_oversized_dispatch_if_needed(
            &mut record,
            &mut history,
            &mut breadcrumb,
            100,
            1,
            None,
        );
        assert_eq!(trim.outcome, PreDispatchOutcome::Trimmed);
        assert!(breadcrumb);
        let record = record.unwrap();
        assert_eq!(record.index, 2);
        assert!(record.strip_from_history(&mut history));
        assert_eq!(history[2].content, "retained request");
        assert_eq!(
            history[1].content,
            crate::agent::history_trim::breadcrumb().content
        );
    }

    #[test]
    fn trimming_the_owned_memory_row_clears_its_record() {
        let mut history = vec![
            ChatMessage::system("policy"),
            ChatMessage::user("recalled\n\nolder request"),
            ChatMessage::assistant("older answer"),
            ChatMessage::user("retained request"),
            ChatMessage::assistant("retained answer"),
        ];
        let mut record = Some(MemoryPreamble {
            preamble: "recalled\n\n".into(),
            placement: MemoryPlacement::Prefix,
            index: 1,
        });
        let mut breadcrumb = false;
        let trim = surface_oversized_dispatch_if_needed(
            &mut record,
            &mut history,
            &mut breadcrumb,
            100,
            1,
            None,
        );
        assert_eq!(trim.outcome, PreDispatchOutcome::Trimmed);
        assert!(record.is_none());
        assert_eq!(history[2].content, "retained request");
        assert_eq!(history[3].content, "retained answer");
    }
}

pub(super) fn retention_layout(history: &[ChatMessage], crumb: bool) -> (usize, usize, bool) {
    (
        history.len(),
        history
            .iter()
            .take_while(|message| message.role == "system")
            .count(),
        crumb,
    )
}

pub(super) fn remap_memory_after_trim(
    injected: &mut Option<MemoryPreamble>,
    before: (usize, usize, bool),
    history: &[ChatMessage],
    crumb: bool,
) {
    let (start, dropped, inserted) = retained_slot_change(before, history, crumb);
    if let Some(target) = injected {
        if (start..start.saturating_add(dropped)).contains(&target.index) {
            *injected = None;
        } else if target.index >= start {
            target.index = target
                .index
                .saturating_sub(dropped)
                .saturating_add(inserted);
        }
    }
}

fn retained_slot_change(
    before: (usize, usize, bool),
    history: &[ChatMessage],
    crumb: bool,
) -> (usize, usize, usize) {
    let inserted = usize::from(crumb && !before.2);
    let dropped = before
        .0
        .saturating_add(inserted)
        .saturating_sub(history.len());
    let start = before.1 + usize::from(before.2);
    (start, dropped, inserted)
}

fn remap_replies_after_trim(
    native_replies: Option<&mut NativeReplyTrace>,
    before: (usize, usize, bool),
    history: &[ChatMessage],
    crumb: bool,
) {
    if let Some(trace) = native_replies {
        let (start, dropped, inserted) = retained_slot_change(before, history, crumb);
        trace.remap_raw_after_trim(start, dropped, inserted);
    }
}

pub(crate) fn retained_context_snapshot(
    injected: &Option<MemoryPreamble>,
    history: &[ChatMessage],
    breadcrumb: bool,
) -> zeroclaw_api::agent::RetainedContextSnapshot {
    retained_context_snapshot_with_memory(
        history,
        breadcrumb,
        injected
            .as_ref()
            .map(|target| (target.preamble.as_str(), target.index, target.placement)),
    )
}

pub(crate) fn retained_context_snapshot_with_memory(
    history: &[ChatMessage],
    breadcrumb: bool,
    injected: Option<(&str, usize, MemoryPlacement)>,
) -> zeroclaw_api::agent::RetainedContextSnapshot {
    zeroclaw_api::agent::RetainedContextSnapshot {
        // Reuse the Agent's canonical replay path so native tool calls/results
        // stay typed and the owner-tracked memory provenance is honored by the
        // caller that has it. This is deliberately not a role-only projection.
        retained_messages: injected
            .map_or_else(
                || crate::agent::Agent::replay_loop_messages_for_retention(history),
                |(preamble, index, placement)| {
                    crate::agent::Agent::replay_loop_messages_with_memory(
                        history, preamble, index, placement,
                    )
                },
            )
            .into_iter()
            .filter(|message| {
                !matches!(
                    message,
                    zeroclaw_api::model_provider::ConversationMessage::Chat(chat)
                        if chat.role == "system"
                )
            })
            .map(|message| match message {
                zeroclaw_api::model_provider::ConversationMessage::AssistantToolCalls {
                    text,
                    tool_calls,
                    reasoning_content: _,
                } => zeroclaw_api::model_provider::ConversationMessage::AssistantToolCalls {
                    text,
                    tool_calls,
                    reasoning_content: None,
                },
                other => other,
            })
            .collect(),
        breadcrumb,
    }
}

/// Maximum malformed internal tool-protocol retries before returning a safe fallback.
pub(crate) const MAX_MALFORMED_TOOL_PROTOCOL_RETRIES: usize = 2;

/// Resolve capacity + proactive-trim budget for one `(provider, model)` route.
///
/// The turn engine's SINGLE authority for per-call limits. Daemon-backed agents
/// hand in a closure that reads the shared live `Config`, so a config reload
/// between turns is observed; configless (test) paths omit it and the loop
/// falls back to the route pair resolved at the turn boundary. Keeping one
/// resolver here prevents the loop from recomputing half the pair from a
/// construction-time config snapshot.
pub type ContextLimitsResolver =
    Arc<dyn Fn(&str, &str) -> zeroclaw_config::schema::ResolvedContextLimits + Send + Sync>;

/// Default maximum agentic tool-use iterations per user message to prevent runaway loops.
/// Used as a safe fallback when `max_tool_iterations` is unset or configured as zero.
pub(crate) const DEFAULT_MAX_TOOL_ITERATIONS: usize =
    zeroclaw_config::runtime_defaults::MAX_TOOL_ITERATIONS;

const PROVIDER_IMAGE_ROUTE_MAX_ENTRIES: usize = 8;
const PROVIDER_IMAGE_ACCEPTED_MAX_ENTRIES: usize = 32;
const PROVIDER_IMAGE_QUARANTINED_MAX_ENTRIES: usize = 32;

type ProviderImageId = zeroclaw_providers::multimodal::ProviderImageId;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProviderImageRoute {
    provider: String,
    model: String,
}

#[derive(Debug, Default)]
struct ProviderImageRouteState {
    accepted: VecDeque<ProviderImageId>,
    quarantined: VecDeque<ProviderImageId>,
}

/// Provider-facing replay state. Canonical conversation history remains the
/// only durable message source; this state only materializes a route-local view.
#[derive(Debug, Default)]
pub(crate) struct ProviderImageState {
    routes: VecDeque<(ProviderImageRoute, ProviderImageRouteState)>,
}

impl ProviderImageState {
    fn route(provider: &str, model: &str) -> ProviderImageRoute {
        ProviderImageRoute {
            provider: provider.to_string(),
            model: model.to_string(),
        }
    }

    fn touch_route(&mut self, route: &ProviderImageRoute) -> Option<&ProviderImageRouteState> {
        let index = self
            .routes
            .iter()
            .position(|(candidate, _)| candidate == route)?;
        let entry = self.routes.remove(index)?;
        self.routes.push_back(entry);
        self.routes.back().map(|(_, state)| state)
    }

    fn route_mut(&mut self, route: ProviderImageRoute) -> &mut ProviderImageRouteState {
        if let Some(index) = self
            .routes
            .iter()
            .position(|(candidate, _)| candidate == &route)
            && let Some(entry) = self.routes.remove(index)
        {
            self.routes.push_back(entry);
        } else {
            if self.routes.len() >= PROVIDER_IMAGE_ROUTE_MAX_ENTRIES {
                self.routes.pop_front();
            }
            self.routes
                .push_back((route, ProviderImageRouteState::default()));
        }
        &mut self.routes.back_mut().expect("route was just inserted").1
    }

    fn retain_recent(
        ids: &mut VecDeque<ProviderImageId>,
        incoming: &[ProviderImageId],
        max_entries: usize,
    ) {
        for image in incoming {
            if let Some(index) = ids.iter().position(|candidate| candidate == image) {
                ids.remove(index);
            }
            ids.push_back(*image);
        }
        while ids.len() > max_entries {
            ids.pop_front();
        }
    }

    fn accepted(&mut self, route: &ProviderImageRoute) -> Vec<ProviderImageId> {
        self.touch_route(route)
            .map(|state| state.accepted.iter().copied().collect())
            .unwrap_or_default()
    }

    fn quarantined(&mut self, route: &ProviderImageRoute) -> Vec<ProviderImageId> {
        self.touch_route(route)
            .map(|state| state.quarantined.iter().copied().collect())
            .unwrap_or_default()
    }

    fn record_success(
        &mut self,
        route: ProviderImageRoute,
        accepted: &[ProviderImageId],
        retried: &[ProviderImageId],
    ) {
        let state = self.route_mut(route);
        Self::retain_recent(
            &mut state.accepted,
            accepted,
            PROVIDER_IMAGE_ACCEPTED_MAX_ENTRIES,
        );
        for image in retried {
            if accepted.contains(image) {
                state.quarantined.retain(|candidate| candidate != image);
            }
        }
    }

    fn record_recovery(
        &mut self,
        route: ProviderImageRoute,
        retained: &[ProviderImageId],
        replaced: &[ProviderImageId],
    ) {
        let state = self.route_mut(route);
        Self::retain_recent(
            &mut state.accepted,
            retained,
            PROVIDER_IMAGE_ACCEPTED_MAX_ENTRIES,
        );
        Self::retain_recent(
            &mut state.quarantined,
            replaced,
            PROVIDER_IMAGE_QUARANTINED_MAX_ENTRIES,
        );
    }
}

fn suppress_quarantined_provider_images(
    messages: &[ChatMessage],
    quarantined: &[zeroclaw_providers::multimodal::ProviderImageId],
    has_new_user_input: bool,
) -> Vec<ChatMessage> {
    let newest_user_message = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, message)| {
            message.role == "user" && !message.content.trim_start().starts_with("[Tool results]")
        })
        .map(|(index, message)| (index, message.clone()));
    let mut filtered =
        zeroclaw_providers::multimodal::omit_provider_image_ids(messages, quarantined);
    if has_new_user_input
        && let Some((index, message)) = newest_user_message
        && let Some(slot) = filtered.get_mut(index)
    {
        *slot = message;
    }
    filtered
}

fn prepare_provider_image_recovery_view(
    messages: &[ChatMessage],
    submitted: &[ProviderImageId],
    accepted: &[ProviderImageId],
) -> Option<(Vec<ChatMessage>, Vec<ProviderImageId>)> {
    let replaced: Vec<_> = submitted
        .iter()
        .copied()
        .filter(|image| !accepted.contains(image))
        .collect();
    if submitted.is_empty() || replaced.is_empty() {
        return None;
    }

    Some((
        zeroclaw_providers::multimodal::omit_provider_image_ids(messages, &replaced),
        replaced,
    ))
}

#[cfg(test)]
mod provider_image_state_tests {
    use super::*;

    fn image_id(payload: &str) -> zeroclaw_providers::multimodal::ProviderImageId {
        zeroclaw_providers::multimodal::provider_image_ids(&[ChatMessage::user(format!(
            "[IMAGE:data:image/png;base64,{payload}]"
        ))])[0]
    }

    fn image_ids(prefix: &str, count: usize) -> Vec<ProviderImageId> {
        (0..count)
            .map(|index| image_id(&format!("{prefix}{index}")))
            .collect()
    }

    #[test]
    fn acceptance_and_quarantine_are_route_local_and_retry_clears_on_success() {
        let accepted = image_id("AAAA");
        let rejected = image_id("BBBB");
        let route_a = ProviderImageState::route("compatible.primary", "model-a");
        let route_b = ProviderImageState::route("compatible.primary", "model-b");
        let mut state = ProviderImageState::default();

        state.record_recovery(route_a.clone(), &[accepted], &[rejected]);
        assert!(state.accepted(&route_a).contains(&accepted));
        assert_eq!(state.quarantined(&route_a), vec![rejected]);
        assert!(state.accepted(&route_b).is_empty());
        assert!(state.quarantined(&route_b).is_empty());

        state.record_success(route_a.clone(), &[rejected], &[rejected]);
        assert!(state.accepted(&route_a).contains(&rejected));
        assert!(state.quarantined(&route_a).is_empty());
    }

    #[test]
    fn route_state_evicts_the_oldest_route_and_reads_refresh_recency() {
        let mut state = ProviderImageState::default();
        let routes: Vec<_> = (0..PROVIDER_IMAGE_ROUTE_MAX_ENTRIES)
            .map(|index| ProviderImageState::route("compatible.primary", &format!("model-{index}")))
            .collect();
        for route in &routes {
            state.record_success(route.clone(), &[], &[]);
        }

        state.accepted(&routes[0]);
        let newest = ProviderImageState::route("compatible.primary", "model-new");
        state.record_success(newest.clone(), &[], &[]);

        assert_eq!(state.routes.len(), PROVIDER_IMAGE_ROUTE_MAX_ENTRIES);
        assert!(state.routes.iter().any(|(route, _)| route == &routes[0]));
        assert!(!state.routes.iter().any(|(route, _)| route == &routes[1]));
        assert_eq!(state.routes.back().map(|(route, _)| route), Some(&newest));
    }

    #[test]
    fn identity_state_evicts_oldest_entries_and_duplicates_refresh_recency() {
        let route = ProviderImageState::route("compatible.primary", "model-a");
        let accepted = image_ids("accepted-", PROVIDER_IMAGE_ACCEPTED_MAX_ENTRIES);
        let quarantined = image_ids("quarantined-", PROVIDER_IMAGE_QUARANTINED_MAX_ENTRIES);
        let accepted_new = image_id("accepted-new");
        let quarantined_new = image_id("quarantined-new");
        let mut state = ProviderImageState::default();

        state.record_recovery(route.clone(), &accepted, &quarantined);
        state.record_recovery(
            route.clone(),
            &[accepted[0], accepted_new],
            &[quarantined[0], quarantined_new],
        );

        let accepted_after = state.accepted(&route);
        assert_eq!(accepted_after.len(), PROVIDER_IMAGE_ACCEPTED_MAX_ENTRIES);
        assert!(accepted_after.contains(&accepted[0]));
        assert!(!accepted_after.contains(&accepted[1]));
        assert_eq!(accepted_after.last(), Some(&accepted_new));
        let quarantined_after = state.quarantined(&route);
        assert_eq!(
            quarantined_after.len(),
            PROVIDER_IMAGE_QUARANTINED_MAX_ENTRIES
        );
        assert!(quarantined_after.contains(&quarantined[0]));
        assert!(!quarantined_after.contains(&quarantined[1]));
        assert_eq!(quarantined_after.last(), Some(&quarantined_new));
    }

    #[test]
    fn quarantine_notice_describes_images_from_the_rejected_request() {
        let singular = crate::i18n::get_english_cli_string_with_args(
            "turn-provider-images-quarantined",
            &[("count", "1"), ("count_plural", "one")],
        );
        let plural = crate::i18n::get_english_cli_string_with_args(
            "turn-provider-images-quarantined",
            &[("count", "2"), ("count_plural", "other")],
        );

        assert!(singular.contains("1 image that had not previously succeeded"));
        assert!(plural.contains("2 images that had not previously succeeded"));
        assert!(singular.contains("Send an omitted image again in a new message"));
    }

    #[test]
    fn provider_image_recovery_view_includes_newest_unaccepted_image() {
        let image = "data:image/png;base64,AAAA";
        let messages = vec![ChatMessage::user(format!("new [IMAGE:{image}]"))];
        let submitted = zeroclaw_providers::multimodal::provider_image_ids(&messages);

        let (recovery_messages, replaced) =
            prepare_provider_image_recovery_view(&messages, &submitted, &[])
                .expect("newest unaccepted image is recoverable");

        assert_eq!(replaced, submitted);
        assert!(!recovery_messages[0].content.contains("[IMAGE:"));
    }

    #[test]
    fn newest_user_resubmission_bypasses_only_its_own_suppression() {
        let image = "data:image/png;base64,AAAA";
        let messages = vec![
            ChatMessage::user(format!("old [IMAGE:{image}]")),
            ChatMessage::assistant("retry it"),
            ChatMessage::user(format!("new [IMAGE:{image}]")),
        ];
        let id = image_id("AAAA");

        let filtered = suppress_quarantined_provider_images(&messages, &[id], true);

        assert!(!filtered[0].content.contains("[IMAGE:"));
        assert!(filtered[2].content.contains("[IMAGE:"));

        let continued = suppress_quarantined_provider_images(&messages, &[id], false);
        assert!(
            continued
                .iter()
                .all(|message| !message.content.contains("[IMAGE:"))
        );
    }
}

pub struct ToolLoopImageState<'a> {
    pub cache: &'a mut zeroclaw_providers::multimodal::LocalImageCache,
    pub(crate) provider_state: &'a mut ProviderImageState,
}

async fn emit_unforwarded_native_narration(
    event_tx: Option<&tokio::sync::mpsc::Sender<TurnEvent>>,
    remainder: &str,
    protocol_suppressed: bool,
    has_native_tool_calls: bool,
) {
    if !remainder.is_empty() && !protocol_suppressed && has_native_tool_calls {
        events::emit_posthoc_turn_chunk(event_tx, remainder).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn streamed_prefix_relays_only_unforwarded_native_narration_suffix() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let remainder = unforwarded_narration("About to check the count.", "About to ");

    emit_unforwarded_native_narration(Some(&tx), remainder, false, true).await;

    assert!(matches!(
        rx.try_recv(),
        Ok(TurnEvent::Chunk { delta }) if delta == "check the count."
    ));
    assert!(
        rx.try_recv().is_err(),
        "the live prefix must not be replayed"
    );
}

/// Complete system-prompt variants for the two tool transports supported by a
/// turn. The caller owns construction; the loop only selects the variant after
/// a before-LLM hook has finalized the model that will receive the request.
#[derive(Clone)]
#[doc(hidden)]
pub struct ToolProtocolPrompts {
    text_tools_section: String,
    max_chars: usize,
    /// Caller-validated complete variants for attachment-bearing turns. This
    /// is rendered per-turn input, not a durable session or policy cache.
    /// Selecting the canonical variant avoids separator growth from repeated
    /// section removal/insertion and never truncates a required attachment.
    required_pair: Option<(String, String)>,
    /// The capped native request prompt, built from the complete native
    /// prompt. Only set when a cap applies: a history prompt that was capped
    /// for the text transport can have lost `## Safety` and later sections
    /// inside its long tool section, so removing that section cannot rebuild
    /// a complete native prompt from it.
    native_request: Option<String>,
    /// Only the isolated parent's transcript owns this suffix. A same-agent
    /// step borrows that transcript; an independent agent does not.
    goal: Option<GoalPrompt>,
}

#[derive(Clone)]
struct GoalPrompt {
    turn_id: String,
    suffix: String,
}

impl ToolProtocolPrompts {
    /// Both complete prompts must already satisfy the caller's finite budget.
    pub(crate) fn with_required_prompts(native: String, text: String) -> Self {
        let text_tools_section = tool_section_bounds(&text)
            .and_then(|bounds| text.get(bounds))
            .map(str::to_owned)
            .unwrap_or_default();
        Self {
            text_tools_section,
            max_chars: 0,
            native_request: None,
            required_pair: Some((native, text)),
            goal: None,
        }
    }

    #[cfg(feature = "test-util")]
    #[doc(hidden)]
    pub fn with_required_prompts_for_test(native: String, text: String) -> Self {
        Self::with_required_prompts(native, text)
    }

    fn required_prompt(&self, use_native_tools: bool) -> Option<&str> {
        self.required_pair.as_ref().map(|(native, text)| {
            if use_native_tools {
                native.as_str()
            } else {
                text.as_str()
            }
        })
    }

    /// Uncapped prompts for tests that exercise only the protocol swap.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn new(native: String, text: String) -> Self {
        Self::with_max_chars(native, text, 0)
    }

    /// `native` and `text` are the complete (uncapped) prompts for each
    /// transport; `max_chars` caps provider-bound requests (0 = no cap).
    #[doc(hidden)]
    pub fn with_max_chars(native: String, text: String, max_chars: usize) -> Self {
        let text_tools_section = tool_section_bounds(&text)
            .and_then(|bounds| text.get(bounds))
            .map(str::to_string)
            .unwrap_or_default();
        let native_request = (max_chars > 0).then(|| {
            let mut native = native;
            replace_tool_protocol_section(&mut native, "", true);
            crate::agent::system_prompt::finalize_system_prompt(native, max_chars)
        });
        Self {
            text_tools_section,
            max_chars,
            native_request,
            goal: None,
            required_pair: None,
        }
    }

    pub(crate) fn bind_goal(
        &mut self,
        turn_id: &str,
        input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) {
        self.goal = Some(GoalPrompt {
            turn_id: turn_id.into(),
            suffix: input.compose_goal_system_row("").content,
        });
    }
}

tokio::task_local! {
    /// `None` withholds an enclosing attachment-bearing turn's variants from
    /// a nested future that owns an independent transcript.
    static TOOL_PROTOCOL_PROMPTS: Option<Arc<ToolProtocolPrompts>>;
}

fn with_scoped_tool_protocol_prompts<R>(f: impl FnOnce(&ToolProtocolPrompts) -> R) -> Option<R> {
    TOOL_PROTOCOL_PROMPTS
        .try_with(|prompts| prompts.as_deref().map(f))
        .ok()
        .flatten()
}

tokio::task_local! {
    /// The channel primary turn moves its admitted snapshot's rendered section
    /// here. This carries that immutable payload across the tool loop and its
    /// same-transcript steps without borrowing Agent protocol variants.
    static REQUIRED_SESSION_PROMPT_SECTION: Option<Arc<str>>;
}

/// Carry an admitted primary turn's required section through its request work.
/// Runtime-owned independent transcripts withhold it alongside protocol variants.
pub async fn scope_required_session_prompt_section<F: std::future::Future>(
    section: Option<Arc<str>>,
    future: F,
) -> F::Output {
    REQUIRED_SESSION_PROMPT_SECTION
        .scope(section.filter(|section| !section.is_empty()), future)
        .await
}

fn attachment_protocol_scope_active() -> bool {
    channel_session_prompt_scope_active()
        || with_scoped_tool_protocol_prompts(|prompts| prompts.required_pair.is_some())
            .unwrap_or(false)
}

fn channel_session_prompt_scope_active() -> bool {
    REQUIRED_SESSION_PROMPT_SECTION
        .try_with(|section| section.is_some())
        .unwrap_or(false)
}

/// Scope complete prompt variants around an Agent turn. This remains transient
/// request state: durable history keeps the caller-owned canonical prompt.
#[doc(hidden)]
pub async fn scope_tool_protocol_prompts<F: std::future::Future>(
    prompts: Arc<ToolProtocolPrompts>,
    future: F,
) -> F::Output {
    TOOL_PROTOCOL_PROMPTS.scope(Some(prompts), future).await
}

/// Independent transcripts must not consume their enclosing turn's attachment
/// variants. Non-attachment scopes retain their existing behavior.
pub(crate) async fn without_attachment_protocol_prompts<F: std::future::Future>(
    future: F,
) -> F::Output {
    if attachment_protocol_scope_active() {
        without_tool_protocol_prompts(future).await
    } else {
        future.await
    }
}

// As with the v1 tool-hook exclusion in call_prep, private prompt content must
// not enter modifying hooks. A projected/masked mutation policy would need a
// separate architectural decision; provider working state is never replaced.
fn modifying_llm_hooks_for_request<'a>(
    hooks: Option<&'a crate::hooks::HookRunner>,
    messages: &[ChatMessage],
    turn_id: &str,
    session_prompts_enabled: bool,
) -> Option<&'a crate::hooks::HookRunner> {
    let hooks = hooks.filter(|hooks| !hooks.is_empty())?;
    if attachment_protocol_scope_active()
        || crate::agent::prompt::provider_messages_carry_session_prompt_content(
            messages,
            session_prompts_enabled,
        )
    {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Agent)
                .with_attrs(serde_json::json!({
                    "hook_phase": "before_llm_call",
                    "reason": "session_prompt_content",
                    "trace_id": turn_id,
                })),
            "Skipping modifying LLM hooks for private session-prompt content"
        );
        None
    } else {
        Some(hooks)
    }
}

/// Hide the enclosing turn's prompt variants from `future`. Task-locals follow
/// awaits, so a child loop (a delegate, a subagent) would otherwise swap the
/// parent's prompt, or its tool section, into its own requests.
pub(crate) async fn without_tool_protocol_prompts<F: std::future::Future>(future: F) -> F::Output {
    REQUIRED_SESSION_PROMPT_SECTION
        .scope(None, TOOL_PROTOCOL_PROMPTS.scope(None, future))
        .await
}

/// A live step changes turn IDs even when it borrows the parent history.
/// Carry the guard with that history, not with every task-local descendant.
async fn scope_step_protocol<F: std::future::Future>(
    shared_turn: Option<&str>,
    future: F,
) -> F::Output {
    let Some(id) = shared_turn else {
        return without_tool_protocol_prompts(future).await;
    };
    if !with_scoped_tool_protocol_prompts(|p| p.goal.is_some()).unwrap_or(false) {
        return future.await;
    }
    let context = with_scoped_tool_protocol_prompts(|prompts| {
        let mut scoped = prompts.clone();
        if let Some(goal) = &mut scoped.goal {
            id.clone_into(&mut goal.turn_id);
        }
        Arc::new(scoped)
    });
    TOOL_PROTOCOL_PROMPTS.scope(context, future).await
}

/// Temporarily keep the controller's data out of host protocol rewrites.
/// The provider copy can differ from history after media sanitization, and a
/// hook can append instructions outside the host's character budget.
struct GoalPromptTails {
    history: String,
    request: String,
    hook: String,
    max_chars: usize,
}

impl GoalPromptTails {
    fn take(
        turn_id: &str,
        history: &mut [ChatMessage],
        prepared: &[ChatMessage],
        request: &mut [ChatMessage],
    ) -> Result<Option<Self>> {
        with_scoped_tool_protocol_prompts(|prompts| {
            let Some(goal) = prompts.goal.as_ref().filter(|goal| goal.turn_id == turn_id) else {
                return Ok(None);
            };
            let tails = Self::split(goal, prompts.max_chars, history, prepared, request);
            // Without a cap a hook can replace the system row as usual.
            // Never guess a replacement row's boundaries to enforce a cap.
            if tails.is_none() && prompts.max_chars > 0 {
                anyhow::bail!(crate::i18n::get_required_cli_string(
                    "turn-context-hook-mutation-unsafe-error",
                ));
            }
            Ok(tails)
        })
        .unwrap_or(Ok(None))
    }

    fn split(
        goal: &GoalPrompt,
        max_chars: usize,
        history: &mut [ChatMessage],
        prepared: &[ChatMessage],
        request: &mut [ChatMessage],
    ) -> Option<Self> {
        let canonical = history.first_mut().filter(|row| row.is_system())?;
        let original = prepared.first().filter(|row| row.is_system())?;
        let outgoing = request.first_mut().filter(|row| row.is_system())?;
        let base = canonical.content.strip_suffix(&goal.suffix)?;
        let prepared_base = original
            .content
            .strip_suffix(&goal.suffix)
            .or_else(|| original.content.starts_with(base).then_some(base))?;
        let tail = original.content.strip_prefix(prepared_base)?;
        let base_len = base.len();
        let hook = if outgoing.content.starts_with(&original.content) {
            outgoing.content.split_off(original.content.len())
        } else if outgoing.content.ends_with(tail) {
            // A hook changed host text while preserving the prepared Goal.
            String::new()
        } else {
            return None;
        };
        Some(Self {
            history: canonical.content.split_off(base_len),
            request: outgoing
                .content
                .split_off(outgoing.content.len() - tail.len()),
            hook,
            max_chars,
        })
    }

    fn restore(
        self,
        history: &mut [ChatMessage],
        request: &mut [ChatMessage],
        clean_root: bool,
    ) -> Result<()> {
        // All intervening rewrites preserve the two leading system rows.
        history[0].content.push_str(&self.history);
        let system = &mut request[0].content;
        system.push_str(&self.request);
        // An objective must never displace the host's policy or be truncated.
        if self.max_chars > 0 && system.chars().count() > self.max_chars {
            let error = anyhow::Error::msg(crate::i18n::get_required_cli_string(
                "turn-goal-system-prompt-exceeded-error",
            ));
            return Err(if clean_root {
                zeroclaw_goal::control::GoalLocalStop::new(
                    zeroclaw_goal::control::GoalLocalStopKind::ContextWindow,
                    error,
                )
                .into()
            } else {
                error
            });
        }
        system.push_str(&self.hook);
        Ok(())
    }
}

fn refresh_scoped_tool_protocol_prompt(
    history: &mut [ChatMessage],
    request_messages: &mut [ChatMessage],
    use_native_tools: bool,
) {
    if channel_session_prompt_scope_active() {
        // Channels own their assembled history prompt, not an Agent's native/
        // text pair. Rebuild from that owner on both initial and trimmed paths
        // so re-projecting a request cannot accumulate protocol separators.
        if let Some(canonical) = history.iter().find(|message| message.role == "system")
            && let Some(system) = request_messages
                .iter_mut()
                .find(|message| message.role == "system")
        {
            system.content.clone_from(&canonical.content);
            refresh_prompt_anchor(std::slice::from_mut(system), use_native_tools);
        }
        return;
    }
    let _ = with_scoped_tool_protocol_prompts(|prompts| {
        // History keeps the swapped prompt without re-capping it; only the
        // provider-bound copy is capped. A capped native request is rebuilt
        // from the complete native prompt, never from a capped text history.
        let mut history_prompts = None;
        if let Some(system) = history.iter_mut().find(|message| message.role == "system") {
            let before = system.content.clone();
            if let Some(required) = prompts.required_prompt(use_native_tools) {
                system.content = required.to_owned();
                refresh_prompt_anchor(std::slice::from_mut(system), use_native_tools);
            } else {
                replace_tool_protocol_section(
                    &mut system.content,
                    &prompts.text_tools_section,
                    use_native_tools,
                );
            }
            history_prompts = Some((before, system.content.clone()));
        }
        if let Some(system) = request_messages
            .iter_mut()
            .find(|message| message.role == "system")
        {
            if let Some(required) = prompts.required_prompt(use_native_tools) {
                // Private turns exclude modifying hooks. Restore their complete
                // canonical request before scoped tool projection, rather than
                // matching a previously projected protocol as a hook suffix.
                // The generic matcher below may span or grow the private tail.
                system.content = required.to_owned();
                refresh_prompt_anchor(std::slice::from_mut(system), use_native_tools);
                return;
            }
            // A `before_llm_call` hook may append to the request's system
            // prompt. Cap only the swapped base and re-append that suffix, so
            // hook text reaches the model as it does on the CLI path. The
            // request may already be finalized (the post-trim rebuild).
            let rebuilt = history_prompts.and_then(|(before, swapped)| {
                let canonical = use_native_tools
                    .then_some(prompts.native_request.as_deref())
                    .flatten();
                let base = match canonical {
                    Some(canonical) => {
                        let mut selected = [ChatMessage::system(canonical.to_owned())];
                        refresh_prompt_anchor(&mut selected, use_native_tools);
                        let [selected] = selected;
                        selected.content
                    }
                    _ => swapped,
                };
                let capped =
                    crate::agent::system_prompt::finalize_system_prompt(base, prompts.max_chars);
                let suffix = system
                    .content
                    .strip_prefix(before.as_str())
                    .or_else(|| system.content.strip_prefix(capped.as_str()))?
                    .to_string();
                Some(capped + &suffix)
            });
            if let Some(rebuilt) = rebuilt {
                system.content = rebuilt;
            } else {
                replace_tool_protocol_section(
                    &mut system.content,
                    &prompts.text_tools_section,
                    use_native_tools,
                );
                system.content = crate::agent::system_prompt::finalize_system_prompt(
                    std::mem::take(&mut system.content),
                    prompts.max_chars,
                );
            }
        }
    });
}

/// Channel text protocols can have a startup-built catalog. Update only an
/// existing native description on the request copy, never the cached prompt,
/// the history, or the set of tools advertised by the owner.
fn refresh_goal_question_description(
    messages: &mut [ChatMessage],
    specs: &[crate::tools::ToolSpec],
) {
    if !root_goal_turn() {
        return;
    }
    let Some(spec) = specs.iter().find(|spec| spec.name == "ask_user") else {
        return;
    };
    let ordinary = crate::tools::AskUserTool::description_for_goal(false);
    if spec.description == ordinary
        || spec.description != crate::tools::AskUserTool::description_for_goal(true)
    {
        return;
    }
    // build_tool_instructions also runs without an outer "## Tools" section.
    let protocol = crate::agent::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS;
    let line = format!("\n**ask_user**: {ordinary}\nParameters: `");
    if let Some(system) = messages.iter_mut().find(|msg| msg.role == "system")
        && let Some((prefix, tools)) = system.content.split_once(protocol)
        && tools.starts_with("### Available Tools\n")
        && let Some(offset) = tools
            .split("\n## ")
            .next()
            .and_then(|list| list.find(&line))
    {
        let start = prefix.len() + protocol.len() + offset + "\n**ask_user**: ".len();
        system
            .content
            .replace_range(start..start + ordinary.len(), &spec.description);
    }
}

fn tool_section_bounds(prompt: &str) -> Option<std::ops::Range<usize>> {
    let start = prompt.find("## Tools\n")?;
    let (_, following) = prompt.split_at_checked(start)?;
    // A capped prompt may have lost `## Safety`; never let the section run
    // into the trailing timestamp orientation that the cap preserves.
    let end = following
        .find("\n\n## Safety")
        .or_else(|| following.find(crate::agent::prompt::TIMESTAMP_ORIENTATION))
        .map_or(prompt.len(), |offset| start + offset);
    Some(start..end)
}

fn single_tool_round_error() -> anyhow::Error {
    anyhow::Error::new(stream_consume::SingleToolRoundViolation::default())
}

fn check_required_request_prompt_budget(messages: &[ChatMessage], max_chars: usize) -> Result<()> {
    if !attachment_protocol_scope_active() {
        return Ok(());
    }
    let system = messages
        .iter()
        .find(|message| message.role == "system")
        .ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(serde_json::json!({"error_key": "session_prompt_context_missing"})),
                "Required session prompts have no provider system message"
            );
            anyhow::Error::msg(crate::i18n::get_required_cli_string(
                "session-prompt-system-message-missing",
            ))
        })?;
    let section_intact = REQUIRED_SESSION_PROMPT_SECTION
        .try_with(|section| {
            section
                .as_deref()
                .is_none_or(|section| system.content.ends_with(section))
        })
        .unwrap_or(true);
    if !section_intact {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(serde_json::json!({"error_key": "session_prompt_context_changed"})),
            "Required session prompts are missing or changed in the provider request"
        );
        anyhow::bail!(crate::i18n::get_required_cli_string(
            "session-prompt-request-context-changed"
        ));
    }
    crate::agent::prompt::check_required_session_prompt_budget(
        system.content.chars().count(),
        max_chars,
    )?;
    Ok(())
}

/// Only adjust the runtime's tool protocol and transient request prompt.
fn apply_single_tool_round_prompt(messages: &mut Vec<ChatMessage>) -> bool {
    let instruction = crate::i18n::get_required_cli_string("turn-single-tool-rounds-prompt");
    if let Some(system) = messages.iter_mut().find(|message| message.role == "system") {
        // Keep attachments opaque and last: export redaction removes this suffix,
        // not the host's tool-round instruction or other diagnostic context.
        let private_section = format!(
            "\n\n{}",
            zeroclaw_infra::session_prompts::SESSION_PROMPTS_SECTION_PREFIX
        );
        let attachments = system
            .content
            .find(&private_section)
            .map(|start| system.content.split_off(start));
        system.content = system.content.replace(
            crate::agent::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS,
            &instruction,
        );
        if !system.content.ends_with(&instruction) {
            system.content.push_str("\n\n");
            system.content.push_str(&instruction);
        }
        if let Some(attachments) = attachments {
            system.content.push_str(&attachments);
        }
        false
    } else {
        messages.insert(0, ChatMessage::system(instruction));
        true
    }
}

fn replace_tool_protocol_section(
    prompt: &mut String,
    text_tools_section: &str,
    use_native_tools: bool,
) {
    if let Some(bounds) = tool_section_bounds(prompt) {
        if use_native_tools {
            prompt.replace_range(bounds, "");
        } else {
            prompt.replace_range(bounds, text_tools_section);
        }
        return;
    }

    if !use_native_tools && !text_tools_section.is_empty() {
        let insertion = prompt.find("## Safety").unwrap_or(prompt.len());
        prompt.insert_str(insertion, &format!("{text_tools_section}\n\n"));
    }
}

fn apply_builtin_prompt_scope(
    messages: &mut [ChatMessage],
    tools_registry: &[Box<dyn crate::tools::Tool>],
    effective_names: &HashSet<String>,
    deferred_section: &str,
    use_native_tools: bool,
    strict_tool_parsing: bool,
    max_system_prompt_chars: usize,
    mut canonical_prompt: Option<&str>,
) -> Result<()> {
    let private_section = attachment_protocol_scope_active().then(|| {
        format!(
            "\n\n{}",
            zeroclaw_infra::session_prompts::SESSION_PROMPTS_SECTION_PREFIX
        )
    });
    let names: HashSet<&str> = effective_names.iter().map(String::as_str).collect();
    let instructions =
        if use_native_tools || strict_tool_parsing || effective_names.contains("tool_search") {
            String::new()
        } else {
            crate::agent::loop_::build_tool_instructions_for_names(tools_registry, &names)
        };
    for message in messages
        .iter_mut()
        .filter(|message| message.role == "system")
    {
        let attachment_start = private_section
            .as_deref()
            .and_then(|section| message.content.find(section));
        // Rebuild only host text. Retain the request on admission failure; the
        // provider must never receive a partial approved attachment section.
        let mut content = if attachment_start.is_some() {
            message.content.clone()
        } else {
            std::mem::take(&mut message.content)
        };
        let attachments = attachment_start.map(|start| content.split_off(start));
        // Hooks may append instructions outside the assembly cap. Preserve an
        // exact suffix, using the cap applied by scoped refresh to identify its base.
        let hook_suffix = if instructions.is_empty() {
            None
        } else {
            canonical_prompt
                .take()
                .and_then(|canonical| {
                    content
                        .strip_prefix(canonical)
                        .map(str::to_owned)
                        .or_else(|| {
                            let refresh_cap =
                                with_scoped_tool_protocol_prompts(|prompts| prompts.max_chars)
                                    .unwrap_or(max_system_prompt_chars);
                            let capped = crate::agent::system_prompt::finalize_system_prompt(
                                canonical.to_owned(),
                                refresh_cap,
                            );
                            content.strip_prefix(&capped).map(str::to_owned)
                        })
                })
                .filter(|suffix| !suffix.is_empty())
        };
        if let Some(suffix) = hook_suffix.as_ref() {
            content.truncate(content.len() - suffix.len());
        }
        // A same-agent step shares history, but its discovery route is narrower.
        // Reconcile only the request clone, preserving unrelated prompt sections.
        let mut catalogue_inserted = false;
        for heading in [
            "## Deferred Built-in Tools\n",
            "## Tools\n",
            "## Tool Use Protocol\n",
        ] {
            if heading != "## Deferred Built-in Tools\n"
                && (use_native_tools
                    || strict_tool_parsing
                    || effective_names.contains("tool_search"))
            {
                continue;
            }
            let mut cursor = 0;
            while let Some(offset) = content.get(cursor..).and_then(|rest| rest.find(heading)) {
                let start = cursor + offset;
                let body = start + heading.len();
                let Some(after_heading) = content.get(body..) else {
                    break;
                };
                let section = after_heading
                    .split_once("\n## ")
                    .map_or(after_heading, |(section, _)| section);
                let section = section
                    .split_once(crate::agent::prompt::TIMESTAMP_ORIENTATION)
                    .map_or(section, |(section, _)| section);
                let section_end = body + section.len();
                let (end, complete) = if heading == "## Deferred Built-in Tools\n" {
                    let close = "</available-deferred-builtin-tools>";
                    section
                        .split_once(close)
                        .map_or((section_end, false), |(listed, _)| {
                            (body + listed.len() + close.len(), true)
                        })
                } else {
                    (section_end, true)
                };
                let catalogue = deferred_section.trim_end_matches('\n');
                // Keep assembly's omission/budget decisions; projection may only shrink.
                let replacement = if heading == "## Deferred Built-in Tools\n"
                    && complete
                    && !catalogue_inserted
                    && content
                        .get(start..end)
                        .is_some_and(|current| catalogue.chars().count() <= current.chars().count())
                {
                    catalogue_inserted = true;
                    catalogue
                } else {
                    ""
                };
                content.replace_range(start..end, replacement);
                cursor = start + replacement.len();
            }
        }
        if !instructions.is_empty() {
            // Keep orientation at the tail so finalization cannot retain it twice.
            let insertion = content
                .find(crate::agent::prompt::TIMESTAMP_ORIENTATION)
                .unwrap_or(content.len());
            content.insert_str(insertion, &format!("\n{instructions}"));
            if attachments.is_none() {
                content = crate::agent::system_prompt::finalize_system_prompt(
                    content,
                    max_system_prompt_chars,
                );
            }
            if let Some(suffix) = hook_suffix {
                content.push_str(&suffix);
            }
        }
        if let Some(attachments) = attachments {
            // A same-agent SOP step can replace deferred discovery with a larger
            // tool protocol. Reapply mandatory host-plus-attachment admission
            // after that projection instead of silently capping either part.
            // The detached section starts with the two ASCII newlines that
            // append_required_session_prompt_attachments adds back verbatim.
            let Some(attachments) = attachments.strip_prefix("\n\n") else {
                anyhow::bail!(crate::i18n::get_required_cli_string(
                    "session-prompt-request-context-changed"
                ));
            };
            crate::agent::prompt::append_required_session_prompt_attachments(
                &mut content,
                attachments,
                max_system_prompt_chars,
            )?;
        }
        message.content = content;
    }
    Ok(())
}

pub struct ToolLoop<'a> {
    /// The resolved per-agent execution context: model binding, gated tool
    /// registry, approval, observability, and resolved runtime knobs. Stable
    /// for every turn to this agent; built once and reused. See
    /// [`ResolvedAgentExecution`]. Everything below is per-message turn state.
    pub exec: ResolvedAgentExecution<'a>,
    pub history: &'a mut Vec<ChatMessage>,
    /// The history owner's authoritative record that `history` carries the
    /// synthetic trim breadcrumb after its leading system messages. Provenance
    /// is tracked beside the buffer — never inferred from localized message
    /// text — so a genuine user turn equal to the breadcrumb string keeps its
    /// turn-boundary role and a persisted crumb stays classified across
    /// locale changes for the runtime's lifetime. Trim paths write back any
    /// crumb they insert through this reference.
    pub history_has_trim_breadcrumb: &'a mut bool,
    /// Out-param the loop writes through when it injects a recalled-memory
    /// preamble onto the last user message for this turn's provider request
    /// only: the exact rendered block. Write-back strips that block solely
    /// from the injected message's position in the mutated history buffer —
    /// pre-injection canonical clones are replayed with no strip target, so
    /// a genuine user text starting with the same block survives
    /// byte-for-byte. The exact string (this turn's literal rendered
    /// content, never a generic marker pattern) is what confirms the
    /// recorded position still holds the injected message, following the
    /// same recorded-not-inferred principle as
    /// `history_has_trim_breadcrumb`.
    pub injected_memory_preamble: &'a mut Option<MemoryPreamble>,
    pub channel_name: &'a str,
    pub channel_reply_target: Option<&'a str>,
    pub cancellation_token: Option<CancellationToken>,
    pub on_delta: Option<tokio::sync::mpsc::Sender<DraftEvent>>,
    pub shared_budget: Option<ExecutionTreeBudget>,
    pub channel: Option<&'a dyn Channel>,
    pub collected_receipts: Option<&'a std::sync::Mutex<Vec<String>>>,
    pub event_tx: Option<tokio::sync::mpsc::Sender<TurnEvent>>,
    pub steering: Option<&'a mut tokio::sync::mpsc::Receiver<SteeringInput>>,
    pub new_messages_out: Option<&'a mut Vec<ChatMessage>>,
    pub image_cache: Option<ToolLoopImageState<'a>>,
    pub ingress: IngressContext,
    /// The per-turn memory half for unified memory-context injection: the
    /// handle, raw recall query, session scopes, and spawn-site suppression.
    /// `None` for nested sub-turn sites and paths without a memory backend;
    /// the injection decision itself is keyed on `ingress.origin`.
    pub memory: Option<crate::agent::memory_inject::TurnMemory<'a>>,
    /// Observer metadata: agent alias and turn id, stamped onto every
    /// turn-level observer event so OTel spans correlate across the loop.
    /// This is the EFFECTIVE agent — the one whose policy/tools/provider this
    /// loop actually runs with. A nested cross-agent SOP step runs its
    /// sub-loop with the step agent here, never the delegating parent's.
    pub agent_alias: Option<&'a str>,
    /// The delegating agent's alias when this loop is a nested cross-agent
    /// execution (a live SOP step naming a different agent). Stamped next to
    /// `agent_alias` on observer records so security/audit consumers see both
    /// the acting authority and its parent. `None` for ordinary turns.
    pub parent_agent_alias: Option<&'a str>,
    pub turn_id: &'a str,
    /// Optional sink the caller reads after the loop to learn the route that
    /// actually served the final LLM call (provider/model + resolved limits).
    /// Written every dispatching iteration, so a per-call vision switch is
    /// captured even when the provider returns no usage. `None` on paths that
    /// do not publish a terminal snapshot (tests, nested sub-turns).
    pub served_route_sink: Option<ServedRouteSink>,
    /// Handle the live SOP driver uses to re-assemble a nested step's execution
    /// context when the step delegates to a different agent (see
    /// [`SopStepReassembly`]). `None` on every path that cannot reach `Config`
    /// or that never drives nested SOP steps; when `None`, a cross-agent step
    /// FAILS CLOSED (the step errors rather than running with the parent
    /// agent's broader context).
    pub sop_reassembly: Option<SopStepReassembly<'a>>,
    /// The capabilities and principal this turn was built from, when an entry
    /// point supplied them. The loop resolves provider changes it makes on its
    /// own, such as the vision route for an image, through this binding's
    /// provider source. Independent of `sop_reassembly`: a loop can carry a
    /// binding without being allowed to reassemble SOP steps.
    pub capability_binding: Option<&'a crate::composition::BoundCapabilities>,
}

/// Which tool rows the next request leaves out: those of turns older than
/// the newest `keep_prior_turns + 1` (`keep_tool_context_turns`). Every path
/// that estimates or builds a request from the working history applies it, so
/// it counts and sends what the ordinary request build does.
#[derive(Clone, Copy)]
pub(crate) struct ToolContextRetention<'a> {
    pub(crate) keep_prior_turns: usize,
    pub(crate) known_tools: &'a std::collections::HashSet<String>,
}

#[cfg(test)]
impl ToolContextRetention<'static> {
    /// Keep every turn's tool rows, so a projection counts the working history
    /// as it did before the collapse existed.
    pub(crate) fn keep_all() -> Self {
        static NO_TOOLS: std::sync::LazyLock<std::collections::HashSet<String>> =
            std::sync::LazyLock::new(std::collections::HashSet::new);
        Self {
            keep_prior_turns: usize::MAX,
            known_tools: &NO_TOOLS,
        }
    }
}

impl ToolContextRetention<'_> {
    /// `history` as the next request sends it.
    pub(crate) fn request_view(
        &self,
        history: &[ChatMessage],
        crumb_present: bool,
    ) -> crate::agent::history_trim::CollapsedToolContext {
        crate::agent::history_trim::collapse_tool_context_older_than(
            history,
            self.keep_prior_turns,
            crumb_present,
            self.known_tools,
        )
    }
}

/// Project the token population of the NEXT provider request that would be
/// built from `history`: prepare the messages through the multimodal boundary,
/// add the next iteration's native tool-schema population, and scale by the
/// measured-request calibration ratio. This projection never executes
/// `before_llm_call` hooks: a modifying hook is not a pure estimator, so
/// running it here would observe a stateful or one-shot handler twice for one
/// dispatched request (the real iteration runs it once before dispatching).
/// The transient per-request growth such a hook adds is accounted by the
/// caller through a measured reserve instead of a second execution.
#[allow(clippy::too_many_arguments)]
async fn projected_provider_facing_tokens<'policy>(
    history: &[ChatMessage],
    multimodal_config: impl Into<ImagePreparationPolicy<'policy>> + Copy,
    degrade_strip_images: bool,
    image_cache: Option<&mut zeroclaw_providers::multimodal::LocalImageCache>,
    tool_schema_tokens: usize,
    ratio: f64,
) -> usize {
    let prepared = match prepare_messages_for_iteration(
        history,
        multimodal_config,
        degrade_strip_images,
        image_cache,
    )
    .await
    {
        Ok(prepared) => prepared.messages,
        // Preparation failure (e.g. a system-only history): fall back to the
        // raw history so enforcement still runs.
        Err(_) => history.to_vec(),
    };
    ((crate::agent::history::estimate_history_tokens(&prepared) + tool_schema_tokens) as f64
        * ratio)
        .round() as usize
}

#[derive(Debug)]
pub(crate) struct ReportedRequestUsage {
    provider_name: String,
    model: String,
    reported_tokens: usize,
    estimated_tokens: usize,
}

#[derive(Default)]
pub(crate) struct DispatchTokenCounter {
    calibration_ratio: Option<f64>,
}

impl DispatchTokenCounter {
    fn for_route(usage: Option<ReportedRequestUsage>, provider: &str, model: &str) -> Self {
        let calibration_ratio = usage.and_then(|usage| {
            if usage.provider_name != provider
                || usage.model != model
                || usage.estimated_tokens == 0
            {
                return None;
            }
            let ratio = usage.reported_tokens as f64 / usage.estimated_tokens as f64;
            (ratio > 1.0).then_some(ratio)
        });
        Self { calibration_ratio }
    }

    fn count(&self, estimated: usize) -> u64 {
        (estimated as f64 * self.calibration_ratio.unwrap_or(1.0)).round() as u64
    }

    fn source(&self) -> zeroclaw_api::agent::TokenCountSource {
        if self.calibration_ratio.is_some() {
            zeroclaw_api::agent::TokenCountSource::Calibrated
        } else {
            zeroclaw_api::agent::TokenCountSource::Estimated
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreDispatchOutcome {
    Fit,
    Trimmed,
    Floor,
}

fn dispatch_trim_budget(limits: zeroclaw_config::schema::ResolvedContextLimits) -> usize {
    if limits.context_token_budget == 0 {
        limits.model_context_window
    } else {
        limits.context_token_budget.min(limits.model_context_window)
    }
}

/// The uncalibrated estimate of a request and its shares, carried into the
/// overflow error so the operator can see what filled the window:
/// `(raw_estimated_tokens, system_tokens, tool_schema_tokens)`. All three are
/// in raw-estimate units; calibration is applied only to the total.
type RequestShares = (usize, usize, usize);

fn context_window_exceeded_error(
    (provider_name, model): (&str, &str),
    limits: zeroclaw_config::schema::ResolvedContextLimits,
    tokens: u64,
    token_source: zeroclaw_api::agent::TokenCountSource,
    (raw_estimated_tokens, system_tokens, tool_schema_tokens): RequestShares,
) -> anyhow::Error {
    let span = ::zeroclaw_log::info_span!(
        target: "zeroclaw_log_internal_scope",
        "zeroclaw_scope",
        model = %model,
        model_provider = %provider_name,
    );
    let _guard = span.entered();
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "error_key": "context_window_exceeded",
                "estimated_tokens": tokens,
                "token_count_source": token_source,
                "model_context_window": limits.model_context_window,
                "model_context_window_source": format!("{:?}", limits.model_context_window_source),
                "context_token_budget": limits.context_token_budget,
                "raw_estimated_tokens": raw_estimated_tokens,
                "system_tokens": system_tokens,
                "tool_schema_tokens": tool_schema_tokens,
            })),
        "Provider-facing request exceeds the active model context window"
    );
    ContextWindowExceeded {
        estimated_tokens: usize::try_from(tokens).unwrap_or(usize::MAX),
        model_context_window: limits.model_context_window,
        raw_estimated_tokens,
        system_tokens,
        tool_schema_tokens,
        window_is_compatibility_fallback: limits.model_context_window_source
            == zeroclaw_config::schema::ModelContextWindowSource::CompatibilityFallback,
    }
    .into()
}

/// Refuse a request whose non-droppable floor — the system messages plus the
/// native tool definitions serialized into the same provider request —
/// already meets or exceeds the operator's context budget. The warning event
/// keeps its historical `context_floor_exceeds_budget` key — dashboards and
/// the incident trace match on it — but the turn now fails closed instead of
/// dispatching.
fn context_floor_budget_exceeded_error(
    (provider_name, model): (&str, &str),
    system_floor: usize,
    budget: usize,
) -> anyhow::Error {
    let span = ::zeroclaw_log::info_span!(
        target: "zeroclaw_log_internal_scope",
        "zeroclaw_scope",
        model = %model,
        model_provider = %provider_name,
    );
    let _guard = span.entered();
    let error = SystemPromptFloorExceedsBudget {
        system_floor_tokens: system_floor,
        context_token_budget: budget,
    };
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "system_floor": system_floor,
                "budget": budget,
                "error_key": "context_floor_exceeds_budget",
            })),
        error.remediation()
    );
    error.into()
}

struct PreDispatchTrimResult {
    outcome: PreDispatchOutcome,
    dropped_messages: usize,
    kept_turns: usize,
}

fn record_tool_context_collapse(
    collapsed: &crate::agent::history_trim::CollapsedToolContext,
    keep_prior_turns: usize,
    turn_id: &str,
) {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_attrs(::serde_json::json!({
                "dropped_messages": collapsed.dropped_messages,
                "collapsed_turns": collapsed.collapsed_turns,
                "keep_tool_context_turns": keep_prior_turns,
                "turn_id": turn_id,
            })),
        format!(
            "Tool context collapsed for this request: {} older turn(s) sent without {} tool row(s); the newest {} turn(s) sent whole",
            collapsed.collapsed_turns,
            collapsed.dropped_messages,
            keep_prior_turns.saturating_add(1)
        )
    );
}

/// Model-facing feedback for a withheld reply. The rejected text never enters
/// history, so this is the only place the model learns what happened. When the
/// payload named known tools it says which ones and that none of them ran, so a
/// refusal cannot be mistaken for a completed action; otherwise it keeps the
/// generic parse wording. Models without native tool calling do issue calls as
/// text, so the wording names the format, never text as such, as the reason.
fn tool_call_rejection_feedback(tools: &[String]) -> String {
    if tools.is_empty() {
        return format!(
            "{}\n\
             Your previous response looked like an internal tool-call protocol payload, \
             but ZeroClaw could not parse it into a valid tool call, so nothing was \
             executed. Use the supported tool-call schema, or answer in natural language \
             if no tool is needed.",
            crate::agent::history_trim::TOOL_CALL_PARSE_ERROR_PREFIX
        );
    }
    let names = tools
        .iter()
        .map(|tool| format!("`{tool}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{}\n\
         Your previous response was withheld: it contained a call to {names} that was not \
         in the supported tool-call format, so {names} did not run and nothing it would \
         have produced exists. If you need the tool, issue the call again in the supported \
         tool-call format with no surrounding prose; otherwise answer in natural language. \
         Do not tell the user the action was done.",
        crate::agent::history_trim::TOOL_CALL_NOT_EXECUTED_PREFIX
    )
}

fn record_reported_budget_trim(
    reported_input_tokens: usize,
    projected_input_tokens: u64,
    context_token_budget: usize,
    dropped_messages: usize,
    kept_turns: usize,
) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_attrs(::serde_json::json!({
                "reported_input_tokens": reported_input_tokens,
                "projected_input_tokens": projected_input_tokens,
                "context_token_budget": context_token_budget,
                "dropped_messages": dropped_messages,
                "kept_turns": kept_turns,
            })),
        "context_budget_trim: dropped history; reported usage is measured, projected usage is estimated before trimming"
    );
}

fn record_dispatch_trim(
    (provider_name, model): (&str, &str),
    trim: &PreDispatchTrimResult,
    dropped_turns: usize,
    budget: usize,
    tokens_before: u64,
    tokens_after: u64,
    token_source: zeroclaw_api::agent::TokenCountSource,
) {
    if trim.dropped_messages == 0 {
        return;
    }
    // Keep this scope synchronous so route attribution cannot leak across awaits.
    let span = ::zeroclaw_log::info_span!(
        target: "zeroclaw_log_internal_scope",
        "zeroclaw_scope",
        model = %model,
        model_provider = %provider_name,
    );
    let _guard = span.entered();
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Delete)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_attrs(::serde_json::json!({
                "dropped_messages": trim.dropped_messages,
                "dropped_turns": dropped_turns,
                "kept_turns": trim.kept_turns,
                "budget_tokens": budget,
                "tokens_before": tokens_before,
                "tokens_after": tokens_after,
                "tokens_before_source": token_source,
                "tokens_after_source": token_source,
                "tokens_reclaimed": tokens_before.saturating_sub(tokens_after),
                "budget_headroom": (budget as u64).saturating_sub(tokens_after),
            })),
        format!(
            "History trimmed: dropped {} oldest turn(s) ({} msgs), {} -> {} tok (budget {}), reclaimed {} tok",
            dropped_turns,
            trim.dropped_messages,
            tokens_before,
            tokens_after,
            budget,
            tokens_before.saturating_sub(tokens_after)
        )
    );
}

/// Drop at most one whole turn, then let the caller rebuild and recount the
/// actual prepared request. Raw-history estimates cannot decide how many
/// prepared turns fit, especially after hooks or multimodal expansion.
fn surface_oversized_dispatch_if_needed(
    injected_memory_preamble: &mut Option<MemoryPreamble>,
    history: &mut Vec<ChatMessage>,
    crumb_present: &mut bool,
    measured_population: u64,
    context_token_budget: usize,
    native_replies: Option<&mut NativeReplyTrace>,
) -> PreDispatchTrimResult {
    let before = retention_layout(history, *crumb_present);
    let outcome;
    let mut dropped_messages = 0;
    if context_token_budget == 0 || measured_population <= context_token_budget as u64 {
        outcome = PreDispatchOutcome::Fit;
    } else {
        dropped_messages =
            crate::agent::history_trim::drop_oldest_whole_turn(history, *crumb_present);
        if dropped_messages == 0 {
            outcome = PreDispatchOutcome::Floor;
        } else {
            *crumb_present =
                crate::agent::history_trim::insert_breadcrumb_deduped(history, *crumb_present);
            outcome = PreDispatchOutcome::Trimmed;
        }
    }
    remap_memory_after_trim(injected_memory_preamble, before, history, *crumb_present);
    remap_replies_after_trim(native_replies, before, history, *crumb_present);
    PreDispatchTrimResult {
        outcome,
        dropped_messages,
        kept_turns: crate::agent::history_trim::count_turns(history)
            .saturating_sub(usize::from(*crumb_present)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn enforce_reported_budget<'policy>(
    injected_memory_preamble: &mut Option<MemoryPreamble>,
    history: &mut Vec<ChatMessage>,
    reported_input_tokens: usize,
    // Estimated token count of the exact message population that produced
    // `reported_input_tokens` (the request built from `prepared_messages`,
    // before any assistant/tool-result output for this iteration was
    // appended to `history`). Using a fresher estimate of `history` here
    // would mix a later, larger transcript into the calibration ratio's
    // denominator and understate the calibrated post-trim count.
    reported_population_estimated: usize,
    // Estimated token count of the native tool definitions serialized into
    // the same provider request (constant across the trim). Providers that
    // include native schemas in `input_tokens` report a population of
    // messages plus tool schemas; both the pre-trim estimate and the
    // post-trim recount must cover the same population.
    tool_schema_tokens: usize,
    context_token_budget: usize,
    event_tx: Option<&tokio::sync::mpsc::Sender<TurnEvent>>,
    observer: &dyn crate::observability::Observer,
    agent_alias: Option<&str>,
    turn_id: &str,
    // The multimodal boundary the NEXT request will re-normalize retained
    // history through. A short `[IMAGE:...]` marker in raw history can become a
    // large base64 provider payload, so selection and the recount must describe
    // the same provider-facing population actually sent next — not the raw
    // transcript the marker-only estimate sees.
    multimodal_config: impl Into<ImagePreparationPolicy<'policy>> + Copy,
    degrade_strip_images: bool,
    mut image_cache: Option<&mut zeroclaw_providers::multimodal::LocalImageCache>,
    // The native-tool signal the NEXT iteration resolves to. The real iteration
    // applies `refresh_prompt_anchor` with this signal before preparing its
    // request, so the projection must apply the same anchor swap before it
    // estimates the retained population; otherwise the projected count can
    // differ slightly from the dispatched prompt near tight budget boundaries.
    next_use_native_tools: bool,
    // Transient per-request growth that a modifying `before_llm_call` hook adds
    // on top of the durable population, measured from the request that just
    // completed (post-hook minus pre-hook estimate). The decision below reserves
    // this growth against the budget instead of executing the hook a second time:
    // enforcement never invokes hooks, because a stateful or one-shot handler
    // must be observed exactly once per dispatched request. Hooks whose growth
    // varies between iterations are re-measured at the next dispatch seam, which
    // re-enforces against its own measured population.
    hook_reserve_tokens: usize,
    // The history owner's authoritative record that the population carries the
    // synthetic trim breadcrumb after its leading system messages. Provenance is
    // never inferred from message text: a genuine first user turn that happens
    // to equal the localized breadcrumb string must keep its turn-boundary role,
    // and a persisted crumb written under another locale must stay classified
    // as synthetic for the whole runtime lifetime. Set to true when this pass
    // inserts a fresh crumb so the owner stays authoritative.
    crumb_present: &mut bool,
    // The next request leaves out older turns' tool rows. Every projection
    // below counts that collapsed view, not the full working history.
    tool_context: ToolContextRetention<'_>,
    native_replies: Option<&mut NativeReplyTrace>,
) {
    if context_token_budget == 0 {
        return;
    }
    let pre_trim_estimated = reported_population_estimated;
    let retention_before = retention_layout(history, *crumb_present);
    let taken_had_crumb = *crumb_present;
    let taken = std::mem::take(history);
    let taken_len = taken.len();
    let taken_turns = crate::agent::history_trim::count_turns(&taken)
        .saturating_sub(usize::from(taken_had_crumb));
    let ratio = reported_input_tokens as f64 / pre_trim_estimated.max(1) as f64;
    // Project the provider-facing population of the FULL pre-trim history, so
    // `tokens_before` always describes the population actually trimmed — even
    // when the raw selection already dropped turns below the prior provider
    // report (whose count belongs to a different, earlier request). It is a
    // calibrated estimate of the durable population: prepared messages and
    // next-iteration schemas, without the transient hook growth a modifying
    // `before_llm_call` hook adds to each dispatched request. That growth is
    // reserved against the budget in the DECISION below; the accounting stays
    // anchored to the durable context that is actually persisted and trimmed.
    // Compute `tokens_before` after the next prompt-anchor swap so the event
    // reflects the prompt that will actually be dispatched next. The real
    // next iteration applies `refresh_prompt_anchor` before preparing its
    // request; projecting before the swap would misstate the next prompt size
    // when native-tool mode changes.
    let mut taken_for_before = taken.clone();
    refresh_prompt_anchor(&mut taken_for_before, next_use_native_tools);
    // The durable projection below never runs hooks; the measured transient
    // growth a modifying hook adds to each dispatched request is reserved
    // against the budget here so the decision still targets the request that
    // will actually be sent.
    let calibrated_hook_reserve = (hook_reserve_tokens as f64 * ratio).round() as usize;
    let decision_budget = context_token_budget.saturating_sub(calibrated_hook_reserve);
    let projected_pre_trim = projected_provider_facing_tokens(
        &tool_context
            .request_view(&taken_for_before, taken_had_crumb)
            .messages,
        multimodal_config,
        degrade_strip_images,
        image_cache.as_deref_mut(),
        tool_schema_tokens,
        ratio,
    )
    .await;
    // The raw selection counts every row of the working history against the
    // calibrated budget. When the next request leaves older tool rows out, that
    // count charges for rows it never sends and can drop whole turns whose
    // collapsed form fits, so the projection loop below, which counts the
    // collapsed view, is the only one to select drops.
    let collapse_hides_rows = tool_context
        .request_view(&taken, taken_had_crumb)
        .dropped_messages
        > 0;
    let mut result = if collapse_hides_rows {
        crate::agent::history_trim::TrimResult {
            history: taken,
            dropped_messages: 0,
            dropped_turns: 0,
            kept_turns: taken_turns,
            tokens_before: reported_input_tokens,
            tokens_after: reported_input_tokens,
            trimmed: false,
        }
    } else {
        crate::agent::history_trim::trim_to_reported_budget_with_crumb(
            taken,
            context_token_budget,
            reported_input_tokens,
            reported_population_estimated,
            tool_schema_tokens,
            taken_had_crumb,
        )
    };
    let mut trimmed = result.history;
    let mut trimmed_any = result.trimmed;
    // Align the projected population with the request the NEXT iteration will
    // dispatch: swap the task-framing anchor to that iteration's native-tool
    // signal before any prepare/estimate below, exactly as the real iteration
    // does before building its request.
    refresh_prompt_anchor(&mut trimmed, next_use_native_tools);
    // Re-trim against the provider-facing population. The initial raw-based
    // selection can no-op (or under-trim) when image markers make the raw
    // estimate look small: a short `[IMAGE:...]` marker in raw history becomes a
    // large base64 provider payload on the next request. Re-normalize the
    // retained set through the multimodal boundary; while the calibrated
    // prepared count still exceeds the budget, drop the oldest whole turn and
    // re-check, stopping at the newest-turn/schema floor rather than silently
    // claiming it fits.
    //
    // The projection decides the trim even when the prior provider-reported
    // count was within budget: that count belongs to the request that just
    // completed, while the current history, tool results, multimodal content,
    // and the supplied schema population belong to the NEXT request. A request
    // that fit can still be followed by a deferred tool-schema activation or a
    // large new tool/image result that pushes the next provider-facing
    // population over the budget. The raw selection no-ops in that case
    // (`trimmed` is the untouched history), so this loop performs the
    // projection-driven trim; `projected_pre_trim` above is the honest
    // `tokens_before` for every trim, replacing the prior provider count the
    // raw selection would otherwise report.
    let mut tokens_after: usize;
    // The decision seam targets the actual next request without executing any
    // hook: the durable projection is compared against the budget minus the
    // measured hook reserve, so a request-growing `before_llm_call` hook cannot
    // push the dispatched population past the budget after this decision. The
    // reserve is re-measured at every dispatch seam, so hooks whose growth
    // varies between iterations converge at the next enforcement pass.
    loop {
        tokens_after = projected_provider_facing_tokens(
            &tool_context
                .request_view(&trimmed, taken_had_crumb)
                .messages,
            multimodal_config,
            degrade_strip_images,
            image_cache.as_deref_mut(),
            tool_schema_tokens,
            ratio,
        )
        .await;
        if tokens_after <= decision_budget {
            break;
        }
        let dropped =
            crate::agent::history_trim::drop_oldest_whole_turn(&mut trimmed, taken_had_crumb);
        if dropped == 0 {
            break;
        }
        trimmed_any = true;
    }
    if trimmed_any || trimmed.len() < taken_len {
        // The trim is real: insert the model-visible breadcrumb. It is part of
        // the NEXT provider request, so recount the prepared retained
        // population with it included and, if the crumb pushes the calibrated
        // count over the decision budget, drop the oldest whole turn again
        // (stopping at the newest-turn/schema floor).
        crate::agent::history_trim::insert_breadcrumb_deduped(&mut trimmed, taken_had_crumb);
        *crumb_present = true;
        loop {
            tokens_after = projected_provider_facing_tokens(
                &tool_context.request_view(&trimmed, true).messages,
                multimodal_config,
                degrade_strip_images,
                image_cache.as_deref_mut(),
                tool_schema_tokens,
                ratio,
            )
            .await;
            if tokens_after <= decision_budget {
                break;
            }
            let dropped = crate::agent::history_trim::drop_oldest_whole_turn(&mut trimmed, true);
            if dropped == 0 {
                break;
            }
        }
        // Recompute the structural counts against the final retained set so the
        // emitted event reflects the re-trim, not just the first raw pass. The
        // retained set always carries exactly one synthetic crumb; the taken
        // population carried one only when it was itself the product of an
        // earlier trim. Deriving the count from `taken_had_crumb` keeps a
        // repeated trim from overstating newly dropped messages by one.
        result.dropped_messages = taken_len.saturating_sub(
            trimmed
                .len()
                .saturating_add(usize::from(taken_had_crumb))
                .saturating_sub(1),
        );
        result.kept_turns = crate::agent::history_trim::count_turns(&trimmed).saturating_sub(1);
        record_reported_budget_trim(
            reported_input_tokens,
            projected_pre_trim as u64,
            decision_budget,
            result.dropped_messages,
            result.kept_turns,
        );
        // The emitted `tokens_after` describes the durable retained context that
        // is persisted and re-dispatched next — a calibrated estimate of the
        // prepared retained population (breadcrumb included, schemas included),
        // WITHOUT the transient hook growth that each dispatched request adds
        // back on top. A protected newest turn may remain above the soft target;
        // only the next actual dispatch can decide whether model capacity fits.
        result.tokens_after = projected_provider_facing_tokens(
            &tool_context.request_view(&trimmed, true).messages,
            multimodal_config,
            degrade_strip_images,
            image_cache,
            tool_schema_tokens,
            ratio,
        )
        .await;
        // `tokens_before` is the projected provider-facing population of the
        // exact durable history that was trimmed (prepared, next-iteration
        // schemas), always a calibrated estimate — never the prior
        // provider-reported count of an earlier, larger request.
        let (tokens_before, tokens_before_source) = (
            projected_pre_trim,
            zeroclaw_api::agent::TokenCountSource::Calibrated,
        );
        *history = trimmed;
        remap_memory_after_trim(
            injected_memory_preamble,
            retention_before,
            history,
            *crumb_present,
        );
        remap_replies_after_trim(native_replies, retention_before, history, *crumb_present);
        if let Some(tx) = event_tx {
            let _ = tx
                .send(TurnEvent::HistoryTrimmed {
                    dropped_messages: result.dropped_messages,
                    dropped_turns: taken_turns.saturating_sub(result.kept_turns),
                    kept_turns: result.kept_turns,
                    reason: crate::i18n::get_required_cli_string("history-trim-reason-budget"),
                    token_budget: Some(context_token_budget as u64),
                    tokens_before: Some(tokens_before as u64),
                    tokens_after: Some(result.tokens_after as u64),
                    // The pre-trim count is a calibrated estimate of the durable
                    // pre-trim population (prepared messages, next schemas);
                    // the post-trim count is the same projection against the
                    // durable retained population.
                    tokens_before_source: Some(tokens_before_source),
                    tokens_after_source: Some(zeroclaw_api::agent::TokenCountSource::Calibrated),
                    unsatisfiable_floor: None,
                    retained_context: Some(retained_context_snapshot(
                        injected_memory_preamble,
                        history,
                        *crumb_present,
                    )),
                })
                .await;
        }
        observer.record_event(
            &zeroclaw_api::observability_traits::ObserverEvent::HistoryTrimmed {
                dropped_messages: result.dropped_messages,
                kept_turns: result.kept_turns,
                reason: crate::i18n::get_required_cli_string("history-trim-reason-budget"),
                channel: None,
                agent_alias: agent_alias.map(str::to_string),
                turn_id: Some(turn_id.to_string()),
                token_budget: Some(context_token_budget as u64),
                tokens_before: Some(tokens_before as u64),
                tokens_after: Some(result.tokens_after as u64),
                tokens_before_source: Some(tokens_before_source),
                tokens_after_source: Some(zeroclaw_api::agent::TokenCountSource::Calibrated),
                unsatisfiable_floor: None,
            },
        );
    } else {
        *history = trimmed;
    }
}

/// Resolve the capacity/budget pair for the route that serves a single call.
///
/// Preference order:
/// 1. `resolver` — the live authority (reads the shared `Config`), so a config
///    reload between turns and any per-call route change both resolve against
///    current values rather than a construction-time snapshot.
/// 2. `config` snapshot — legacy path for callers that carry a `Config` but no
///    resolver (kept so behavior is unchanged where no live handle exists).
/// 3. `fallback` — the route pair resolved at the turn boundary, used on
///    configless (test) paths.
fn resolve_context_limits_for_call(
    resolver: Option<&ContextLimitsResolver>,
    config: Option<&zeroclaw_config::schema::Config>,
    agent_alias: Option<&str>,
    provider_name: &str,
    model: &str,
    fallback: zeroclaw_config::schema::ResolvedContextLimits,
) -> zeroclaw_config::schema::ResolvedContextLimits {
    if let Some(resolver) = resolver {
        return resolver(provider_name, model);
    }
    config
        .zip(agent_alias)
        .map(|(config, agent_alias)| {
            config.resolved_context_limits_for_route(agent_alias, provider_name, model)
        })
        .unwrap_or(fallback)
}

/// Per-invocation turn state: owns the provider-visible transcript and
/// the canonical current-turn buffer during one `run_tool_call_loop` call.
///
/// - `history`: the provider-visible transcript.
/// - `canonical`: append-only persistence delta (messages that must be
///   replayed into durable history after the loop).
/// - `synced`: cursor — messages before this index in `canonical` have
///   already been synced into `history`.
struct TurnState<'a> {
    history: &'a mut Vec<ChatMessage>,
    canonical: Option<&'a mut Vec<ChatMessage>>,
    synced: usize,
    /// Owner-tracked provenance that `history` carries the synthetic trim
    /// breadcrumb after its leading system messages. Kept beside the buffer
    /// instead of being inferred from message text so classification never
    /// depends on the active locale or on a user turn colliding with the
    /// breadcrumb string.
    crumb_present: bool,
}

impl<'a> TurnState<'a> {
    fn new(
        history: &'a mut Vec<ChatMessage>,
        canonical: Option<&'a mut Vec<ChatMessage>>,
        crumb_present: bool,
    ) -> Self {
        Self {
            history,
            canonical,
            synced: 0,
            crumb_present,
        }
    }

    /// Clone-and-append: sync pending canonical messages into history.
    fn sync_pending(&mut self) {
        if let Some(ref canonical) = self.canonical {
            if self.synced > canonical.len() {
                self.synced = 0;
            }
            for msg in &canonical[self.synced..] {
                self.history.push(msg.clone());
            }
            self.synced = canonical.len();
        }
    }

    /// Push a message to both buffers and advance the cursor.
    fn push_dual(&mut self, msg: ChatMessage) {
        if let Some(ref mut canonical) = self.canonical {
            canonical.push(msg.clone());
        }
        self.history.push(msg);
        self.synced = self.canonical.as_ref().map_or(0, |c| c.len());
    }

    fn push_terminal_reply(
        &mut self,
        text: String,
        whole: bool,
        native_replies: Option<&mut NativeReplyTrace>,
        live_reply_occurrence: Option<String>,
    ) -> Option<String> {
        let raw = self.history.len();
        let canonical = self.canonical.as_ref().map(|messages| messages.len());
        let has_reply = !text.trim().is_empty();
        self.push_dual(ChatMessage::assistant(text));
        if has_reply && let Some(trace) = native_replies {
            return trace.record_reply_with_live_occurrence(
                raw,
                canonical,
                whole,
                live_reply_occurrence,
            );
        }
        None
    }

    /// Advance the cursor past all current canonical messages.  Call after
    /// external code modifies both buffers (e.g. `drive_live_sop_actions`).
    fn mark_all_synced(&mut self) {
        if let Some(ref canonical) = self.canonical {
            self.synced = canonical.len();
        }
    }

    /// Append assistant + tool-result messages to both buffers and advance
    /// the cursor.  Wraps `append_tool_round_to_history` + canonical sync.
    fn append_tool_round(
        &mut self,
        assistant_history_content: String,
        native_tool_calls: &[zeroclaw_providers::ToolCall],
        individual_results: &[results_collect::ToolRoundResult],
        tool_results: &str,
        use_native_tools: bool,
    ) {
        let from = self.history.len();
        crate::agent::turn::history_append::append_tool_round_to_history(
            self.history,
            assistant_history_content,
            native_tool_calls,
            individual_results,
            tool_results,
            use_native_tools,
        );
        if let Some(ref mut canonical) = self.canonical {
            canonical.extend_from_slice(&self.history[from..]);
        }
        self.synced = self.canonical.as_ref().map_or(0, |c| c.len());
    }
}

/// Emit `TurnEvent::Usage` for each usage-bearing attempt in `attempts` as a
/// rejected (`accepted: false`) event, so the gateway's `usage_by_provider`
/// breakdown includes usage-bearing attempts (accepted + rejected). Callers
/// pass the attempts settled for an iteration that will not reach an
/// accepted response: each iteration's `attempts` vec is fresh from its own
/// `call_provider`, so projecting here cannot double-emit.
async fn emit_rejected_attempt_usage(
    event_tx: Option<&tokio::sync::mpsc::Sender<TurnEvent>>,
    attempts: &[zeroclaw_providers::dispatch::AccountedAttempt],
) {
    if let Some(tx) = event_tx {
        for billable in crate::agent::cost::billable_provider_attempts(attempts) {
            let cost_usd =
                crate::agent::cost::compute_attempt_cost_usd(billable.attempt, billable.usage);
            let _ = tx
                .send(TurnEvent::Usage {
                    input_tokens: billable.usage.input_tokens,
                    cached_input_tokens: billable.usage.cached_input_tokens,
                    output_tokens: billable.usage.output_tokens,
                    cost_usd,
                    context_token_budget: None,
                    model_context_window: None,
                    provider_ref: billable.attempt.provider_ref().to_string(),
                    model: billable.attempt.model().to_string(),
                    accepted_route_model: None,
                    accepted: false,
                    // Rejected attempt telemetry never feeds the context
                    // meter, so it carries no display estimate.
                    estimated_input_tokens: None,
                })
                .await;
        }
    }
}

/// The Agent wrapper admits steering before history insertion. Admit only
/// the original user message, or skip admission on subsequent rounds.
pub(crate) enum InitialIngressSubject<'a> {
    Original(&'a str),
    AlreadyAdmitted,
}

/// `reported_usage` is the last provider-reported usage from a run that
/// yielded with `SteeringPending`, so the resumed run calibrates its first
/// dispatch exactly as the yielded run would have. Agent owns the repetition
/// guard for its API turn, including steering/model-switch reentry.
pub(crate) fn run_tool_call_loop_with_initial_ingress<'a>(
    p: ToolLoop<'a>,
    subject: InitialIngressSubject<'a>,
    reported_usage: Option<ReportedRequestUsage>,
    repetition_guard: Option<&'a std::sync::Mutex<repetition::RepetitionGuard>>,
    bridge_profile_effort: bool,
    goal_tool_batch_started: &'a std::sync::atomic::AtomicBool,
    native_replies: Option<&'a mut NativeReplyTrace>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
    Box::pin(zeroclaw_providers::multimodal::scope_ephemeral_images(
        Box::pin(zeroclaw_tools::task_ssh::scope(Box::pin(
            run_tool_call_loop_impl(
                p,
                Some(subject),
                reported_usage,
                repetition_guard,
                bridge_profile_effort,
                Some(goal_tool_batch_started),
                native_replies,
            ),
        ))),
    ))
}

pub(crate) fn run_tool_call_loop_with_guard<'a>(
    p: ToolLoop<'a>,
    repetition_guard: Option<&'a std::sync::Mutex<repetition::RepetitionGuard>>,
    goal_tool_batch_started: Option<&'a std::sync::atomic::AtomicBool>,
    native_replies: Option<&'a mut NativeReplyTrace>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
    Box::pin(zeroclaw_providers::multimodal::scope_ephemeral_images(
        Box::pin(zeroclaw_tools::task_ssh::scope(Box::pin(
            run_tool_call_loop_impl(
                p,
                None,
                None,
                repetition_guard,
                false,
                goal_tool_batch_started,
                native_replies,
            ),
        ))),
    ))
}

/// Run one tool loop with fresh recovery state.
///
/// Goal hosts that re-enter the loop during one logical turn must instead use
/// [`run_tool_call_loop_with_recovery`] with the same [`ToolLoopRecovery`], so
/// earlier tool work remains visible to the refusal checkpoint.
pub fn run_tool_call_loop(
    p: ToolLoop<'_>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + '_>> {
    Box::pin(zeroclaw_providers::multimodal::scope_ephemeral_images(
        Box::pin(zeroclaw_tools::task_ssh::scope(Box::pin(
            run_tool_call_loop_impl(p, None, None, None, false, None, None),
        ))),
    ))
}

/// Evidence created by this invocation's structured tool lifecycle, never by
/// inspecting model-authored history or by assuming absent instrumentation is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalToolPhase {
    NoTools,
    Open,
    Closed,
    Invalid,
}

#[derive(Debug)]
#[doc(hidden)]
pub struct GoalToolPhaseIntegrityError(pub &'static str);

impl std::fmt::Display for GoalToolPhaseIntegrityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Goal tool phase integrity failure: {}", self.0)
    }
}

impl std::error::Error for GoalToolPhaseIntegrityError {}

impl GoalToolPhase {
    fn clean(self) -> bool {
        matches!(self, Self::NoTools | Self::Closed)
    }

    fn open(&mut self) {
        if *self != Self::Invalid {
            *self = Self::Open;
        }
    }

    fn validate(&mut self, valid: bool, reason: &'static str) -> Result<()> {
        if !valid || *self == Self::Invalid {
            *self = Self::Invalid;
            return Err(GoalToolPhaseIntegrityError(reason).into());
        }
        Ok(())
    }

    fn close(&mut self) {
        if *self == Self::Open {
            *self = Self::Closed;
        }
    }
}

fn goal_tool_call_identity_valid(
    calls: &[zeroclaw_tool_call_parser::ParsedToolCall],
    native: &[zeroclaw_providers::ToolCall],
) -> bool {
    let mut ids = HashSet::new();
    if !calls.iter().all(|call| {
        call.tool_call_id
            .as_deref()
            .is_none_or(|id| !id.trim().is_empty() && ids.insert(id))
    }) {
        return false;
    }
    native.is_empty()
        || (native.len() == calls.len()
            && native.iter().zip(calls).all(|(native, call)| {
                !native.id.trim().is_empty()
                    && call.tool_call_id.as_deref() == Some(native.id.as_str())
            }))
}

fn goal_result_identity_valid(
    expected: &[(String, Option<String>)],
    results: &[Option<(
        String,
        Option<String>,
        crate::agent::tool_execution::ToolExecutionOutcome,
    )>],
) -> bool {
    let mut ids = HashSet::new();
    expected.iter().all(|(name, id)| {
        !name.trim().is_empty()
            && id
                .as_deref()
                .is_none_or(|id| !id.trim().is_empty() && ids.insert(id))
    }) && results.len() == expected.len()
        && results
            .iter()
            .zip(expected)
            .all(|(result, (expected_name, expected_id))| {
                result
                    .as_ref()
                    .is_some_and(|(name, id, _)| name == expected_name && id == expected_id)
            })
}

#[doc(hidden)]
pub fn goal_operation_stop(error: &anyhow::Error) -> bool {
    error.is::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
        || error.is::<GoalToolPhaseIntegrityError>()
        || error.is::<zeroclaw_api::tool::GoalChildOperationError>()
        || error.is::<zeroclaw_goal::accounting::GoalAccountingFailure>()
        || error.chain().any(|source| {
            source.is::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                || source.is::<GoalToolPhaseIntegrityError>()
                || source.is::<zeroclaw_api::tool::GoalChildOperationError>()
                || source.is::<zeroclaw_goal::accounting::GoalAccountingFailure>()
        })
}

/// Anyhow context metadata is not itself a concrete standard source. Preserve
/// the existing child transport marker and D5 accounting bridge when installing
/// the concrete refusal boundary, without replacing the original error. The
/// owned spawn cleanup path also supplies false when its required row write fails.
pub(crate) fn wrap_goal_spend_refusal(error: anyhow::Error, clean: bool) -> anyhow::Error {
    use zeroclaw_goal::accounting::{GoalAccountingFailure, GoalOrdinarySpendRefusal};
    let child = error.is::<zeroclaw_api::tool::GoalChildOperationError>();
    let accounting = error
        .downcast_ref::<GoalAccountingFailure>()
        .or_else(|| {
            error
                .chain()
                .find_map(|source| source.downcast_ref::<GoalAccountingFailure>())
        })
        .map(|failure| (failure.accounting_state(), failure.has_pending_operation()));
    let mut wrapped: anyhow::Error = GoalOrdinarySpendRefusal::new(error, clean).into();
    if let Some((state, pending)) = accounting {
        wrapped = GoalAccountingFailure::with_operation_source(state, pending, wrapped).into();
    }
    if child {
        wrapped = wrapped.context(zeroclaw_api::tool::GoalChildOperationError);
    }
    wrapped
}

fn stop_goal_batch_with_queued_actions(
    queue: &crate::ports::sop::LiveActionQueue,
    phase: Option<GoalToolPhase>,
    mut error: anyhow::Error,
) -> anyhow::Error {
    if phase.is_some_and(|phase| !phase.clean()) {
        error = error.context(GoalToolPhaseIntegrityError(
            "batch stopped before a validated paired append",
        ));
    }
    if crate::goal_accounting::GoalForegroundContext::is_participating()
        && goal_operation_stop(&error)
    {
        let pending =
            std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(queue));
        stop_goal_live_sop_actions(None, &pending, error)
    } else {
        error
    }
}

fn root_goal_turn() -> bool {
    crate::goal_accounting::GoalForegroundContext::current()
        .is_some_and(|context| context.depth() == 0)
}

fn is_direct_goal_child_cancellation(error: &anyhow::Error) -> bool {
    use zeroclaw_api::tool::{GoalChildOperationError, ToolExecutionCancelled};

    // The child transport marker may wrap cancellation, but a further cause
    // can carry a child deadline, accounting failure, or failed settlement.
    error.chain().count() == 2
        && error.is::<GoalChildOperationError>()
        && (error.root_cause().is::<ToolLoopCancelled>()
            || error.root_cause().is::<ToolExecutionCancelled>())
}

/// A foreground child stopped on the local detector after pairing its
/// completed tool round. Only the root can checkpoint and pause the Goal.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct PairedGoalChildLoopStop(#[source] zeroclaw_api::turn_stop::TurnStop);

fn direct_goal_child_loop_stop(
    error: &anyhow::Error,
) -> Option<&zeroclaw_api::turn_stop::TurnStop> {
    // A child cleanup failure, timeout, or other outer context is not proof
    // that the child stopped cleanly, even if it carries the same inner cause.
    if !error.is::<zeroclaw_api::tool::GoalChildOperationError>() {
        return None;
    }
    error
        .chain()
        .nth(1)?
        .downcast_ref::<PairedGoalChildLoopStop>()
        .map(|stop| &stop.0)
}

/// Recovery evidence owned by one logical turn, including model switches.
/// Contains only hashed completed-dispatch evidence and whether a tool batch
/// started; it never retains tool arguments.
#[derive(Default)]
pub struct ToolLoopRecovery {
    repetition: std::sync::Mutex<repetition::RepetitionGuard>,
    goal_tool_batch_started: std::sync::atomic::AtomicBool,
}

/// Run a channel turn with the same result-aware recovery used by Agent APIs.
pub fn run_tool_call_loop_with_recovery<'a>(
    p: ToolLoop<'a>,
    recovery: &'a ToolLoopRecovery,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
    run_tool_call_loop_with_guard(
        p,
        Some(&recovery.repetition),
        Some(&recovery.goal_tool_batch_started),
        None,
    )
}

/// The link provenance store to scope over a turn, or `None` when its config
/// has `web_fetch.provenance` off, so that nothing is recorded. A turn without
/// a config gets a store: its fetch tool may still enforce the rule.
/// `conversation` names the conversation for an entry point that scopes no
/// session key.
pub(crate) fn link_provenance_for_turn(
    config: Option<&zeroclaw_config::schema::Config>,
    conversation: Option<&str>,
) -> Option<Arc<zeroclaw_api::link_provenance::LinkProvenance>> {
    let off = config.is_some_and(|config| {
        config.web_fetch.provenance == zeroclaw_config::schema::WebFetchProvenanceMode::Off
    });
    (!off).then(|| zeroclaw_tools::helpers::link_provenance::store_for_turn(conversation))
}

/// Scope the conversation's link provenance store over the loop. A nested
/// loop, or one round of an Agent turn, keeps the store already scoped. Each
/// input is recorded where it is admitted: the opening message and loop-drained
/// steering in the loop below, steering between rounds in `Agent`. The loop
/// future is boxed so this wrapper does not add its full size to the caller's
/// stack.
fn run_tool_call_loop_impl<'a>(
    p: ToolLoop<'a>,
    initial_ingress: Option<InitialIngressSubject<'a>>,
    seed_reported_usage: Option<ReportedRequestUsage>,
    repetition_guard: Option<&'a std::sync::Mutex<repetition::RepetitionGuard>>,
    bridge_profile_effort: bool,
    goal_tool_batch_started: Option<&'a std::sync::atomic::AtomicBool>,
    native_replies: Option<&'a mut NativeReplyTrace>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
    // A concrete Send return breaks the live-SOP recursive opaque-future
    // inference boundary. Everything, including task-local reads, remains on
    // the original poll chain rather than running during future construction.
    Box::pin(async move {
        let participating = crate::goal_accounting::GoalForegroundContext::is_participating();
        let checked = crate::goal_accounting::GoalForegroundContext::current().is_some()
            && zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .try_with(Option::is_some)
                .unwrap_or(false);
        let mut phase = checked.then_some(GoalToolPhase::NoTools);
        let local_tool_batch_started = std::sync::atomic::AtomicBool::new(false);
        let goal_tool_batch_started = goal_tool_batch_started.unwrap_or(&local_tool_batch_started);
        let policy = p.exec.security.cloned().map(Arc::new);
        let store = link_provenance_for_turn(p.exec.config, None);
        let ingress = p.ingress.clone();
        let result = zeroclaw_api::TOOL_LOOP_INGRESS
            .scope(
                Some(ingress),
                zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE.scope(
                    store,
                    zeroclaw_providers::with_video_read_policy(
                        policy,
                        Box::pin(run_tool_call_loop_body(
                            p,
                            initial_ingress,
                            seed_reported_usage,
                            repetition_guard,
                            bridge_profile_effort,
                            &mut phase,
                            goal_tool_batch_started,
                            native_replies,
                        )),
                    ),
                ),
            )
            .await;
        finish_goal_tool_phase(
            result,
            participating,
            phase,
            goal_tool_batch_started.load(std::sync::atomic::Ordering::Relaxed),
        )
    })
}

fn finish_goal_tool_phase(
    result: Result<String>,
    participating: bool,
    phase: Option<GoalToolPhase>,
    tool_batch_started: bool,
) -> Result<String> {
    match result {
        Err(error)
            if participating
                && zeroclaw_api::turn_stop::turn_stop(&error).is_some_and(|stop| {
                    stop.code == zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
                }) =>
        {
            if error.is::<GoalToolPhaseIntegrityError>()
                || error
                    .chain()
                    .any(|cause| cause.is::<GoalToolPhaseIntegrityError>())
            {
                return Err(error);
            }
            let refusal = wrap_goal_spend_refusal(
                error,
                phase == Some(GoalToolPhase::NoTools) && !tool_batch_started,
            );
            Err(if phase.is_some_and(|phase| !phase.clean()) {
                refusal.context(GoalToolPhaseIntegrityError(
                    "operation stopped before a validated paired append",
                ))
            } else {
                refusal
            })
        }
        Ok(_) if phase.is_some_and(|phase| !phase.clean()) => Err(GoalToolPhaseIntegrityError(
            "operation returned before a validated paired append",
        )
        .into()),
        Err(error) if phase.is_some_and(|phase| !phase.clean()) => Err(error.context(
            GoalToolPhaseIntegrityError("operation stopped before a validated paired append"),
        )),
        result => result,
    }
}

#[cfg(test)]
mod goal_settlement_phase_tests {
    use super::*;
    use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, turn_stop};
    use zeroclaw_tool_call_parser::ParsedToolCall;

    fn call(id: Option<&str>) -> ParsedToolCall {
        ParsedToolCall {
            name: "test_tool".into(),
            arguments: serde_json::json!({"opaque": {"tool_calls": ["not provenance"]}}),
            tool_call_id: id.map(str::to_owned),
        }
    }

    fn result(
        id: Option<&str>,
    ) -> Option<(
        String,
        Option<String>,
        crate::agent::tool_execution::ToolExecutionOutcome,
    )> {
        Some((
            "test_tool".into(),
            id.map(str::to_owned),
            crate::agent::tool_execution::ToolExecutionOutcome {
                output: "unchanged opaque output".into(),
                attachments: Vec::new(),
                success: false,
                error_reason: None,
                terminal_error: None,
                duration: std::time::Duration::ZERO,
                receipt: None,
                output_data: None,
            },
        ))
    }

    fn refusal() -> anyhow::Error {
        TurnStop::fatal(TurnStopCode::BudgetExhausted, "ordinary spend refused").into()
    }

    #[test]
    fn successful_open_or_invalid_phase_cannot_reset_on_continue() {
        for phase in [GoalToolPhase::Open, GoalToolPhase::Invalid] {
            let error = finish_goal_tool_phase(Ok("candidate".into()), true, Some(phase), true)
                .unwrap_err();
            assert!(error.is::<GoalToolPhaseIntegrityError>());
        }
        for phase in [GoalToolPhase::NoTools, GoalToolPhase::Closed] {
            assert_eq!(
                finish_goal_tool_phase(Ok("candidate".into()), true, Some(phase), true).unwrap(),
                "candidate"
            );
        }
        assert_eq!(
            finish_goal_tool_phase(Ok("ordinary".into()), false, None, false).unwrap(),
            "ordinary"
        );
    }

    #[test]
    fn invalid_is_sticky_and_only_validated_append_can_close_open_phase() {
        let mut phase = GoalToolPhase::NoTools;
        assert!(phase.clean());
        phase.open();
        assert!(!phase.clean());
        phase.validate(true, "valid slot").unwrap();
        assert!(!phase.clean());
        phase.close();
        assert!(phase.clean());
        phase.open();
        assert!(phase.validate(false, "lost result").is_err());
        phase.close();
        phase.open();
        assert_eq!(phase, GoalToolPhase::Invalid);
        assert!(phase.validate(true, "later valid slot").is_err());
        assert!(!phase.clean());
    }

    #[test]
    fn native_identity_rejects_blank_duplicate_missing_and_reordered_ids() {
        let native = |id: &str| zeroclaw_providers::ToolCall {
            id: id.into(),
            name: "test_tool".into(),
            arguments: "{}".into(),
            extra_content: None,
        };
        let calls = [call(Some("a")), call(Some("b"))];
        assert!(goal_tool_call_identity_valid(
            &calls,
            &[native("a"), native("b")]
        ));
        assert!(!goal_tool_call_identity_valid(
            &calls,
            &[native("b"), native("a")]
        ));
        assert!(!goal_tool_call_identity_valid(&calls, &[native("a")]));
        assert!(!goal_tool_call_identity_valid(
            &[call(Some("a")), call(Some("a"))],
            &[]
        ));
        assert!(!goal_tool_call_identity_valid(&[call(Some("  "))], &[]));
        // Prompt-mode/idless adapter calls retain their existing slot mapping.
        assert!(goal_tool_call_identity_valid(
            &[call(None), call(None)],
            &[]
        ));
        assert!(goal_result_identity_valid(
            &[("test_tool".into(), None), ("test_tool".into(), None)],
            &[result(None), result(None)]
        ));
        let identities: Vec<_> = calls
            .iter()
            .map(|call| (call.name.clone(), call.tool_call_id.clone()))
            .collect();
        assert!(goal_result_identity_valid(
            &identities,
            &[result(Some("a")), result(Some("b"))]
        ));
        for results in [
            vec![result(Some("a"))],
            vec![result(Some("a")), None],
            vec![result(Some("b")), result(Some("a"))],
            vec![result(Some("a")), result(Some("a"))],
            vec![result(Some("a")), result(Some("b")), result(Some("c"))],
        ] {
            assert!(!goal_result_identity_valid(&identities, &results));
        }
        let expected = [("first".to_owned(), None), ("second".to_owned(), None)];
        let mut first = result(None);
        first.as_mut().unwrap().0 = "first".into();
        let mut second = result(None);
        second.as_mut().unwrap().0 = "second".into();
        assert!(goal_result_identity_valid(&expected, &[first, second]));
        let mut wrong = result(None);
        wrong.as_mut().unwrap().0 = "not-the-bound-tool".into();
        assert!(!goal_result_identity_valid(
            &[("test_tool".into(), None)],
            &[wrong]
        ));
        let mut first = result(None);
        first.as_mut().unwrap().0 = "first".into();
        let mut second = result(None);
        second.as_mut().unwrap().0 = "second".into();
        assert!(!goal_result_identity_valid(&expected, &[second, first]));
    }

    #[test]
    fn refusal_retains_negative_inner_proof_and_native_sources() {
        use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;
        let inner: anyhow::Error = GoalOrdinarySpendRefusal::new(refusal(), false).into();
        let outer = finish_goal_tool_phase(Err(inner), true, Some(GoalToolPhase::Closed), true)
            .unwrap_err();
        let proofs: Vec<_> = outer
            .chain()
            .filter_map(|source| source.downcast_ref::<GoalOrdinarySpendRefusal>())
            .map(GoalOrdinarySpendRefusal::clean_tool_phase)
            .collect();
        assert_eq!(proofs, vec![false, false]);
        assert_eq!(
            turn_stop(&outer).unwrap().code,
            TurnStopCode::BudgetExhausted
        );
        for (phase, tool_batch_started) in [
            (None, false),
            (Some(GoalToolPhase::Open), true),
            (Some(GoalToolPhase::Invalid), true),
            (Some(GoalToolPhase::NoTools), true),
        ] {
            let error = finish_goal_tool_phase(Err(refusal()), true, phase, tool_batch_started)
                .unwrap_err();
            assert!(
                !error
                    .downcast_ref::<GoalOrdinarySpendRefusal>()
                    .unwrap()
                    .clean_tool_phase()
            );
        }
        let ordinary = finish_goal_tool_phase(Err(refusal()), false, None, false).unwrap_err();
        assert!(!ordinary.is::<GoalOrdinarySpendRefusal>());
    }

    #[test]
    fn sop_stop_recognizes_anyhow_context_and_foreign_sources_without_text_matching() {
        let owned = anyhow::Error::msg("fixture source")
            .context(zeroclaw_api::tool::GoalChildOperationError);
        assert!(goal_operation_stop(&owned));
        let concrete: anyhow::Error =
            zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(refusal(), false).into();
        let foreign = zeroclaw_api::turn_stop::tag(
            concrete,
            TurnStop::fatal(TurnStopCode::MaxIterations, "outer"),
        );
        assert!(goal_operation_stop(&foreign));
        assert!(!goal_operation_stop(&anyhow::Error::msg(
            "Goal ordinary spend refusal"
        )));
    }

    #[test]
    fn goal_child_deadline_recovery_accepts_only_direct_cancellation() {
        use zeroclaw_api::tool::{GoalChildOperationError, ToolExecutionCancelled};

        let loop_cancelled = || anyhow::Error::new(ToolLoopCancelled);
        let tool_cancelled = anyhow::Error::new(ToolExecutionCancelled);
        assert!(!is_direct_goal_child_cancellation(&loop_cancelled()));
        for cause in [loop_cancelled(), tool_cancelled] {
            assert!(is_direct_goal_child_cancellation(
                &cause.context(GoalChildOperationError)
            ));
        }
        let deadline = TurnStop::recoverable(TurnStopCode::TurnTimeout, "child deadline");
        for cause in [
            loop_cancelled().context(deadline),
            loop_cancelled().context(GoalToolPhaseIntegrityError("unpaired child tool result")),
            loop_cancelled().context("child settlement failed"),
            anyhow::Error::msg("Tool loop cancelled"),
        ] {
            assert!(!is_direct_goal_child_cancellation(
                &cause.context(GoalChildOperationError)
            ));
        }
    }

    #[test]
    fn goal_child_loop_pause_requires_direct_paired_stop() {
        use zeroclaw_api::tool::GoalChildOperationError;

        let stop = || TurnStop::close_out(TurnStopCode::LoopDetector, "fixture loop");
        let paired = || anyhow::Error::new(PairedGoalChildLoopStop(stop()));
        let direct = paired().context(GoalChildOperationError);
        assert_eq!(direct_goal_child_loop_stop(&direct), Some(&stop()));
        for error in [
            paired(),
            anyhow::Error::new(stop()).context(GoalChildOperationError),
            paired()
                .context("child cleanup failed")
                .context(GoalChildOperationError),
            direct.context("parent settlement failed"),
        ] {
            assert!(direct_goal_child_loop_stop(&error).is_none(), "{error:#}");
        }
    }

    #[test]
    fn loop_closeout_collection_is_not_proof_of_paired_append() {
        use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;
        let calls: Vec<_> = (0..6).map(|_| Some(call(None))).collect();
        let results: Vec<_> = (0..6)
            .map(|_| {
                let mut result = result(None);
                result.as_mut().unwrap().2.success = true;
                result
            })
            .collect();
        let mut detector = crate::agent::loop_detector::LoopDetector::new(
            crate::agent::loop_detector::LoopDetectorConfig::default(),
        );
        let collection = collect_tool_results(
            &results,
            &calls,
            &mut detector,
            &HashSet::new(),
            10_000,
            None,
            "test-model",
            0,
            "goal-collection",
        )
        .expect("repeat closeout retains executed results");
        assert!(collection.loop_stop.is_some());
        assert_eq!(collection.individual_results.len(), calls.len());
        let child: anyhow::Error = GoalOrdinarySpendRefusal::new(refusal(), true).into();
        let error =
            finish_goal_tool_phase(Err(child), true, Some(GoalToolPhase::Open), true).unwrap_err();
        let proofs: Vec<_> = error
            .chain()
            .filter_map(|source| source.downcast_ref::<GoalOrdinarySpendRefusal>())
            .map(GoalOrdinarySpendRefusal::clean_tool_phase)
            .collect();
        assert_eq!(proofs, vec![false, true]);
        assert_eq!(
            turn_stop(&error).unwrap().code,
            TurnStopCode::BudgetExhausted
        );
    }

    #[test]
    fn refusal_wrapper_preserves_accounting_context_across_foreign_source_boundary() {
        use zeroclaw_goal::accounting::{GoalAccountingFailure, GoalOrdinarySpendRefusal};
        let original = refusal()
            .context(GoalAccountingFailure::incomplete(
                zeroclaw_goal::GoalAccountingState::Invalid,
                true,
            ))
            .context(zeroclaw_api::tool::GoalChildOperationError);
        let wrapped =
            finish_goal_tool_phase(Err(original), true, Some(GoalToolPhase::Closed), true)
                .unwrap_err();
        assert!(wrapped.is::<zeroclaw_api::tool::GoalChildOperationError>());
        let foreign = zeroclaw_api::turn_stop::tag(
            wrapped,
            TurnStop::fatal(TurnStopCode::BudgetExhausted, "outer budget"),
        );
        let failure = foreign
            .chain()
            .find_map(|source| source.downcast_ref::<GoalAccountingFailure>())
            .unwrap();
        assert_eq!(
            failure.accounting_state(),
            zeroclaw_goal::GoalAccountingState::Invalid
        );
        assert!(failure.has_pending_operation());
        assert!(
            foreign
                .chain()
                .any(|source| source.is::<GoalOrdinarySpendRefusal>())
        );
        assert!(format!("{foreign:#}").contains("ordinary spend refused"));
    }
}

async fn run_tool_call_loop_body<'a>(
    mut p: ToolLoop<'a>,
    initial_ingress: Option<InitialIngressSubject<'a>>,
    seed_reported_usage: Option<ReportedRequestUsage>,
    repetition_guard: Option<&'a std::sync::Mutex<repetition::RepetitionGuard>>,
    bridge_profile_effort: bool,
    goal_phase: &mut Option<GoalToolPhase>,
    goal_tool_batch_started: &std::sync::atomic::AtomicBool,
    mut native_replies: Option<&mut NativeReplyTrace>,
) -> Result<String> {
    let model_switch_state = p
        .exec
        .model_switch_callback
        .clone()
        .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(None)));
    p.exec.model_switch_callback = Some(Arc::clone(&model_switch_state));
    let ToolLoop {
        exec,
        history: raw_history,
        history_has_trim_breadcrumb,
        injected_memory_preamble,
        channel_name,
        channel_reply_target,
        cancellation_token,
        on_delta,
        shared_budget,
        channel,
        collected_receipts,
        event_tx,
        mut steering,
        new_messages_out: raw_canonical,
        image_cache,
        ingress,
        memory,
        agent_alias,
        parent_agent_alias,
        turn_id,
        served_route_sink,
        sop_reassembly,
        capability_binding,
    } = p;
    // Goal hosts can supply the lifetime via the foreground scope. Keep it for
    // admission and tools; only a substituted root token allows dispatch to drain.
    let foreground = crate::goal_accounting::GoalForegroundContext::current();
    let dispatch_drains_goal_root_stop =
        cancellation_token.is_none() && foreground.as_ref().is_some_and(|ctx| ctx.depth() == 0);
    let cancellation_token =
        cancellation_token.or_else(|| foreground.as_ref().map(|ctx| ctx.token().clone()));
    // A turn built from bound capabilities resolves its vision route through
    // that binding's provider source, with its principal.
    let turn_vision_source = capability_binding.map(|binding| {
        VisionProviderSource::from_binding(binding, agent_alias.unwrap_or_default())
    });
    let image_recovery_has_owner = image_cache.is_some();
    let mut loop_local_image_cache = None;
    let mut loop_local_provider_image_state = ProviderImageState::default();
    let mut image_cache = Some(match image_cache {
        Some(state) => state,
        None => ToolLoopImageState {
            cache: loop_local_image_cache
                .insert(zeroclaw_providers::multimodal::LocalImageCache::new()),
            provider_state: &mut loop_local_provider_image_state,
        },
    });
    let ResolvedAgentExecution {
        model_access:
            ResolvedModelAccess {
                model_provider,
                provider_name,
                model,
                dispatch_model,
                temperature,
            },
        tools_registry,
        observer,
        silent,
        live_sop_interactive,
        approval,
        security,
        multimodal_config,
        config,
        max_tool_iterations,
        hooks,
        excluded_tools,
        dedup_exempt_tools,
        activated_tools,
        model_switch_callback,
        pacing,
        strict_tool_parsing,
        parallel_tools,
        max_tool_result_chars,
        keep_tool_context_turns,
        context_limits,
        context_limits_resolver,
        receipt_generator,
        knobs,
    } = exec;

    // Config-backed loops resolve the executing alias. Other callers use a
    // transient protocol cap when supplied; zero means unlimited.
    let max_system_prompt_chars = config
        .zip(agent_alias)
        .map(|(config, alias)| config.effective_max_system_prompt_chars(alias))
        .or_else(|| with_scoped_tool_protocol_prompts(|prompts| prompts.max_chars))
        .unwrap_or(0);

    let mut turn_state = TurnState::new(raw_history, raw_canonical, *history_has_trim_breadcrumb);

    // A missing config is a test/degraded path. Preserve the production
    // fail-closed default rather than accidentally treating it as disabled.
    let session_prompt_approval_required = config
        .map(|config| {
            config.session_prompt_approval_for_agent(agent_alias)
                == zeroclaw_config::schema::SessionPromptApproval::Required
        })
        .unwrap_or(true);

    turn_state.sync_pending();

    // The single-shot loop mints this id once per invocation, outside
    // tool rounds and model switches. Never synthesize a chat session.
    let cron_turn = (ingress.origin == zeroclaw_api::ingress::TurnOrigin::Cron).then_some(turn_id);

    let ingress_policy_cfg = IngressPolicy::default();

    // Stamp the initiating internal principal into the turn trace, keyed by
    // the same trace id every other turn event carries. The principal is
    // runtime-resolved at the dispatch surface and immutable for the turn;
    // this record is the trace half of that contract (run records carry it
    // separately). External turns have none and stay unstamped.
    if let Some(principal) = &ingress.internal_principal {
        ::zeroclaw_log::record!(
            INFO,
            internal_principal_event(turn_id, ingress.origin, principal, agent_alias),
            "turn_internal_principal"
        );
    }

    let p1_text = match &initial_ingress {
        Some(InitialIngressSubject::Original(text)) => Some(*text),
        Some(InitialIngressSubject::AlreadyAdmitted) => None,
        None => Some(
            turn_state
                .history
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .map_or("", |m| m.content.as_str()),
        ),
    };
    if let Some(p1_text) = p1_text {
        match ingress_policy(p1_text, &ingress, &ingress_policy_cfg) {
            // DEFAULT — the only arm reachable under the default policy. Proceed
            // into the loop exactly as today.
            IngressDecision::Loop => {}
            // Phase 3: wrap the message as untrusted data before it enters history.
            // Until framing exists, proceed as Loop (behavior-identical).
            IngressDecision::Annotate { .. } => {}
            // Phase 2: divert the turn into a managed SOP run instead of the loop.
            // Not reachable under the default policy; proceed-as-loop for now.
            IngressDecision::Gate { .. } => {
                // The named SOP run does not receive the turn yet.
            }
            // Not reachable under the default policy; refuse the turn when it is.
            IngressDecision::Drop { ref reason } => {
                return Ok(crate::i18n::get_required_cli_string_with_args(
                    "turn-ingress-dropped",
                    &[("reason", reason.as_str())],
                ));
            }
        }
    }

    // The admitted input is the raw text the sender wrote. The history row is
    // not used for it: by now it can carry recalled memory, a site-built
    // preamble or a tool result, none of which names an address on the
    // sender's authority. A loop without the raw text records nothing.
    let admitted_text = match &initial_ingress {
        Some(InitialIngressSubject::Original(text)) => Some(*text),
        Some(InitialIngressSubject::AlreadyAdmitted) => None,
        None => memory.as_ref().map(|memory| memory.query.as_str()),
    };
    if let Some(text) = admitted_text {
        zeroclaw_tools::helpers::link_provenance::record_admitted_input(&ingress, text);
    }

    // Pre-turn tool-elicitation hint. The DECISION was made at the
    // dispatch edge, once per logical turn, against the immutable inbound
    // text (`elicitation::prescan_inbound_for_elicitation`) — the engine
    // only consumes it, and never scans provider-visible history: the
    // channel turn preamble and memory enrichment both contain text that
    // real tool triggers match. A recorded no-match is equally binding, so
    // a model-switch retry cannot rescan enriched history into a new hit.
    // On a hit, the one-line hint rides the latest user message's content —
    // the same idiom as memory context, since a separate system message
    // gets hoisted to context start by provider-side normalization.
    // Ephemeral by construction: the user turn is persisted before this
    // Vec is built. Telemetry records tool names only, never message text.
    let mut hinted_tool: Option<String> = None;
    let mut hint_call_recorded = false;
    if ingress.origin == zeroclaw_api::ingress::TurnOrigin::Channel
        && config
            .zip(agent_alias)
            .is_some_and(|(cfg, alias)| cfg.effective_tool_elicitation(alias))
        && let Some(state) = elicitation::state_for(turn_id)
        && let Some(tool_name) = state.decision
    {
        hint_call_recorded = state.call_recorded;
        if !state.injected
            && let Some(last_user_idx) = turn_state.history.iter().rposition(|m| m.role == "user")
        {
            let existing = &turn_state.history[last_user_idx].content;
            turn_state.history[last_user_idx].content =
                format!("{existing}\n\n{}", elicitation::hint_message(&tool_name));
            elicitation::mark_injected(turn_id);
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "tool": tool_name,
                        "trace_id": turn_id,
                    })),
                "hint_injected"
            );
        }
        hinted_tool = Some(tool_name);
    }

    if let Some(turn_memory) = &memory {
        let has_session = turn_memory.sessions.iter().any(Option::is_some);
        // Channel turns keep stable timestamped user content ahead of volatile
        // turn-only context so exact-prefix caches match the persisted user
        // turn on subsequent requests without persisting recalled memory.
        let placement = if matches!(ingress.origin, zeroclaw_api::ingress::TurnOrigin::Channel) {
            MemoryPlacement::Suffix
        } else {
            MemoryPlacement::Prefix
        };
        if let crate::agent::memory_inject::InjectPolicy::Inject {
            exclude_conversation,
        } = crate::agent::memory_inject::resolve_inject_policy(
            ingress.origin,
            has_session,
            turn_memory.suppress,
        ) && let Some(last_user_idx) = turn_state.history.iter().rposition(|m| m.role == "user")
            // Idempotence: a model-switch retry re-enters the engine with the
            // same history; the memory block must not stack.
            && injected_memory_preamble.is_none()
            && (placement == MemoryPlacement::Suffix
                || !turn_state.history[last_user_idx]
                    .content
                    .starts_with(zeroclaw_memory::MEMORY_CONTEXT_OPEN))
        {
            let scopes: Vec<Option<&str>> =
                turn_memory.sessions.iter().map(|s| s.as_deref()).collect();
            let context = crate::agent::memory_inject::render_memory_context(
                turn_memory.handle,
                observer,
                &turn_memory.query,
                &scopes,
                &turn_memory.cfg,
                exclude_conversation,
                TurnMeta {
                    agent_alias,
                    parent_agent_alias,
                    turn_id,
                    channel_name,
                },
            )
            .await;
            if !context.is_empty() {
                let existing = &turn_state.history[last_user_idx].content;
                match placement {
                    MemoryPlacement::Prefix => {
                        turn_state.history[last_user_idx].content = format!("{context}{existing}");
                        *injected_memory_preamble = Some(MemoryPreamble {
                            preamble: context,
                            index: last_user_idx,
                            placement,
                        });
                    }
                    MemoryPlacement::Suffix => {
                        let suffix = format!("\n\n{}", context.trim_end());
                        turn_state.history[last_user_idx].content = format!("{existing}{suffix}");
                        *injected_memory_preamble = Some(MemoryPreamble {
                            preamble: suffix,
                            index: last_user_idx,
                            placement,
                        });
                    }
                }
            }
        }
    }

    let max_iterations = if max_tool_iterations == 0 {
        DEFAULT_MAX_TOOL_ITERATIONS
    } else {
        max_tool_iterations
    };

    let loop_started_at = Instant::now();
    let loop_ignore_tools: HashSet<&str> = pacing
        .loop_ignore_tools
        .iter()
        .map(String::as_str)
        .collect();
    let mut consecutive_identical_outputs: usize = 0;
    let mut last_tool_output_hash: Option<u64> = None;
    let mut warned_call = repetition_guard
        .filter(|_| pacing.loop_detection_enabled)
        .and_then(|guard| {
            guard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .recovery_call_hash()
        });
    // A note stays pending until a reply to a request that carried it is
    // accepted, or the final summary carried it. The guard holds it too, for a
    // run that ends before that, such as one that yields to steering.
    let mut loop_note = history_window::join_loop_notes(
        repetition_guard
            .filter(|_| pacing.loop_detection_enabled)
            .and_then(|guard| {
                guard
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .undelivered_advice()
            }),
    );
    let mut loop_detector = crate::agent::loop_detector::LoopDetector::new(
        crate::agent::loop_detector::LoopDetectorConfig {
            enabled: pacing.loop_detection_enabled && repetition_guard.is_none(),
            window_size: pacing.loop_detection_window_size,
            max_repeats: pacing.loop_detection_max_repeats,
            no_progress_min_calls: pacing.loop_detection_no_progress_min_calls,
            ping_pong_min_cycles: pacing.loop_detection_ping_pong_min_cycles,
        },
    );

    // Accumulated display text across all tool-loop calls.
    let mut accumulated_display_text = String::new();
    let mut single_tool_limitation_reported = false;
    let mut malformed_tool_protocol_retries: usize = 0;
    // Text withheld by the streaming text guard on a previous attempt,
    // stored with its trailing whitespace trimmed. A repeat that is
    // identical up to trailing whitespace means the model produced the same
    // protocol-shaped prose again; another retry would suppress it again,
    // so the turn ends with a notice instead of spending more provider
    // calls.
    let mut last_guard_suppressed_text: Option<String> = None;
    let mut prompt_approval_tool_signatures: HashSet<(String, String)> = HashSet::new();

    // Shared-ref context for the turn step functions. Every `&mut` the loop
    // owns stays a loop local passed as an explicit argument (RUN_SHEET
    // `turn.context.TurnCtx`).
    let base_ctx = TurnCtx {
        observer,
        provider_name,
        model,
        context_limits,
        temperature,
        approval,
        session_prompt_approval_required,
        channel_name,
        channel_reply_target,
        channel_alias: match &ingress.transport {
            Transport::Channel { alias, .. } => Some(alias.as_str()),
            _ => None,
        },
        channel_thread_ts: ingress.thread_ts.as_deref(),
        cancellation_token: cancellation_token.as_ref(),
        dispatch_drains_goal_root_stop,
        on_delta: on_delta.as_ref(),
        event_tx: event_tx.as_ref(),
        hooks,
        dedup_exempt_tools,
        pacing,
        strict_tool_parsing,
        channel,
        draft_reasoning: knobs.draft_reasoning,
        turn_id,
        agent_alias,
        parent_agent_alias,
        serving_provider_name: None,
        serving_model: None,
    };

    // Cross-agent SOP step contexts memoized for the WHOLE turn (see the
    // `exec_cache` parameter on `drive_live_sop_actions`): a step agent's
    // MCP-connecting re-assembly runs at most once per turn even when queued
    // steps drain across several iterations.
    let mut sop_exec_cache: std::collections::HashMap<String, OwnedAgentExecution> =
        std::collections::HashMap::new();

    // Usage describes the completed request, not a prediction of the next
    // hook-selected model, schemas, or prepared messages.
    let mut pending_reported_usage: Option<ReportedRequestUsage> = seed_reported_usage;
    // One `BudgetWarning` per turn at most (see `announce_budget_warning`).
    let mut budget_warning_sent = false;

    let mut completion_limit = max_iter::CompletionLimit::LocalIterations(max_iterations);
    // The tools this loop can execute tell a call row apart from an ordinary
    // reply whose JSON merely contains a `tool_calls` array when a request is
    // collapsed: the registry, not an iteration's offered subset, since a
    // carrier in an older turn may name a tool excluded since.
    let known_tool_names: std::collections::HashSet<String> = tools_registry
        .iter()
        .map(|tool| tool.name().to_ascii_lowercase())
        .collect();
    for iteration in 0..max_iterations {
        let mut has_new_user_input = iteration == 0;
        // Re-resolved every iteration, against the tools callable *right now*.
        //
        // A step's scope is resolved by name, so it can only narrow tools that
        // exist when it runs: `tool_search` activates deferred MCP tools in the
        // middle of a turn, and a scoped step must narrow those on the next
        // iteration rather than the next turn — otherwise a step that may call
        // `tool_search` can reach a tool its scope excludes. Reading the scope
        // from the task (rather than a parameter) also covers the loops this
        // one drives on behalf of another agent: a delegated target assembles
        // its own registry, and inherits the boundary all the same.
        //
        // `None` for every ordinary turn, which keeps its own slice and pays
        // nothing.
        let step_scoped_excluded: Option<Vec<String>> =
            crate::ports::sop::active_step_scope().map(|scope| {
                let mut merged = excluded_tools.to_vec();
                crate::agent::loop_::merge_sop_step_exclusions(
                    &mut merged,
                    tools_registry,
                    activated_tools,
                    Some(scope.as_ref()),
                );
                merged
            });
        let excluded_tools: &[String] = step_scoped_excluded.as_deref().unwrap_or(excluded_tools);
        // The channel restriction travels the same way: a delegate, sub-agent
        // or inline cron run started from a restricted channel turn builds its
        // own tool set, and must not regain what that channel excludes.
        // A skill wrapper of an excluded tool is dropped with it.
        let channel_restricted_excluded =
            crate::security::channel_restriction::merge_active_channel_restriction(excluded_tools)
                .map(|mut merged| {
                    crate::security::channel_restriction::exclude_wrappers_of_excluded(
                        tools_registry,
                        &mut merged,
                    );
                    merged
                });
        let excluded_tools: &[String] = channel_restricted_excluded
            .as_deref()
            .unwrap_or(excluded_tools);

        if knobs.yield_to_steering {
            // The caller judges steering; this loop only hands control back
            // once a tool round has finished and a message is waiting. A
            // model switch queued by that round goes first: the switch check
            // below returns it, the caller applies it, and the steering is
            // taken at the top of the caller's next round on the new model.
            let switch_pending = model_switch_callback.as_ref().is_some_and(|callback| {
                callback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .is_some_and(|(p, m)| p != provider_name || m != model)
            });
            if iteration > 0
                && !switch_pending
                && steering.as_deref().is_some_and(|rx| !rx.is_empty())
            {
                *history_has_trim_breadcrumb = turn_state.crumb_present;
                return Err(SteeringPending {
                    display_text: accumulated_display_text,
                    reported_usage: pending_reported_usage.take(),
                }
                .into());
            }
        } else {
            for steering_input in drain_steering_messages(&mut steering) {
                // This loop cannot narrow its registry mid-run, so it admits only
                // a sender that is still authorized and whose posture narrows
                // nothing; anything else is dropped rather than run with more
                // than the sender now holds.
                match steering_input.admit() {
                    SteeringAdmission::Admitted(posture)
                        if posture == SteeringPosture::default() => {}
                    _ => continue,
                }
                match steering_policy(
                    steering_input.text(),
                    steering_input.ingress(),
                    &ingress_policy_cfg,
                ) {
                    // DEFAULT — append the injection to history exactly as today.
                    IngressDecision::Loop => {}
                    // Phase 3: frame as untrusted data; proceed as Loop until
                    // framing exists (behavior-identical).
                    IngressDecision::Annotate { .. } => {}
                    // Phase 2: divert this injection into the SOP run rather than
                    // history. Not reachable under the default policy.
                    IngressDecision::Gate { .. } => {
                        // No SOP run receives the message yet; it is appended to
                        // history as for `Loop`.
                    }
                    // Not reachable under the default policy; drop the injection
                    // (do not append it) when it is.
                    IngressDecision::Drop { .. } => continue,
                }
                if let Some(ingress) = steering_input.ingress() {
                    zeroclaw_tools::helpers::link_provenance::record_admitted_input(
                        ingress,
                        steering_input.text(),
                    );
                }
                let msg = ChatMessage::user(steering_input.into_text());
                has_new_user_input |= !msg.content.trim_start().starts_with("[Tool results]");
                turn_state.push_dual(msg);
            }
        }

        let mut seen_tool_signatures: HashSet<(String, String)> = HashSet::new();

        if cancellation_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            || crate::goal_accounting::GoalForegroundContext::root_deadline_elapsed()
        {
            return Err(ToolLoopCancelled.into());
        }

        if let Some(budget) = shared_budget.as_ref() {
            match budget.reserve() {
                Ok(ExecutionTreeReservation::Iteration) => {}
                Ok(ExecutionTreeReservation::FinalCompletion) => {
                    let mut final_knobs = knobs.clone();
                    final_knobs.max_iteration_behavior = MaxIterationBehavior::GracefulSummary;
                    let (summary_image_cache, summary_provider_image_state) = match image_cache
                        .as_mut()
                    {
                        Some(state) => (Some(&mut *state.cache), Some(&mut *state.provider_state)),
                        None => (None, None),
                    };
                    // Summary preparation uses hooks only for before_llm_call.
                    let summary_hooks = modifying_llm_hooks_for_request(
                        hooks,
                        turn_state.history,
                        turn_id,
                        config.is_none_or(|c| c.channels.session_prompts_enabled),
                    );
                    let mut note_carried = false;
                    let summary_call = finish_after_max_iterations(
                        injected_memory_preamble,
                        model_provider,
                        turn_state.history,
                        provider_name,
                        model,
                        dispatch_model,
                        temperature,
                        pacing,
                        base_ctx.dispatch_cancellation_token(),
                        max_iter::CompletionLimit::ExecutionTree,
                        accumulated_display_text,
                        turn_id,
                        &final_knobs,
                        event_tx.as_ref(),
                        on_delta.as_ref(),
                        turn_state.canonical.as_deref_mut(),
                        config,
                        multimodal_config,
                        security,
                        summary_hooks,
                        summary_image_cache,
                        summary_provider_image_state,
                        |provider, selected_model| {
                            resolve_context_limits_for_call(
                                context_limits_resolver.as_ref(),
                                config,
                                agent_alias,
                                provider,
                                selected_model,
                                context_limits,
                            )
                        },
                        &mut turn_state.crumb_present,
                        pending_reported_usage,
                        observer,
                        turn_vision_source,
                        ToolContextRetention {
                            keep_prior_turns: keep_tool_context_turns,
                            known_tools: &known_tool_names,
                        },
                        native_replies.as_deref_mut(),
                        loop_note.as_deref().zip(Some(&mut note_carried)),
                    );
                    let summary_result = zeroclaw_providers::dispatch::scope_profile_effort(
                        bridge_profile_effort,
                        zeroclaw_providers::dispatch::scope_cron_turn(
                            cron_turn,
                            Box::pin(summary_call),
                        ),
                    )
                    .await;
                    if summary_result.is_ok() && note_carried {
                        repetition::mark_advice_delivered(repetition_guard);
                    }
                    *history_has_trim_breadcrumb = turn_state.crumb_present;
                    return summary_result.map_err(|error| {
                        retain_summary_tool_phase(error, goal_tool_batch_started)
                    });
                }
                Err(error) => return Err(error.into()),
            }
        }

        preflight_history_maintenance(turn_state.history, native_replies.as_deref_mut());

        // Check if model switch was requested via model_switch tool before
        // constructing this iteration's provider route.
        let pending_model_switch = model_switch_callback.as_ref().and_then(|callback| {
            let guard = match callback.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_category(::zeroclaw_log::EventCategory::Provider)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        "model-switch lock poisoned while checking for a pending switch; recovering guard for read"
                    );
                    poisoned.into_inner()
                }
            };
            guard.clone()
        });
        if let Some((new_model_provider, new_model)) = pending_model_switch.as_ref()
            && (new_model_provider != provider_name || new_model != model)
        {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Migrate)
                    .with_category(::zeroclaw_log::EventCategory::Provider),
                &format!(
                    "Model switch detected: {} {} -> {} {}",
                    provider_name, model, new_model_provider, new_model
                )
            );
            return Err(ModelSwitchRequested {
                model_provider: new_model_provider.clone(),
                model: new_model.clone(),
            }
            .into());
        }

        let (vision_model_provider_box, degrade_strip_images) =
            vision_route::resolve_vision_provider_with_allowed_refs(
                config,
                model_provider,
                turn_state.history,
                multimodal_config,
                provider_name,
                model,
                dispatch_model,
                security,
                turn_vision_source,
                knobs.provider_attempt_allowlist.as_deref(),
            )
            .await?;

        let (
            active_model_provider,
            active_model_provider_name,
            active_model,
            active_dispatch_model,
        ): (&dyn ModelProvider, &str, &str, &str) =
            if let Some(ref resolved) = vision_model_provider_box {
                (
                    resolved.provider.as_ref(),
                    resolved.provider_name.as_str(),
                    resolved.model.as_str(),
                    resolved.model.as_str(),
                )
            } else {
                (model_provider, provider_name, model, dispatch_model)
            };

        let mut iteration_tool_specs = build_iteration_tool_specs(
            active_model_provider,
            active_dispatch_model,
            tools_registry,
            excluded_tools,
            activated_tools,
        )?;

        // The request is built from a population in which turns older than
        // the newest `keep_tool_context_turns + 1` have lost their tool rows.
        // The working history itself is untouched, so owners that persist it
        // (channel cache, ACP transcript, CLI session file) keep every row.
        let collapsed = crate::agent::history_trim::collapse_tool_context_older_than(
            turn_state.history,
            keep_tool_context_turns,
            turn_state.crumb_present,
            &known_tool_names,
        );
        if iteration == 0 && collapsed.dropped_messages > 0 {
            record_tool_context_collapse(&collapsed, keep_tool_context_turns, turn_id);
        }
        let (prepared_messages, prepared_source_rows) =
            vision_route::prepare_messages_with_source_rows(
                &collapsed.messages,
                ImagePreparationPolicy::for_turn(multimodal_config, config),
                degrade_strip_images,
                image_cache.as_mut().map(|state| &mut *state.cache),
            )
            .await?;
        // Source rows must index the working history, not the collapsed copy.
        let mut prepared_source_rows: Vec<usize> = prepared_source_rows
            .iter()
            .map(|&row| collapsed.source_rows[row])
            .collect();
        let mut provider_request_messages = prepared_messages.messages;
        let newest_user_image_ids = prepared_messages.newest_user_image_ids;
        let pre_hook_messages = provider_request_messages.clone();
        let mut hook_selected_model = None;

        if let Some(hooks) = modifying_llm_hooks_for_request(
            base_ctx.hooks,
            &provider_request_messages,
            turn_id,
            config.is_none_or(|c| c.channels.session_prompts_enabled),
        ) {
            let mut candidate_model = active_model.to_string();
            match hooks
                .run_before_llm_call(&mut provider_request_messages, &mut candidate_model)
                .await
            {
                crate::hooks::HookResult::Continue(()) => {
                    // A hook that leaves the resolved model unchanged has not
                    // replaced the provider-facing selector. Preserve a route
                    // hint such as `hint:fast` for dispatch and capability
                    // checks; only an actual model change overrides it.
                    if candidate_model != active_model {
                        hook_selected_model = Some(candidate_model);
                    }
                }
                crate::hooks::HookResult::Cancel(reason) => {
                    anyhow::bail!("LLM call cancelled by hook: {reason}");
                }
            }
        }
        // Capture hook-added suffix (messages appended after the original
        // prepared messages, with that original population otherwise intact
        // and in place) so a pre-dispatch trim can rebuild the post-hook
        // request without re-executing the hook. This preserves a stateful
        // one-shot handler's exactly-once semantics while still letting the
        // current dispatch use the trimmed durable history.
        //
        // The hook API allows mutating the complete message vector, not just
        // appending to it. Identifying "hook additions" by vector length
        // alone (`provider_request_messages[pre_hook_messages.len()..]`)
        // silently misclassifies an insertion, removal, or reorder earlier in
        // the vector: e.g. inserting a system message after the first entry
        // shifts every later message by one, so the length-based slice picks
        // up the original last message as if the hook had appended it,
        // while the actually-inserted message is left inside what the
        // rebuild below treats as the durable-history-backed prefix. A
        // whole-turn trim of that prefix would then desynchronize the
        // dispatched request from the durable turn count it is supposed to
        // mirror. Detect that case structurally — the hook-untouched
        // original messages must still be an exact, in-place prefix — and
        // only take the length-based suffix when that holds.
        let hook_appended_suffix_only = provider_request_messages.len() >= pre_hook_messages.len()
            && provider_request_messages
                .iter()
                .zip(pre_hook_messages.iter())
                .all(|(a, b)| a.role == b.role && a.content == b.content);
        // Added after the hook ran, so an edit the hook makes to a message can
        // neither cut the note off nor look like a structural change, and before
        // the suffix is taken, so a trim rebuilds the request with the note.
        let carries_loop_note = history_window::append_loop_note(
            &mut provider_request_messages,
            hook_appended_suffix_only.then_some(pre_hook_messages.len()),
            loop_note.as_deref(),
        );
        let hook_suffix = if hook_appended_suffix_only {
            provider_request_messages[pre_hook_messages.len()..].to_vec()
        } else {
            Vec::new()
        };
        // Set when the hook made a structural change (insertion, removal,
        // reorder, or rewrite of an existing message) that the append-only
        // suffix model above cannot represent. The pre-dispatch trim below
        // must not silently rebuild a request from `post_hook_snapshot` in
        // this case, since doing so cannot preserve the correspondence
        // between durable turns and the post-hook request.
        let hook_structural_mutation = !hook_appended_suffix_only;
        let provider_request_model = hook_selected_model.as_deref().unwrap_or(active_model);
        let image_route =
            ProviderImageState::route(active_model_provider_name, provider_request_model);
        let quarantined_image_ids = image_cache
            .as_mut()
            .map(|state| state.provider_state.quarantined(&image_route))
            .unwrap_or_default();
        provider_request_messages = suppress_quarantined_provider_images(
            &provider_request_messages,
            &quarantined_image_ids,
            has_new_user_input,
        );
        // The wire selector for `call_provider`: routed providers may need a
        // `hint:<name>` selector distinct from the resolved `model` used for
        // attribution above, so this cannot just reuse `provider_request_model`.
        let provider_dispatch_model = hook_selected_model
            .as_deref()
            .unwrap_or(active_dispatch_model);
        // Only direct Agent turns scope complete native/text variants. This gate
        // selects their protocol model. Private channel turns instead restore
        // canonical history through REQUIRED_SESSION_PROMPT_SECTION, without
        // borrowing those Agent variants.
        let uses_scoped_tool_protocol = with_scoped_tool_protocol_prompts(|_| ()).is_some();
        let protocol_model = if uses_scoped_tool_protocol {
            provider_dispatch_model
        } else {
            active_model
        };
        let active_context_limits = resolve_context_limits_for_call(
            context_limits_resolver.as_ref(),
            config,
            agent_alias,
            active_model_provider_name,
            provider_request_model,
            context_limits,
        );
        let context_token_budget = active_context_limits.context_token_budget;
        let model_context_window = active_context_limits.model_context_window;
        // Zero disables proactive trimming, but model capacity still applies.
        let trim_budget = dispatch_trim_budget(active_context_limits);
        let ctx = base_ctx.for_route(
            active_model_provider_name,
            provider_request_model,
            active_context_limits,
        );
        if let Some(sink) = served_route_sink.as_ref() {
            *sink.lock().expect("served-route sink lock") = Some(outcome::ServedRoute {
                provider_name: active_model_provider_name.to_string(),
                model: provider_request_model.to_string(),
                context_limits: active_context_limits,
            });
        }
        iteration_tool_specs.refresh_native_tool_mode(active_model_provider, protocol_model);
        let tool_specs = iteration_tool_specs.request_tool_specs();
        let use_native_tools = iteration_tool_specs.use_native_tools;
        let builtin_prompt_section = activated_tools.and_then(|state| {
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            state.has_deferred_builtin_schemas().then(|| {
                if iteration_tool_specs
                    .known_tool_names
                    .contains("tool_search")
                    && (use_native_tools || !strict_tool_parsing)
                {
                    state.deferred_builtin_prompt_section_filtered(|name| {
                        iteration_tool_specs.known_tool_names.contains(name)
                    })
                } else {
                    String::new()
                }
            })
        });

        let single_tool_rounds_requested = config
            .zip(agent_alias)
            .is_some_and(|(config, alias)| config.effective_single_tool_rounds(alias));
        let policy = if single_tool_rounds_requested
            && use_native_tools
            && active_model_provider.supports_single_tool_rounds(provider_dispatch_model)
        {
            zeroclaw_api::model_provider::ToolRoundPolicy::Single
        } else {
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch
        };

        // Tool protocol selection follows the provider-facing selector. Direct
        // Agent turns also refresh their scoped complete prompt after a hook
        // chooses a different model; unscoped callers retain their own prompt.
        let goal_tails = GoalPromptTails::take(
            turn_id,
            turn_state.history,
            &pre_hook_messages,
            &mut provider_request_messages,
        )?;
        let goal_prompt_prepared = goal_tails.is_some();
        refresh_prompt_anchor(turn_state.history, use_native_tools);
        refresh_prompt_anchor(&mut provider_request_messages, use_native_tools);
        refresh_scoped_tool_protocol_prompt(
            turn_state.history,
            &mut provider_request_messages,
            use_native_tools,
        );
        if let Some(section) = builtin_prompt_section.as_deref() {
            apply_builtin_prompt_scope(
                &mut provider_request_messages,
                tools_registry,
                &iteration_tool_specs.known_tool_names,
                section,
                use_native_tools,
                strict_tool_parsing,
                max_system_prompt_chars,
                turn_state
                    .history
                    .iter()
                    .find(|message| message.role == "system")
                    .map(|message| message.content.as_str()),
            )?;
        }
        // Preserve post-hook messages before the request-only instruction is
        // inserted inside the canonical prompt. A trim must match that complete
        // prompt first, then reapply the instruction without removing host text.
        let mut post_hook_snapshot =
            (!goal_prompt_prepared).then(|| provider_request_messages.clone());
        if !use_native_tools && !strict_tool_parsing {
            refresh_goal_question_description(&mut provider_request_messages, tool_specs);
        }
        if policy == zeroclaw_api::model_provider::ToolRoundPolicy::Single
            && apply_single_tool_round_prompt(&mut provider_request_messages)
        {
            // A request-only system row must survive whole-turn trimming.
            prepared_source_rows.insert(0, usize::MAX);
            if let Some(snapshot) = &mut post_hook_snapshot {
                snapshot.insert(0, provider_request_messages[0].clone());
            }
        }
        if let Some(tails) = goal_tails {
            tails.restore(
                turn_state.history,
                &mut provider_request_messages,
                root_goal_turn() && goal_phase.is_some_and(GoalToolPhase::clean),
            )?;
        }
        let post_hook_snapshot =
            post_hook_snapshot.unwrap_or_else(|| provider_request_messages.clone());
        // Include request-only host instructions in private prompt admission.
        // Ordinary prompts retain their existing capping policy.
        check_required_request_prompt_budget(&provider_request_messages, max_system_prompt_chars)?;

        // Native tool definitions are serialized into the same provider
        // request as the system messages, so providers that count them in
        // `input_tokens` report a population of messages plus tool schemas.
        // Both shares are non-droppable — no history trim can remove either
        // one — so the floor below is measured on the exact specs this
        // iteration will send.
        let tool_schema_tokens = if use_native_tools {
            crate::agent::history::estimate_tool_schema_tokens(tool_specs)
        } else {
            0
        };

        if context_token_budget > 0 {
            let system_floor =
                crate::agent::history::estimate_system_floor_tokens(&provider_request_messages)
                    + tool_schema_tokens;
            // Hard stop: when the non-droppable floor (system messages plus
            // native tool schemas) meets or exceeds the context budget, no
            // history trim can bring the request under it, so the request
            // must not reach the provider (the warning-only predecessor of
            // this gate sent a 563K-char system prompt to a live conversation
            // on 2026-10-20). The refusal is a typed turn error, not a panic,
            // so callers can deliver the remediation.
            //
            // The refusal is raised only when the operator budget is the
            // binding constraint (`budget < model capacity`): when the budget
            // reaches model capacity (an explicit budget clamped by the
            // route's window, or the legacy default clamped the same way),
            // the capacity check below refuses the identical request with
            // `ContextWindowExceeded`. That error carries the window's
            // provenance, so its remediation names a larger model window
            // only when the window is configured capacity — when it is the
            // unconfigured-model compatibility stub (possibly raised to the
            // budget), the refusal instead names `max_context_tokens`,
            // which is the remediation that actually helps.
            if context_token_budget < model_context_window
                && !crate::agent::history::system_floor_within_budget(
                    system_floor,
                    context_token_budget,
                )
            {
                return Err(context_floor_budget_exceeded_error(
                    (active_model_provider_name, provider_request_model),
                    system_floor,
                    context_token_budget,
                ));
            }
        }

        // Snapshot the estimate for the exact message population sent to the
        // provider this iteration (after any pre-LLM-call hook rewrites),
        // before any assistant/tool-result output is appended to `history`.
        // `enforce_reported_budget` below needs this as the calibration
        // denominator, not a later, larger `history` estimate. Native tool
        // definitions are serialized into the same provider request, so
        // providers that count them in `input_tokens` report a population of
        // messages plus tool schemas.
        let mut reported_population_estimated =
            crate::agent::history::estimate_history_tokens(&provider_request_messages)
                + tool_schema_tokens;

        // Reuse a report only for the route that produced it. A model switch
        // must not inherit another model's token calibration. Keep the existing
        // raw-estimate dispatch guard as a lower bound even if usage was lower.
        let reported_for_route = pending_reported_usage
            .as_ref()
            .filter(|usage| {
                usage.provider_name == active_model_provider_name
                    && usage.model == provider_request_model
            })
            .map(|usage| usage.reported_tokens);
        let token_counter = DispatchTokenCounter::for_route(
            pending_reported_usage.take(),
            active_model_provider_name,
            provider_request_model,
        );
        let dispatch_tokens = |estimated| token_counter.count(estimated);
        let dispatch_token_source = token_counter.source();

        // Budget and dispatch share these post-hook messages, schemas and
        // prompt framing. Rebuild after each whole-turn drop without invoking
        // the hook again. The soft target never makes the newest turn droppable;
        // only the model's capacity can reject its final retained population.
        let history_len_before = turn_state.history.len();
        let crumb_before = turn_state.crumb_present;
        let tokens_before_dispatch = dispatch_tokens(reported_population_estimated);
        let post_hook_had_crumb = crumb_before;
        let original_body_start = turn_state
            .history
            .iter()
            .take_while(|m| m.is_system())
            .count()
            + usize::from(crumb_before);
        let crumb_row = original_body_start.checked_sub(1).filter(|_| crumb_before);
        let crumb_content_before =
            crumb_row.and_then(|row| turn_state.history.get(row).map(|m| m.content.clone()));
        // The gate attempts a whole-turn trim of the durable history but does
        // not itself decide Trimmed vs. Floor for the client-visible event:
        // a dropped turn can carry a disproportionate share of the measured
        // population (e.g. a large multimodal attachment), so only the
        // rebuilt post-hook request re-measured below is authoritative. A
        // floor is fatal only when the rebuilt request exceeds model capacity.
        // A newest turn above the proactive target can still be dispatched.
        let mut trim_result = surface_oversized_dispatch_if_needed(
            injected_memory_preamble,
            turn_state.history,
            &mut turn_state.crumb_present,
            tokens_before_dispatch,
            trim_budget,
            native_replies.as_deref_mut(),
        );
        *history_has_trim_breadcrumb = turn_state.crumb_present;
        let history_was_trimmed = turn_state.history.len() != history_len_before
            || turn_state.crumb_present != crumb_before;
        if history_was_trimmed && hook_structural_mutation {
            // The rebuild below reconstructs the post-hook request by
            // trimming `post_hook_snapshot` as if everything past
            // `pre_hook_messages.len()` were a hook-appended suffix and
            // everything before it were the untouched, in-place durable
            // prefix. A hook that inserted, removed, reordered, or rewrote an
            // existing message breaks that assumption: the durable turn
            // count the rebuild targets would no longer correspond to the
            // actual post-hook message positions, so a whole-turn drop could
            // retain a message the durable history already discarded, or
            // discard one it retained. There is no way to reconstruct the
            // correct request here without re-invoking the hook, which would
            // break its exactly-once-per-request contract. Fail the turn
            // explicitly instead of dispatching a request whose retained
            // content no longer matches the durable, trimmed history.
            return Err(anyhow::Error::msg(crate::i18n::get_required_cli_string(
                "turn-context-hook-mutation-unsafe-error",
            )));
        }
        if history_was_trimmed {
            // Recount the prepared population after every removal. A raw
            // estimate cannot predict the contribution of an image or hook
            // suffix, so it must not choose several drops ahead of this check.
            let mut total_dropped_messages = trim_result.dropped_messages;
            let mut dropped_turns = usize::from(trim_result.dropped_messages > 0);
            let mut tokens_after_dispatch = tokens_before_dispatch;
            let max_iterations = crate::agent::history_trim::count_turns(turn_state.history) + 1;
            // A trim inside a breadcrumb-context scope rewrites an existing
            // breadcrumb; the post-hook request carries the durable one.
            let refreshed_crumb = crumb_row
                .and_then(|row| turn_state.history.get(row))
                .filter(|crumb| crumb_content_before.as_deref() != Some(crumb.content.as_str()))
                .cloned();
            for _ in 0..max_iterations {
                // Wire roles cannot identify turns: prompt-mode results are
                // plain user messages. Remove precisely the durable source
                // span, preserving prepared media and the hook suffix.
                let removed_rows =
                    original_body_start..original_body_start + total_dropped_messages;
                let mut trimmed_post_hook: Vec<_> = post_hook_snapshot
                    .iter()
                    .zip(&prepared_source_rows)
                    .filter(|(_, source_row)| !removed_rows.contains(source_row))
                    .map(|(message, source_row)| match &refreshed_crumb {
                        Some(crumb) if Some(*source_row) == crumb_row => crumb.clone(),
                        _ => message.clone(),
                    })
                    .collect();
                // If the durable trim inserted a fresh breadcrumb, mirror it
                // in the post-hook request so the dispatched population
                // matches the persisted history.
                if !post_hook_had_crumb && turn_state.crumb_present {
                    crate::agent::history_trim::insert_breadcrumb_deduped(
                        &mut trimmed_post_hook,
                        false,
                    );
                }
                // Re-append the hook's transient suffix and re-apply prompt
                // framing so the system anchor stays consistent.
                trimmed_post_hook.extend(hook_suffix.iter().cloned());
                // The snapshot already contains the selected Goal system row.
                // Whole-turn trimming never removes it; a second protocol pass
                // could interpret a quoted tool heading inside the objective.
                if !goal_prompt_prepared {
                    refresh_prompt_anchor(&mut trimmed_post_hook, use_native_tools);
                    refresh_scoped_tool_protocol_prompt(
                        turn_state.history,
                        &mut trimmed_post_hook,
                        use_native_tools,
                    );
                    if let Some(section) = builtin_prompt_section.as_deref() {
                        apply_builtin_prompt_scope(
                            &mut trimmed_post_hook,
                            tools_registry,
                            &iteration_tool_specs.known_tool_names,
                            section,
                            use_native_tools,
                            strict_tool_parsing,
                            max_system_prompt_chars,
                            turn_state
                                .history
                                .iter()
                                .find(|message| message.role == "system")
                                .map(|message| message.content.as_str()),
                        )?;
                    }
                    if !use_native_tools && !strict_tool_parsing {
                        refresh_goal_question_description(&mut trimmed_post_hook, tool_specs);
                    }
                    if policy == zeroclaw_api::model_provider::ToolRoundPolicy::Single {
                        apply_single_tool_round_prompt(&mut trimmed_post_hook);
                    }
                }
                check_required_request_prompt_budget(&trimmed_post_hook, max_system_prompt_chars)?;
                provider_request_messages = trimmed_post_hook;
                reported_population_estimated =
                    crate::agent::history::estimate_history_tokens(&provider_request_messages)
                        + tool_schema_tokens;
                tokens_after_dispatch = dispatch_tokens(reported_population_estimated);
                if tokens_after_dispatch <= trim_budget as u64 {
                    break;
                }
                if trim_result.outcome == PreDispatchOutcome::Floor {
                    // The prior call already found no droppable whole turn;
                    // re-running it would repeat the same no-op decision.
                    break;
                }
                // Still over budget on the authoritative rebuilt count: try
                // to drop another whole turn using that count, not the stale
                // heuristic that decided the previous round stopped early.
                let before_len = turn_state.history.len();
                let before_crumb = turn_state.crumb_present;
                trim_result = surface_oversized_dispatch_if_needed(
                    injected_memory_preamble,
                    turn_state.history,
                    &mut turn_state.crumb_present,
                    tokens_after_dispatch,
                    trim_budget,
                    native_replies.as_deref_mut(),
                );
                *history_has_trim_breadcrumb = turn_state.crumb_present;
                total_dropped_messages += trim_result.dropped_messages;
                dropped_turns += usize::from(trim_result.dropped_messages > 0);
                let dropped_more = turn_state.history.len() != before_len
                    || turn_state.crumb_present != before_crumb;
                if !dropped_more {
                    break;
                }
            }
            let exceeds_model_window = tokens_after_dispatch > model_context_window as u64;
            let event_budget = if exceeds_model_window {
                model_context_window
            } else {
                trim_budget
            };
            trim_result.dropped_messages = total_dropped_messages;
            if trim_result.dropped_messages > 0
                && let Some(reported) = reported_for_route
            {
                record_reported_budget_trim(
                    reported,
                    tokens_before_dispatch,
                    trim_budget,
                    trim_result.dropped_messages,
                    trim_result.kept_turns,
                );
            }
            record_dispatch_trim(
                (active_model_provider_name, provider_request_model),
                &trim_result,
                dropped_turns,
                trim_budget,
                tokens_before_dispatch,
                tokens_after_dispatch,
                dispatch_token_source,
            );
            if let Some(tx) = event_tx.as_ref() {
                let _ = tx
                    .send(TurnEvent::HistoryTrimmed {
                        dropped_messages: trim_result.dropped_messages,
                        dropped_turns,
                        kept_turns: trim_result.kept_turns,
                        reason: crate::i18n::get_required_cli_string("history-trim-reason-budget"),
                        token_budget: Some(event_budget as u64),
                        tokens_before: Some(tokens_before_dispatch),
                        tokens_after: Some(tokens_after_dispatch),
                        tokens_before_source: Some(dispatch_token_source),
                        tokens_after_source: Some(dispatch_token_source),
                        unsatisfiable_floor: exceeds_model_window.then_some(true),
                        retained_context: Some(retained_context_snapshot(
                            injected_memory_preamble,
                            turn_state.history,
                            turn_state.crumb_present,
                        )),
                    })
                    .await;
            }
            observer.record_event(
                &zeroclaw_api::observability_traits::ObserverEvent::HistoryTrimmed {
                    dropped_messages: trim_result.dropped_messages,
                    kept_turns: trim_result.kept_turns,
                    reason: crate::i18n::get_required_cli_string("history-trim-reason-budget"),
                    channel: None,
                    agent_alias: agent_alias.map(str::to_string),
                    turn_id: Some(turn_id.to_string()),
                    token_budget: Some(event_budget as u64),
                    tokens_before: Some(tokens_before_dispatch),
                    tokens_after: Some(tokens_after_dispatch),
                    tokens_before_source: Some(dispatch_token_source),
                    tokens_after_source: Some(dispatch_token_source),
                    unsatisfiable_floor: exceeds_model_window.then_some(true),
                },
            );
        } else if trim_result.outcome == PreDispatchOutcome::Floor
            && tokens_before_dispatch > model_context_window as u64
        {
            // No droppable whole turn remained at all — the durable history
            // and rebuilt request are identical, so the gate's measured
            // population is already the authoritative count.
            if let Some(tx) = event_tx.as_ref() {
                let _ = tx
                    .send(TurnEvent::HistoryTrimmed {
                        dropped_messages: 0,
                        dropped_turns: 0,
                        kept_turns: trim_result.kept_turns,
                        reason: crate::i18n::get_required_cli_string("history-trim-reason-budget"),
                        token_budget: Some(model_context_window as u64),
                        tokens_before: Some(tokens_before_dispatch),
                        tokens_after: Some(tokens_before_dispatch),
                        tokens_before_source: Some(dispatch_token_source),
                        tokens_after_source: Some(dispatch_token_source),
                        unsatisfiable_floor: Some(true),
                        retained_context: Some(retained_context_snapshot(
                            injected_memory_preamble,
                            turn_state.history,
                            turn_state.crumb_present,
                        )),
                    })
                    .await;
            }
            observer.record_event(
                &zeroclaw_api::observability_traits::ObserverEvent::HistoryTrimmed {
                    dropped_messages: 0,
                    kept_turns: trim_result.kept_turns,
                    reason: crate::i18n::get_required_cli_string("history-trim-reason-budget"),
                    channel: None,
                    agent_alias: agent_alias.map(str::to_string),
                    turn_id: Some(turn_id.to_string()),
                    token_budget: Some(model_context_window as u64),
                    tokens_before: Some(tokens_before_dispatch),
                    tokens_after: Some(tokens_before_dispatch),
                    tokens_before_source: Some(dispatch_token_source),
                    tokens_after_source: Some(dispatch_token_source),
                    unsatisfiable_floor: Some(true),
                },
            );
        }
        let retained_tokens = dispatch_tokens(reported_population_estimated);
        if retained_tokens > model_context_window as u64 {
            let error = context_window_exceeded_error(
                (active_model_provider_name, provider_request_model),
                active_context_limits,
                retained_tokens,
                dispatch_token_source,
                (
                    reported_population_estimated,
                    crate::agent::history::estimate_system_floor_tokens(&provider_request_messages),
                    tool_schema_tokens,
                ),
            );
            return Err(
                if root_goal_turn() && goal_phase.is_some_and(GoalToolPhase::clean) {
                    zeroclaw_goal::control::GoalLocalStop::new(
                        zeroclaw_goal::control::GoalLocalStopKind::ContextWindow,
                        error,
                    )
                    .into()
                } else {
                    error
                },
            );
        }

        // Recovery must use the final dispatch population, never a snapshot
        // containing turns removed by the pre-dispatch budget trim.
        let submitted_image_ids =
            zeroclaw_providers::multimodal::provider_image_ids(&provider_request_messages);
        let accepted_image_ids = image_cache
            .as_mut()
            .map(|state| state.provider_state.accepted(&image_route))
            .unwrap_or_default();
        let image_recovery_view = if image_recovery_has_owner {
            prepare_provider_image_recovery_view(
                &provider_request_messages,
                &submitted_image_ids,
                &accepted_image_ids,
            )
        } else {
            None
        };
        let (image_recovery_messages, recovery_replaced_image_ids) = match image_recovery_view {
            Some((messages, replaced)) => (Some(messages), replaced),
            None => (None, Vec::new()),
        };
        let recovery_submitted_image_ids = image_recovery_messages
            .as_deref()
            .map(zeroclaw_providers::multimodal::provider_image_ids)
            .unwrap_or_default();

        // Fail closed on the local budget BEFORE announcing the request.
        // `announce_llm_request` emits the user-visible `WaitingOnModel`
        // state, and a rejected turn never reaches the provider — announcing
        // first would claim the agent is waiting on a model that is never
        // called. The warning goes first so a turn that is about to be
        // stopped by the hard limit is never the first sign of trouble.
        announce_budget_warning(event_tx.as_ref(), &mut budget_warning_sent);
        if let Err(error) = enforce_tool_loop_budget() {
            if crate::agent::cost::goal_operation_accounting_is_scoped() {
                return Err(zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(
                    error,
                    !goal_tool_batch_started.load(std::sync::atomic::Ordering::Relaxed),
                )
                .into());
            }
            return Err(error);
        }

        if single_tool_rounds_requested
            && !tool_specs.is_empty()
            && policy == zeroclaw_api::model_provider::ToolRoundPolicy::Batch
            && !single_tool_limitation_reported
        {
            let notice =
                crate::i18n::get_required_cli_string("turn-single-tool-rounds-unsupported");
            let notice = format!("{notice}\n\n");
            accumulated_display_text.push_str(&notice);
            events::emit_posthoc_turn_chunk(event_tx.as_ref(), &notice).await;
            if let Some(tx) = on_delta.as_ref() {
                let _ = tx.send(StreamDelta::Text(notice)).await;
            }
            single_tool_limitation_reported = true;
        }

        if strict_tool_parsing
            && !tool_specs.is_empty()
            && active_model_provider.has_mixed_native_tool_support_for_model(protocol_model)
        {
            return Err(zeroclaw_providers::ProviderCapabilityError {
                model_provider: active_model_provider_name.to_string(),
                capability: "tool_protocol".to_string(),
                message: crate::i18n::get_required_cli_string(
                    "turn-tool-protocol-strict-mixed-error",
                ),
            }
            .into());
        }

        // Unified path via ModelProvider::chat so provider-specific native tool logic
        // (OpenAI/Anthropic/OpenRouter/compatible adapters) is honored.
        let request_tools = if use_native_tools {
            Some(tool_specs)
        } else {
            None
        };
        // A channel deadline can expire while an ordinary pre-request hook
        // is still running. The bounded drain must not start a new request.
        if ctx
            .cancellation_token
            .is_some_and(|token| token.is_cancelled())
        {
            return Err(ToolLoopCancelled.into());
        }
        // Refused Goal work must not emit a request announcement.
        provider_call::ensure_goal_foreground_active()?;
        let _goal_admission = crate::agent::cost::admit_goal_operation_if_scoped(
            ctx.provider_name,
            provider_request_model,
        )
        .await
        .map_err(|error| {
            crate::agent::cost::mark_goal_budget_refusal(
                error,
                !goal_tool_batch_started.load(std::sync::atomic::Ordering::Relaxed),
            )
        })?;
        let llm_started_at = announce_llm_request(
            &ctx,
            &provider_request_messages,
            request_tools,
            active_model_provider,
            active_model_provider_name,
            provider_request_model,
            iteration,
        )
        .await;
        let request_tool_count = request_tools.map_or(0, <[crate::tools::ToolSpec]>::len);
        let base_provider_supports_native_tools = model_provider
            .capabilities_for_model(dispatch_model)
            .native_tool_calling;
        let active_provider_supports_native_tools = active_model_provider
            .capabilities_for_model(provider_dispatch_model)
            .native_tool_calling;
        let active_provider_supports_streaming = active_model_provider.supports_streaming();
        let active_provider_supports_streaming_tool_events =
            active_model_provider.supports_streaming_tool_events();
        let should_consume_provider_stream = (on_delta.is_some() || event_tx.is_some())
            && active_provider_supports_streaming
            && (request_tools.is_none() || active_provider_supports_streaming_tool_events);
        if ::zeroclaw_log::debug_enabled() {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_attrs(::serde_json::json!({
                        "has_on_delta": on_delta.is_some(),
                        "has_event_tx": event_tx.is_some(),
                        "base_provider_supports_native_tools": base_provider_supports_native_tools,
                        "active_provider_supports_native_tools": active_provider_supports_native_tools,
                        "active_provider_supports_streaming": active_provider_supports_streaming,
                        "active_provider_supports_streaming_tool_events": active_provider_supports_streaming_tool_events,
                        "tool_specs_count": tool_specs.len(),
                        "request_tools_count": request_tool_count,
                        "use_native_tools": use_native_tools,
                        "should_consume_provider_stream": should_consume_provider_stream,
                    })),
                &format!("native tool delivery decision for iteration {}", iteration + 1)
            );
        }

        let dispatch_start = if crate::agent::cost::goal_operation_accounting_is_scoped() {
            let check_active = || {
                if ctx
                    .cancellation_token
                    .is_some_and(|token| token.is_cancelled())
                {
                    return Err(anyhow::Error::new(ToolLoopCancelled));
                }
                provider_call::ensure_goal_foreground_active()
            };
            let gated = async {
                check_active()?;
                let start = crate::agent::cost::begin_goal_dispatch_if_scoped().await?;
                check_active()?;
                Ok(start)
            }
            .await;
            match gated {
                Ok(start) => start,
                Err(error) => {
                    let error = crate::agent::cost::mark_goal_budget_refusal(
                        error,
                        !goal_tool_batch_started.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    let release =
                        crate::agent::cost::release_unstarted_goal_operation_if_scoped().await;
                    record_llm_failure(
                        &ctx,
                        provider_request_model,
                        llm_started_at,
                        iteration,
                        &error,
                    );
                    return Err(match release {
                        Ok(()) => error,
                        Err(release_error) => crate::agent::cost::with_goal_budget_release_failure(
                            error,
                            release_error,
                        ),
                    });
                }
            }
        } else {
            if ctx
                .cancellation_token
                .is_some_and(|token| token.is_cancelled())
            {
                let error = anyhow::Error::new(ToolLoopCancelled);
                record_llm_failure(
                    &ctx,
                    provider_request_model,
                    llm_started_at,
                    iteration,
                    &error,
                );
                return Err(error);
            }
            None
        };
        // The provider call retains the guard through dispatch entry, even if
        // an outer cancellation select yields before polling its provider arm.
        let provider_call = call_provider_with_live_reply(
            &ctx,
            active_model_provider,
            active_model_provider_name,
            provider_request_model,
            provider_dispatch_model,
            zeroclaw_api::model_provider::ChatRequest {
                messages: &provider_request_messages,
                tools: request_tools,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            image_recovery_messages.as_deref(),
            should_consume_provider_stream,
            policy,
            iteration,
            use_native_tools.then_some(iteration_tool_specs.tool_specs.as_slice()),
            &iteration_tool_specs.known_tool_names,
            dispatch_start,
            if should_consume_provider_stream {
                native_replies
                    .as_deref()
                    .and_then(NativeReplyTrace::begin_live_reply)
            } else {
                None
            },
        );
        let ProviderCallOutcome {
            chat_result,
            attempts,
            accepted_route,
            streamed_live_deltas,
            streamed_protocol_suppressed,
            streamed_visible_text,
            live_reply_occurrence,
            image_recovery_succeeded,
        } = zeroclaw_providers::dispatch::scope_profile_effort(
            bridge_profile_effort,
            zeroclaw_providers::dispatch::scope_cron_turn(cron_turn, Box::pin(provider_call)),
        )
        .await?;
        let accepted_request_messages = if image_recovery_succeeded {
            image_recovery_messages
                .as_deref()
                .unwrap_or(&provider_request_messages)
        } else {
            &provider_request_messages
        };

        // Reliable reports its actually served candidate; direct providers
        // use the vision/post-hook identity when present, otherwise retain the
        // requested route as the accounting fallback.
        // Owned, not borrowed from `accepted_route`: the rebound `ctx` below
        // carries this pair to the end of the iteration, while `accepted_route`
        // is consumed by `commit_accepted_provider_route` partway through.
        let (served_provider, served_model) = accepted_route
            .as_ref()
            .map(|route| (route.provider_ref().to_string(), route.model().to_string()))
            .unwrap_or_else(|| {
                (
                    active_model_provider_name.to_string(),
                    provider_request_model.to_string(),
                )
            });

        // A reliable fallback can serve a DIFFERENT configured alias than the
        // one this iteration resolved limits for at dispatch time. Capacity and
        // budget are properties of the route that actually answered, so re-key
        // them through the same canonical resolver rather than reporting the
        // pre-dispatch pair against a post-dispatch identity. `AcceptedRoute`
        // deliberately carries identity only — capacity lives in config, which
        // the provider layer must not know about — so the pair is re-resolved
        // here instead of being threaded through dispatch.
        //
        // Gated on the served ROUTE differing from the dispatched one, in
        // either component. Two distinct fallback shapes reach here:
        //
        //   - `fallback` (cross-alias): the accepted route names a different
        //     configured alias, so the alias comparison catches it.
        //   - `fallback_models` (same-alias): `push_pinned_entries` builds the
        //     primary and every fallback under ONE alias, differing only in the
        //     pinned model, and `served_model()` reports that pinned model. The
        //     alias is unchanged, so only the model comparison catches it.
        //
        // The model comparison ignores a `hint:` selector. A direct call
        // through a router reports an accepted route whose `model()` is the
        // dispatch-facing wire selector, which is neither an attribution name
        // nor a valid resolver key; comparing it raw would fire on every hinted
        // call even though the route never changed. Pinned-fallback models from
        // the reliable layer are never `hint:`-prefixed, so stripping the
        // prefix keeps this branch closed for hint routing while leaving it
        // open for a real pinned-model fallback.
        let served_model_key = served_model
            .strip_prefix("hint:")
            .map(|_| provider_request_model)
            .unwrap_or(served_model.as_str());
        let served_route_changed = served_provider != active_model_provider_name
            || served_model_key != provider_request_model;
        let served_context_limits = if served_route_changed {
            resolve_context_limits_for_call(
                context_limits_resolver.as_ref(),
                config,
                agent_alias,
                &served_provider,
                served_model_key,
                active_context_limits,
            )
        } else {
            active_context_limits
        };
        // Rebind so everything downstream of acceptance — the per-call usage
        // frame, recovery arithmetic, and the terminal snapshot — reads limits
        // for the route that actually answered. A no-op when the alias did not
        // change, since `served_context_limits` is then the pair already bound.
        let ctx = base_ctx.for_route(&served_provider, served_model_key, served_context_limits);

        // Reliable providers classify this before retries and fallback. Keep
        // the turn-level guard for direct/unwrapped providers: a transport
        // success with no final text and no tool calls cannot complete a turn.
        // This runs before response-success telemetry and history mutation.
        let chat_result = chat_result.and_then(|response| {
            if policy == zeroclaw_api::model_provider::ToolRoundPolicy::Single
                && iteration_tool_specs.exceeds_single_tool_round(&response, strict_tool_parsing)
            {
                return Err(single_tool_round_error());
            }
            if response.is_semantically_empty_terminal() {
                return Err(anyhow::Error::new(
                    zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion,
                ));
            }
            Ok(response)
        });

        let (
            response_text,
            parsed_text,
            tool_calls,
            assistant_history_content,
            native_tool_calls,
            parse_issue_detected,
            parse_issue_tools,
            protocol_suppressed,
            response_streamed_live,
            reported_input_tokens,
            response_usage,
        ) = match chat_result {
            Ok(resp) => {
                let interpreted = interpret_chat_response(
                    &ctx,
                    &served_provider,
                    &served_model,
                    resp,
                    accepted_request_messages,
                    &iteration_tool_specs,
                    streamed_protocol_suppressed,
                    iteration,
                    knobs.detect_protocol_without_tools,
                )
                .await;
                (
                    interpreted.response_text,
                    interpreted.parsed_text,
                    interpreted.tool_calls,
                    interpreted.assistant_history_content,
                    interpreted.native_tool_calls,
                    interpreted.parse_issue_detected,
                    interpreted.parse_issue_tools,
                    streamed_protocol_suppressed,
                    streamed_live_deltas,
                    interpreted.input_tokens,
                    interpreted.usage,
                )
            }
            Err(e) => {
                let settlement_error =
                    crate::agent::cost::settle_interrupted_provider_attempts(&attempts)
                        .await
                        .err();
                // This iteration's attempts never reach an accepted response
                // (recovery continues with a fresh attempt vec, otherwise the
                // turn fails) — project them now so the gateway ledger stays
                // complete.
                emit_rejected_attempt_usage(ctx.event_tx, &attempts).await;
                record_llm_failure(&ctx, provider_request_model, llm_started_at, iteration, &e);
                let recovered = if settlement_error.is_none() {
                    let before = retention_layout(turn_state.history, turn_state.crumb_present);
                    let recovery = try_recover_context_overflow(
                        injected_memory_preamble,
                        turn_state.history,
                        &e,
                        iteration,
                        event_tx.as_ref(),
                        on_delta.as_ref(),
                        observer,
                        ctx.context_limits,
                        agent_alias,
                        turn_id,
                        &mut turn_state.crumb_present,
                    )
                    .await;
                    remap_replies_after_trim(
                        native_replies.as_deref_mut(),
                        before,
                        turn_state.history,
                        turn_state.crumb_present,
                    );
                    recovery
                } else {
                    ContextRecovery::NotOverflow
                };
                if recovered.recovered() {
                    continue;
                }
                // A stream that died after caller-visible output: persist the
                // partial with the interruption marker so wrappers/channels
                // can commit what the consumer already saw.
                let mut e = e;
                if let Some(interrupted) = e.downcast_mut::<outcome::StreamInterruptedAfterOutput>()
                {
                    // Prompt-only tools do not appear in the native request or
                    // stream guard. Use the iteration's full tool projection
                    // for recovery advice without changing provider exposure.
                    interrupted.check_tool_effects |= !iteration_tool_specs.tool_specs.is_empty();
                    if !interrupted.partial_text.is_empty() {
                        let msg = ChatMessage::assistant(format!(
                            "{}\n\n{}",
                            interrupted.partial_text,
                            crate::i18n::get_required_cli_string("turn-stream-interrupted")
                        ));
                        turn_state.push_dual(msg);
                    }
                }
                // Same for a user cancel after visible streamed output —
                // the pre-consolidation streaming engine committed the
                // watched partial with this exact marker.
                if let Some(cancelled) = e.downcast_ref::<outcome::StreamCancelledAfterOutput>()
                    && !cancelled.partial_text.is_empty()
                {
                    let msg = ChatMessage::assistant(format!(
                        "{}\n\n{}",
                        cancelled.partial_text,
                        crate::i18n::get_required_cli_string("turn-interrupted-by-user")
                    ));
                    turn_state.push_dual(msg);
                }
                if let Some(settlement_error) = settlement_error {
                    return Err(crate::agent::cost::with_settlement_failure(
                        e,
                        settlement_error,
                    ));
                }
                return Err(if recovered == ContextRecovery::Unrecoverable {
                    zeroclaw_api::turn_stop::tag(
                        e,
                        zeroclaw_api::turn_stop::TurnStop::fatal(
                            zeroclaw_api::turn_stop::TurnStopCode::ContextOverflow,
                            "context window exceeded and history cannot be trimmed further",
                        ),
                    )
                } else {
                    e
                });
            }
        };

        if let Some(reported) = reported_input_tokens {
            let reported_input_tokens = reported as usize;
            let context_token_budget = ctx.context_limits.context_token_budget;
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_attrs(::serde_json::json!({
                        "reported_input_tokens": reported_input_tokens,
                        "context_token_budget": context_token_budget,
                        "over_budget": context_token_budget > 0
                            && reported_input_tokens > context_token_budget,
                    })),
                "context_usage"
            );
        }

        let display_text = resolve_display_text(
            &response_text,
            &parsed_text,
            !tool_calls.is_empty(),
            !native_tool_calls.is_empty(),
        );

        // Any parser or stream-protocol guard finding rejects the transport
        // candidate, including a response that also carries native tool calls.
        if parse_issue_detected {
            let settlement = crate::agent::cost::settle_provider_attempts(&attempts, None).await;
            // Same contract as the error branch: this iteration's attempts
            // are settled but never accepted — project them before retrying
            // with a fresh vec or returning the fallback.
            emit_rejected_attempt_usage(ctx.event_tx, &attempts).await;
            // The stream normalizer drops a newline tail. Restore one break
            // before the retry or diagnostic, but leave a forwarded space alone.
            let prose = streamed_visible_text.trim_end();
            if !prose.is_empty()
                && streamed_visible_text
                    .strip_prefix(prose)
                    .is_some_and(|tail| tail.contains(['\n', '\r']))
            {
                events::emit_posthoc_turn_chunk(event_tx.as_ref(), "\n").await;
                if let Some(tx) = &on_delta {
                    let _ = tx.send(StreamDelta::Text("\n".to_string())).await;
                }
            }
            settlement.map_err(|error| {
                crate::agent::cost::with_visible_context(
                    error,
                    "provider response had malformed tool protocol",
                )
            })?;
            malformed_tool_protocol_retries += 1;
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Provider)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(serde_json::json!({
                        "channel": channel_name,
                        "model_provider": active_model_provider_name,
                        "model": active_model,
                        "trace_id": turn_id,
                        "error": "malformed internal tool protocol omitted from channel output",
                    })),
                "tool_call_parse_feedback"
            );
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Provider)
                    .with_attrs(serde_json::json!({
                    "iteration": iteration + 1,
                    "retry": malformed_tool_protocol_retries,
                    "max_retries": MAX_MALFORMED_TOOL_PROTOCOL_RETRIES,
                    "response_excerpt": truncate_with_ellipsis(
                        &scrub_credentials(
                            &crate::agent::prompt::redact_session_prompt_text_protocol_for_export(
                                &response_text,
                            ),
                        ),
                        600
                    ),
                    })),
                "tool_call_parse_feedback_details"
            );

            if protocol_suppressed {
                // Trailing whitespace is not a semantic difference: the same
                // suppressed envelope with or without a final newline is
                // still the same reply, so compare trimmed ends and store
                // the trimmed form. The delivered text is not rewritten.
                let suppressed_text = response_text.trim_end().to_string();
                if last_guard_suppressed_text.as_deref() == Some(suppressed_text.as_str()) {
                    // The guard withheld the same text twice: retrying cannot
                    // recover prose the guard keeps suppressing, so end the
                    // turn with a notice instead of another provider call.
                    let notice = crate::i18n::get_required_cli_string(
                        "cli-agent-error-protocol-guard-withheld",
                    );
                    accumulated_display_text.push_str(&notice);
                    // The notice is synthesized here, never streamed live: an
                    // event consumer that already flushed streamed prose
                    // would otherwise hide it, like the malformed fallback.
                    events::emit_posthoc_turn_chunk(event_tx.as_ref(), &notice).await;
                    if let Some(ref tx) = on_delta {
                        let _ = tx.send(StreamDelta::Text(notice.to_string())).await;
                    }
                    let msg = ChatMessage::assistant(notice.to_string());
                    turn_state.push_dual(msg);
                    return Ok(accumulated_display_text);
                }
                last_guard_suppressed_text = Some(suppressed_text);
            }

            if malformed_tool_protocol_retries <= MAX_MALFORMED_TOOL_PROTOCOL_RETRIES {
                // This is model feedback, not a tool result: malformed protocol
                // output has no valid tool_call_id to attach a role=tool message to.
                let msg = ChatMessage::user(tool_call_rejection_feedback(&parse_issue_tools));
                if crate::agent::cost::goal_operation_accounting_is_scoped() {
                    // Goal checkpoints are provider-replayable exchanges, not
                    // synthetic user rows. Keep this retry prompt in the live
                    // loop without exporting it as canonical session history.
                    turn_state.history.push(msg);
                } else {
                    turn_state.push_dual(msg);
                }
                continue;
            }

            let fallback =
                crate::i18n::get_required_cli_string("channel-runtime-malformed-tool-output");
            accumulated_display_text.push_str(&fallback);
            // The fallback is synthesized here, never streamed live, and is the
            // turn's only visible output on this exit: an event consumer that
            // already flushed streamed narration would otherwise hide the
            // TurnComplete payload. Same rationale as the max-iteration emit.
            events::emit_posthoc_turn_chunk(event_tx.as_ref(), &fallback).await;
            if let Some(ref tx) = on_delta {
                let _ = tx.send(StreamDelta::Text(fallback.to_string())).await;
            }
            let msg = ChatMessage::assistant(fallback.to_string());
            turn_state.push_dual(msg);
            return Err(outcome::MalformedToolProtocolExhausted.into());
        }

        if carries_loop_note {
            loop_note = None;
            repetition::mark_advice_delivered(repetition_guard);
        }

        // Both paths settle before response handling. A Goal operation gives
        // the complete immutable report to its accounting owner; ordinary
        // sessions retain the split settlement writer. Their non-ledger usage
        // projections stay identical.
        let settlement = if crate::agent::cost::goal_operation_accounting_is_scoped() {
            crate::agent::cost::settle_provider_attempts(
                &attempts,
                Some(attempts.len().saturating_sub(1)),
            )
            .await
        } else {
            crate::agent::cost::settle_provider_attempts(
                &attempts[..attempts.len().saturating_sub(1)],
                None,
            )
            .await
        };
        // Earlier physical leaves are rejected routing/retry work. The final
        // accepted response is projected by `record_accepted_chat_response`,
        // so only it carries accepted context-window fields.
        emit_rejected_attempt_usage(ctx.event_tx, &attempts[..attempts.len().saturating_sub(1)])
            .await;
        let accepted_attempt = accepted_route.as_ref().and_then(|_| attempts.last());
        record_accepted_chat_response(
            &ctx,
            &served_provider,
            &served_model,
            &response_text,
            &native_tool_calls,
            tool_calls.len(),
            response_usage.as_ref(),
            accepted_request_messages,
            llm_started_at,
            iteration,
            accepted_route.as_ref(),
            accepted_attempt,
        )
        .await;
        settlement?;
        crate::agent::goal_delegate::settled_step();

        // Backfill the final served route only after protocol classification
        // accepts the response.
        //
        // When a reliable fallback answered from a different alias, the whole
        // triple is rewritten here: the sink was seeded pre-dispatch with the
        // REQUESTED route, so leaving it would report the served alias against
        // the requested route's capacity. Same gate as the limit re-key above,
        // so a direct call keeps the seeded attribution pair (its accepted
        // route names the alias we dispatched to, and its `model()` is the wire
        // selector rather than an attribution name).
        if served_route_changed
            && let Some(sink) = served_route_sink.as_ref()
            && let Some(served) = sink.lock().expect("served-route sink lock").as_mut()
        {
            served.provider_name = served_provider.clone();
            // The normalized key, not the raw accepted model: the terminal
            // frame is attribution, and a `hint:` wire selector is not an
            // attribution name.
            served.model = served_model_key.to_string();
            served.context_limits = served_context_limits;
        }
        if let Some(attempt) = accepted_attempt
            .filter(|attempt| attempt.is_model_attributed() && attempt.model() != served_model)
            && let Some(sink) = served_route_sink.as_ref()
            && let Some(served) = sink
                .lock()
                .map_err(|_| anyhow::Error::msg("served-route sink lock poisoned"))?
                .as_mut()
        {
            // Provider-side fallback changes accounting identity, not the
            // configured route's context limits. Compare with the raw route so
            // a chainless `hint:` dispatch cannot replace the resolved name.
            served.model = attempt.model().to_string();
        }

        // A provider transport success is only a candidate. Commit (or clear)
        // presentation state after parsing has accepted the response, so a
        // malformed fallback completion cannot leak a stale recovery notice.
        zeroclaw_providers::dispatch::commit_accepted_provider_route(accepted_route);

        if let Some(image_state) = image_cache.as_mut() {
            if image_recovery_succeeded {
                image_state.provider_state.record_recovery(
                    image_route,
                    &recovery_submitted_image_ids,
                    &recovery_replaced_image_ids,
                );
            } else {
                image_state.provider_state.record_success(
                    image_route,
                    &submitted_image_ids,
                    &newest_user_image_ids,
                );
            }
        }

        if image_recovery_succeeded {
            let replaced_count = recovery_replaced_image_ids.len().to_string();
            let replaced_count_plural = if recovery_replaced_image_ids.len() == 1 {
                "one"
            } else {
                "other"
            };
            let notice = crate::i18n::get_required_cli_string_with_args(
                "turn-provider-images-quarantined",
                &[
                    ("count", replaced_count.as_str()),
                    ("count_plural", replaced_count_plural),
                ],
            );
            accumulated_display_text.push_str(&notice);
            accumulated_display_text.push_str("\n\n");
            events::emit_posthoc_turn_chunk(event_tx.as_ref(), &format!("{notice}\n\n")).await;
            if let Some(ref tx) = on_delta {
                let _ = tx.send(StreamDelta::Text(format!("{notice}\n\n"))).await;
            }
        }

        if tool_calls.is_empty() {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "model": active_model,
                        "iteration": iteration + 1,
                        "text": scrub_credentials(&display_text),
                        "trace_id": turn_id,
                    })),
                "turn_final_response"
            );
            // No tool calls — this is the final response.
            let exact_reply_chunk = !protocol_suppressed && display_text == response_text;
            let whole_reply = accumulated_display_text.is_empty() && exact_reply_chunk;
            accumulated_display_text.push_str(&display_text);

            // If text wasn't streamed live, send it now post-hoc. Gated on
            // event_tx independently of on_delta (never nested — §8.4).
            let posthoc =
                !response_streamed_live && !protocol_suppressed && !display_text.trim().is_empty();
            if posthoc && exact_reply_chunk && on_delta.is_none() && native_replies.is_some() {
                // Native Chat has no fallible channel post-hoc stream here.
                // Bind the exact canonical row before exposing its chunk.
                let occurrence = turn_state.push_terminal_reply(
                    response_text,
                    whole_reply,
                    native_replies.as_deref_mut(),
                    None,
                );
                events::emit_posthoc_turn_chunk_with_occurrence(
                    event_tx.as_ref(),
                    &display_text,
                    occurrence,
                )
                .await;
            } else {
                if posthoc {
                    events::emit_posthoc_turn_chunk(event_tx.as_ref(), &display_text).await;
                    if let Some(ref tx) = on_delta {
                        events::stream_text_posthoc_chunks(
                            tx,
                            &display_text,
                            ctx.dispatch_cancellation_token(),
                        )
                        .await?;
                    }
                }
                let _ = turn_state.push_terminal_reply(
                    response_text,
                    whole_reply,
                    native_replies.as_deref_mut(),
                    live_reply_occurrence.filter(|_| exact_reply_chunk),
                );
            }
            // Compaction runs whether or not the provider reported usage: its
            // own estimate decides the trigger when the measurement is absent.
            let compaction = if let Some(settings) = knobs.summary_compaction {
                Box::pin(summary_compaction::compact_after_turn(
                    settings,
                    &ResolvedModelAccess {
                        model_provider,
                        provider_name,
                        model,
                        dispatch_model,
                        temperature,
                    },
                    turn_state.history,
                    config.is_none_or(|c| c.channels.session_prompts_enabled),
                    &mut turn_state.crumb_present,
                    injected_memory_preamble,
                    reported_input_tokens.map(|reported| reported as usize),
                    tool_schema_tokens,
                    ctx.context_limits,
                    cancellation_token.as_ref(),
                    on_delta.as_ref(),
                    event_tx.as_ref(),
                    observer,
                    agent_alias,
                    turn_id,
                ))
                .await
                .map(|_| ())
            } else {
                Ok(())
            };
            if let Some(reported) = reported_input_tokens {
                // Terminal response: no next request will be dispatched, so no
                // hook reserve is carried — enforcement never executes a
                // modifying `before_llm_call` hook merely to estimate a request
                // that will never be sent.
                Box::pin(enforce_reported_budget(
                    injected_memory_preamble,
                    turn_state.history,
                    reported as usize,
                    reported_population_estimated,
                    tool_schema_tokens,
                    ctx.context_limits.context_token_budget,
                    event_tx.as_ref(),
                    observer,
                    agent_alias,
                    turn_id,
                    ImagePreparationPolicy::for_turn(multimodal_config, config),
                    degrade_strip_images,
                    image_cache.as_mut().map(|state| &mut *state.cache),
                    use_native_tools,
                    0,
                    &mut turn_state.crumb_present,
                    ToolContextRetention {
                        keep_prior_turns: keep_tool_context_turns,
                        known_tools: &known_tool_names,
                    },
                    native_replies.as_deref_mut(),
                ))
                .await;
            }
            *history_has_trim_breadcrumb = turn_state.crumb_present;
            compaction?;
            return Ok(accumulated_display_text);
        }

        // Relay only the portion of narration the live stream did not already
        // deliver: re-sending the whole thing duplicates it.
        let mut narration_newline_sent = false;
        if !display_text.is_empty() {
            let remainder = unforwarded_narration(&display_text, &streamed_visible_text).trim_end();
            // Send any unforwarded remainder as a post-hoc Chunk, even when an
            // earlier prefix streamed live. Gated on event_tx independently of
            // on_delta (never nested — §8.4). The native-tool-calls condition
            // is parity with the on_delta relay below: text-parsed tool calls
            // have their markup stripped from display, so only native
            // providers carry separable narration. Loosen both together if a
            // parsed-tool provider is ever shown to leave visible narration.
            emit_unforwarded_native_narration(
                event_tx.as_ref(),
                remainder,
                protocol_suppressed,
                !native_tool_calls.is_empty(),
            )
            .await;
            // `protocol_suppressed` withholds from the suppressed candidate onward; the prose
            // ahead of it is already delivered, and the empty-remainder skip below handles the guard-passed case where the live stream already forwarded every byte.
            if !native_tool_calls.is_empty()
                && !protocol_suppressed
                && !remainder.is_empty()
                && let Some(ref tx) = on_delta
            {
                let mut narration = remainder.to_string();
                if !narration.ends_with('\n') {
                    narration.push('\n');
                }
                narration_newline_sent = true;
                let _ = tx.send(StreamDelta::Text(narration)).await;
            }
            if !silent {
                eprint!("{display_text}");
                let _ = std::io::stderr().flush();
            }
        }

        // Close the visible narration before the tool events. This sits
        // after the relay so it also covers post-hoc text, and after
        // `interpret_chat_response` so it covers native and text-parsed calls.
        // This newline is framing, not model output: it is deliberately kept
        // out of `forwarded_visible_text`, whose raw prefix feeds
        // `unforwarded_narration` and must stay exactly what the model sent.
        // Only narration that was actually shown is closed: text-protocol
        // markup residue is withheld, so it has no line to terminate.
        let narration_was_shown = !streamed_visible_text.trim().is_empty()
            || (!protocol_suppressed
                && !native_tool_calls.is_empty()
                && !display_text.trim().is_empty());
        if !tool_calls.is_empty() && narration_was_shown {
            if let Some(ref tx) = event_tx {
                let _ = tx
                    .send(TurnEvent::Chunk {
                        delta: "\n".to_string(),
                    })
                    .await;
            }
            if let Some(ref tx) = on_delta
                && !narration_newline_sent
            {
                let _ = tx.send(StreamDelta::Text("\n".to_string())).await;
            }
        }

        // ── Progress: LLM responded ─────────────────────────────
        // Emitted AFTER the narration relay above. The narration boundary and
        // optional status line are separate events: suppressing status text
        // must not move the completed pre-tool narration to a later boundary
        // on multi_message channels.
        if let Some(ref tx) = on_delta {
            let _ = tx.send(StreamDelta::NarrationBoundary).await;
            if let Some(status) = progress::render_tool_round_status(
                knobs.tool_status_mode,
                iteration,
                tool_calls.len(),
                llm_started_at.elapsed().as_secs(),
            ) {
                let _ = tx.send(StreamDelta::Status(status)).await;
            }
        }

        let phase_before_preparation = *goal_phase;
        if let Some(phase) = goal_phase.as_mut() {
            phase.validate(
                goal_tool_call_identity_valid(&tool_calls, &native_tool_calls),
                "requested native tool identity is blank, duplicated, or mismatched",
            )?;
            // A pause cannot excuse a malformed response. Leave the prior
            // phase closed if no preparation will start.
            crate::agent::goal_delegate::before_next_step().await?;
            phase.open();
        }

        // A cancel that lands while a call waits for approval ends preparation
        // before anything ran. Preparation has already abandoned its hook
        // contexts and hands back the results it had settled (for example an
        // operator denial), so the round continues below as an interrupted
        // batch: settled calls keep their result, every other call gets the
        // interrupted result, and the round is still recorded, keeping each
        // tool call paired with a result.
        let mut cancelled_in_preparation = false;
        let PreparedToolCalls {
            preflight_loop_stopped,
            mut ordered_results,
            mut executable_indices,
            mut executable_calls,
            mut hook_contexts,
            mut stream_calls,
        } = match prepare_tool_calls(
            &ctx,
            tools_registry,
            activated_tools,
            excluded_tools,
            &tool_calls,
            &mut seen_tool_signatures,
            &mut prompt_approval_tool_signatures,
            iteration,
            knobs.dedup_enabled,
            Some(&loop_detector),
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(aborted) if is_tool_loop_cancelled(&aborted.error) => {
                cancelled_in_preparation = true;
                PreparedToolCalls {
                    ordered_results: aborted.ordered_results,
                    preflight_loop_stopped: false,
                    executable_indices: Vec::new(),
                    executable_calls: Vec::new(),
                    hook_contexts: Vec::new(),
                    stream_calls: Vec::new(),
                }
            }
            Err(aborted)
                if root_goal_turn()
                    && phase_before_preparation.is_some_and(GoalToolPhase::clean)
                    && zeroclaw_api::turn_stop::turn_stop(&aborted.error).is_some_and(|stop| {
                        stop.code == zeroclaw_api::turn_stop::TurnStopCode::PromptRequiredRepeat
                    }) =>
            {
                // The preparation branch abandoned every prepared executable
                // slot; nothing in this batch reached tool dispatch.
                *goal_phase = phase_before_preparation;
                return Err(zeroclaw_goal::control::GoalLocalStop::new(
                    zeroclaw_goal::control::GoalLocalStopKind::PendingToolApproval,
                    aborted.error,
                )
                .into());
            }
            Err(aborted) => return Err(aborted.error),
        };

        let mut expected_result_identities = None;
        if let Some(phase) = goal_phase.as_mut() {
            let mut indices = HashSet::new();
            let mut prepared_ids = HashSet::new();
            let valid = executable_indices.len() == executable_calls.len()
                && executable_indices.windows(2).all(|pair| pair[0] < pair[1])
                && stream_calls.len() == executable_calls.len()
                && ordered_results.len() == tool_calls.len()
                && executable_indices
                    .iter()
                    .zip(&executable_calls)
                    .all(|(idx, call)| {
                        indices.insert(*idx)
                            && tool_calls.get(*idx).is_some_and(|original| {
                                original
                                    .tool_call_id
                                    .as_ref()
                                    .is_none_or(|id| call.tool_call_id.as_ref() == Some(id))
                                    && call.tool_call_id.as_deref().is_some_and(|id| {
                                        !id.trim().is_empty() && prepared_ids.insert(id)
                                    })
                                    && ordered_results[*idx].is_none()
                            })
                    });
            if let Err(error) =
                phase.validate(valid, "prepared tool slots lost their bound identity")
            {
                call_prep::abandon_unexecuted_prepared_contexts(
                    &ctx,
                    &executable_indices,
                    &executable_calls,
                    &hook_contexts,
                    &[],
                )
                .await;
                return Err(error);
            }
            // Preparation owns rewrite/denial identities and generated IDs for
            // id-less protocols. Bind those actual facts to the original slot;
            // never infer them later from flat provider history or only the
            // executable subset retained by repetition recovery below.
            let mut identities: Vec<_> = tool_calls
                .iter()
                .map(|call| (call.name.clone(), call.tool_call_id.clone()))
                .collect();
            let mut prepared_results_valid = true;
            for (idx, result) in ordered_results.iter().enumerate() {
                if let Some((name, id, _)) = result {
                    prepared_results_valid &=
                        !name.trim().is_empty() && *id == tool_calls[idx].tool_call_id;
                    identities[idx] = (name.clone(), id.clone());
                } else {
                    prepared_results_valid &= indices.contains(&idx);
                }
            }
            if let Err(error) = phase.validate(
                prepared_results_valid,
                "prepared slot lost its result or execution identity",
            ) {
                call_prep::abandon_unexecuted_prepared_contexts(
                    &ctx,
                    &executable_indices,
                    &executable_calls,
                    &hook_contexts,
                    &[],
                )
                .await;
                return Err(error);
            }
            for (idx, call) in executable_indices.iter().zip(&executable_calls) {
                identities[*idx] = (call.name.clone(), call.tool_call_id.clone());
            }
            expected_result_identities = Some(identities);
        }

        // Hooks and approvals have resolved the effective call. Admit one
        // recovery dispatch for the warned identity; record the remaining
        // identical requests as synthetic pairs rather than executing them.
        if let Some(warned_call) = warned_call {
            let mut recovery_admitted = false;
            let dispatch = ToolDispatchContext {
                tools_registry,
                activated_tools,
                excluded_tools,
                model_switch_callback: model_switch_callback.as_ref(),
                approval: ctx.approval,
                interactive_authorization: false,
            };
            let mut retained_indices = Vec::new();
            let mut retained_calls = Vec::new();
            let mut retained_stream_calls = Vec::new();
            let mut retained_hook_contexts = Vec::new();
            for (((call_idx, call), stream_call), hook_context) in executable_indices
                .drain(..)
                .zip(executable_calls.drain(..))
                .zip(stream_calls.drain(..))
                .zip(hook_contexts.drain(..))
            {
                let recovery =
                    crate::agent::tool_execution::dispatch_tool_name(&call.name, dispatch)
                        .is_some_and(|name| {
                            repetition::call_signature(&name, &call.arguments) == warned_call
                        });
                if recovery && recovery_admitted {
                    call_prep::abandon_unexecuted_prepared_contexts(
                        &ctx,
                        &[call_idx],
                        std::slice::from_ref(&call),
                        std::slice::from_ref(&hook_context),
                        &[],
                    )
                    .await;
                    let outcome = crate::agent::tool_execution::ToolExecutionOutcome {
                        output: crate::i18n::get_required_cli_string(
                            "turn-repeated-failure-retry-skipped",
                        ),
                        output_data: None,
                        success: false,
                        error_reason: None,
                        terminal_error: None,
                        duration: std::time::Duration::ZERO,
                        receipt: None,
                        attachments: Vec::new(),
                    };
                    // Recovery skips use the same private-tool presentation
                    // boundary as dispatch: synthetic cards must not expose
                    // approved attachment arguments either.
                    if !crate::agent::tool_execution::is_sensitive_session_prompt_tool(&call.name)
                        && let Some(tx) = ctx.event_tx
                    {
                        events::emit_tool_call_pair(tx, &call, &outcome).await;
                    }
                    if let (Some(tx), Some(stream_call)) = (ctx.on_delta, stream_call) {
                        let _ = tx
                            .send(StreamDelta::ToolComplete {
                                tool: call.name.clone(),
                                arguments: stream_call.arguments,
                                tool_provenance: stream_call.tool_provenance,
                                secs: 0,
                                success: false,
                                error: Some(outcome.output.clone()),
                            })
                            .await;
                    }
                    ordered_results[call_idx] = Some((call.name, call.tool_call_id, outcome));
                } else {
                    recovery_admitted |= recovery;
                    retained_indices.push(call_idx);
                    retained_calls.push(call);
                    retained_stream_calls.push(stream_call);
                    retained_hook_contexts.push(hook_context);
                }
            }
            executable_indices = retained_indices;
            executable_calls = retained_calls;
            stream_calls = retained_stream_calls;
            hook_contexts = retained_hook_contexts;
        }

        // Hooks and preparation may rewrite tool names or arguments. Decide
        // parallel eligibility from the final executable calls so policy is
        // applied to what the runtime will actually dispatch.
        let allow_parallel_execution = parallel_tools
            && !crate::goal_accounting::GoalForegroundContext::is_participating()
            && should_execute_tools_in_parallel(&executable_calls, approval);

        // Persist the Goal-only pairing marker after preparation has proved
        // there is real work to dispatch, but before any tool can begin an
        // external effect. Ordinary tool batches receive `None` and retain
        // their current parallel execution behavior.
        let deadline_before_dispatch =
            crate::goal_accounting::GoalForegroundContext::root_deadline_elapsed();
        let batch_admission = if deadline_before_dispatch {
            Ok(None)
        } else {
            zeroclaw_goal::tool_pairing::admit_goal_tool_batch(executable_calls.len()).await
        };
        let pending_goal_tool_batch = match batch_admission {
            Ok(batch) => batch,
            Err(error) => {
                // Admission refused the batch before any tool started, so
                // every prepared executable context is abandoned once, as
                // when the batch fails outright, and the error is returned
                // unchanged.
                call_prep::abandon_unexecuted_prepared_contexts(
                    &ctx,
                    &executable_indices,
                    &executable_calls,
                    &hook_contexts,
                    &[],
                )
                .await;
                // A typed lifecycle fence here proves no tool in this batch
                // was admitted. The abandoned preparation cannot leave an
                // unpaired executed tool use in the parent transcript.
                if error
                    .downcast_ref::<zeroclaw_goal::accounting::GoalOperationFenced>()
                    .is_some()
                    && let Some(phase) = goal_phase.as_mut()
                {
                    phase.close();
                }
                return Err(error);
            }
        };

        let mut sequential_loop_guard = crate::agent::tool_execution::SequentialLoopGuard {
            detector: loop_detector.clone(),
            ignore_tools: pacing.loop_ignore_tools.clone(),
            refused: false,
        };
        let live_sop_queue = crate::ports::sop::new_live_action_queue();
        // Even a refused or skipped call has a tool-result transcript that
        // must be preserved before a later budget pause can be resumed.
        if !tool_calls.is_empty() {
            goal_tool_batch_started.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let execution = crate::ports::sop::scope_live_action_queue(live_sop_queue.clone(), async {
            if allow_parallel_execution && executable_calls.len() > 1 {
                let meta = ctx.meta();
                let dispatch = ToolDispatchContext {
                    tools_registry,
                    activated_tools,
                    excluded_tools,
                    model_switch_callback: model_switch_callback.as_ref(),
                    approval: ctx.approval,
                    interactive_authorization: crate::tools::scoped::sign_in_interactive(
                        live_sop_interactive,
                    ),
                };
                execute_tools_parallel(
                    &executable_calls,
                    dispatch,
                    &meta,
                    observer,
                    cancellation_token.as_ref(),
                    receipt_generator,
                    ctx.event_tx,
                    max_tool_result_chars,
                )
                .await
            } else {
                let meta = ctx.meta();
                let dispatch = ToolDispatchContext {
                    tools_registry,
                    activated_tools,
                    excluded_tools,
                    model_switch_callback: model_switch_callback.as_ref(),
                    approval: ctx.approval,
                    interactive_authorization: crate::tools::scoped::sign_in_interactive(
                        live_sop_interactive,
                    ),
                };
                execute_tools_sequential(
                    &executable_calls,
                    dispatch,
                    &meta,
                    observer,
                    cancellation_token.as_ref(),
                    receipt_generator,
                    ctx.event_tx,
                    ctx.on_delta
                        .filter(|_| {
                            crate::goal_accounting::GoalForegroundContext::is_participating()
                        })
                        .map(|tx| (tx, stream_calls.as_slice())),
                    max_tool_result_chars,
                    Some(&mut sequential_loop_guard),
                )
                .await
            }
        });
        let execution = scope_model_switch_provider_allowlist(
            knobs.provider_attempt_allowlist.clone(),
            execution,
        );
        let execution_result = if cancelled_in_preparation {
            drop(execution);
            Ok(Vec::new())
        } else if deadline_before_dispatch {
            drop(execution);
            // Preserve the prepared slots for ordinary interrupted-result
            // pairing even though the deadline prevented batch admission.
            Ok((0..executable_calls.len()).map(|_| None).collect())
        } else {
            match shared_budget.clone() {
                Some(budget) => ExecutionTreeBudget::scope(budget, Box::pin(execution)).await,
                None => execution.await,
            }
        };
        let preflight_loop_stopped = preflight_loop_stopped || sequential_loop_guard.refused;
        let executed_slots = match execution_result {
            Ok(slots) => slots,
            Err(e) if is_tool_loop_cancelled(&e) => {
                (0..executable_calls.len()).map(|_| None).collect()
            }
            Err(e) => {
                // The batch failed outright: no executable context reached
                // post-execution handling, so every one is abandoned before
                // the turn aborts.
                call_prep::abandon_unexecuted_prepared_contexts(
                    &ctx,
                    &executable_indices,
                    &executable_calls,
                    &hook_contexts,
                    &[],
                )
                .await;
                return Err(stop_goal_batch_with_queued_actions(
                    &live_sop_queue,
                    *goal_phase,
                    e,
                ));
            }
        };

        let execution_cardinality_valid = executed_slots.len() == executable_calls.len();
        if !execution_cardinality_valid && let Some(phase) = goal_phase.as_mut() {
            *phase = GoalToolPhase::Invalid;
        }
        let requested_input = zeroclaw_goal::child_fence::pending_input();
        let interrupted_batch = cancelled_in_preparation
            || executed_slots.iter().any(Option::is_none)
            || !execution_cardinality_valid;

        let mut executed_completed_indices: Vec<usize> = Vec::new();
        let mut executed_completed_calls = Vec::new();
        let mut executed_completed_hook_contexts = Vec::new();
        let mut executed_completed_stream_calls = Vec::new();
        let mut executed_completed_outcomes = Vec::new();
        let mut paired_successes = 0;
        let mut paired_failures = 0;
        for (slot, (((call_idx, call), stream_call), hook_context)) in
            executed_slots.into_iter().zip(
                executable_indices
                    .iter()
                    .copied()
                    .zip(executable_calls.iter())
                    .zip(stream_calls)
                    .zip(hook_contexts.iter()),
            )
        {
            if let Some(completed) = slot {
                if completed.executed_tool_name.is_some() {
                    if completed.outcome.success {
                        paired_successes += 1;
                    } else {
                        paired_failures += 1;
                    }
                }
                executed_completed_indices.push(call_idx);
                executed_completed_calls.push(call.clone());
                executed_completed_hook_contexts.push(hook_context.clone());
                executed_completed_stream_calls.push(stream_call);
                executed_completed_outcomes.push(completed);
            }
        }

        // Third elicitation telemetry event: the hinted tool was
        // actually called this turn. Invocation-only — it correlates the
        // hint with the call and deliberately claims nothing about the
        // tool's own result (that is `tool_call_result`'s job), so the
        // outcome stays Unknown even for a successful execution. Emitted at
        // most once per turn; tool names only, never message text.
        if let Some(hinted) = &hinted_tool
            && !hint_call_recorded
            && executed_completed_calls.iter().any(|c| c.name == *hinted)
        {
            hint_call_recorded = true;
            elicitation::record_hint_call(turn_id);
            ::zeroclaw_log::record!(
                INFO,
                elicitation::hinted_call_event(hinted, iteration + 1, turn_id),
                "tool_called_after_hint"
            );
        }

        let repetition_disposition = if let Some(guard) = repetition_guard.filter(|_| {
            pacing.loop_detection_enabled
                && !interrupted_batch
                && requested_input.is_none()
                && executed_completed_outcomes
                    .iter()
                    .all(|slot| slot.outcome.terminal_error.is_none())
        }) {
            let mut guard = guard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let disposition = guard.observe_round(
                &executed_completed_calls,
                &executed_completed_outcomes,
                &loop_ignore_tools,
                pacing.loop_detection_max_repeats,
            );
            warned_call = guard.recovery_call_hash();
            loop_note = history_window::join_loop_notes(guard.undelivered_advice());
            disposition
        } else {
            repetition::RepetitionDisposition::default()
        };

        // Executor provenance distinguishes actual dispatches from approval,
        // deduplication and recovery skips. Keep the prepared arguments.
        let mut detection_calls = vec![None; tool_calls.len()];
        for ((index, call), completed) in executed_completed_indices
            .iter()
            .zip(&executed_completed_calls)
            .zip(&executed_completed_outcomes)
        {
            if let Some(name) = &completed.executed_tool_name {
                let mut actual = call.clone();
                actual.name = name.clone();
                detection_calls[*index] = Some(actual);
            }
        }

        let completed_metadata = post_exec::store_executed_outcomes(
            &executed_completed_indices,
            &executed_completed_calls,
            executed_completed_outcomes,
            &mut ordered_results,
        );
        let child_terminal_error = ordered_results
            .iter()
            .flatten()
            .find_map(|(_, _, outcome)| outcome.terminal_error.as_ref());
        let stopped_delegate = child_terminal_error.is_some_and(|error| {
            zeroclaw_goal::accounting::GoalOperationFenced::is_delegate_pause(error)
                || crate::agent::goal_delegate::StoppedNotice::from_error(error).is_some()
        });
        let had_child_terminal_error = child_terminal_error.is_some();
        if interrupted_batch {
            for (idx, call) in tool_calls.iter().enumerate() {
                if ordered_results[idx].is_none() {
                    if let Some(phase) = goal_phase.as_mut() {
                        // A synthetic interrupted result is owned only by an
                        // unexecuted tail, never a lost executed/denied result.
                        if !executable_indices.contains(&idx)
                            || executed_completed_indices.contains(&idx)
                        {
                            *phase = GoalToolPhase::Invalid;
                        }
                    }
                    if let Some(identities) = expected_result_identities.as_mut() {
                        identities[idx] = (call.name.clone(), call.tool_call_id.clone());
                    }
                    ordered_results[idx] = Some((
                        call.name.clone(),
                        call.tool_call_id.clone(),
                        crate::agent::tool_execution::ToolExecutionOutcome {
                            output: crate::i18n::get_required_cli_string(
                                "turn-tool-interrupted-before-result",
                            ),
                            attachments: Vec::new(),
                            success: false,
                            error_reason: None,
                            terminal_error: None,
                            duration: std::time::Duration::ZERO,
                            receipt: None,
                            output_data: None,
                        },
                    ));
                }
            }
        }

        let admitted_goal_batch = pending_goal_tool_batch.is_some();
        let mut local_repetition_stop = None;
        let collection = (|| -> Result<_> {
            if let Some(phase) = goal_phase.as_mut() {
                phase.validate(
                    execution_cardinality_valid
                        && expected_result_identities
                            .as_ref()
                            .is_some_and(|identities| {
                                goal_result_identity_valid(identities, &ordered_results)
                            }),
                    "completed tool slots are missing, duplicated, reordered, or mismatched",
                )?;
            }

            let mut collected = collect_tool_results(
                &ordered_results,
                &detection_calls,
                &mut loop_detector,
                &loop_ignore_tools,
                max_tool_result_chars,
                collected_receipts,
                active_model,
                iteration,
                turn_id,
            )?;
            if let Some(phase) = goal_phase.as_mut() {
                phase.validate(
                    expected_result_identities
                        .as_ref()
                        .is_some_and(|identities| {
                            collected.individual_results.len() == identities.len()
                                && collected
                                    .individual_results
                                    .iter()
                                    .zip(identities)
                                    .all(|(result, (_, id))| result.tool_call_id == *id)
                        }),
                    "collected tool results lost their bound identity",
                )?;
            }

            if collected.loop_stop.is_none() && preflight_loop_stopped {
                collected.loop_stop = Some(zeroclaw_api::turn_stop::TurnStop::close_out(
                    zeroclaw_api::turn_stop::TurnStopCode::LoopDetector,
                    "Repeated tool call refused before dispatch",
                ));
            }
            if !interrupted_batch
                && requested_input.is_none()
                && collected.loop_stop.is_none()
                && !had_child_terminal_error
                && repetition_guard.is_none()
                && let Err(error) = check_identical_output_abort(
                    &collected.detection_relevant_output,
                    loop_started_at,
                    pacing,
                    &mut consecutive_identical_outputs,
                    &mut last_tool_output_hash,
                    active_model,
                    iteration,
                    turn_id,
                )
            {
                if root_goal_turn() && goal_phase.is_some() {
                    local_repetition_stop = Some(error);
                } else {
                    return Err(error);
                }
            }
            Ok(collected)
        })();

        let paired_rows_start = turn_state.history.len();
        if let Ok(collected) = &collection {
            loop_note = history_window::join_loop_notes(
                loop_note
                    .take()
                    .into_iter()
                    .chain(collected.loop_notes.iter().cloned()),
            );
            turn_state.append_tool_round(
                assistant_history_content,
                &native_tool_calls,
                &collected.individual_results,
                &collected.tool_results,
                use_native_tools,
            );
            if let Some(phase) = goal_phase.as_mut() {
                phase.close();
            }
        }

        // Record executed calls even when a detector stops the turn.
        record_executed_outcomes(
            &ctx,
            &executed_completed_indices,
            &executed_completed_calls,
            &executed_completed_hook_contexts,
            &executed_completed_stream_calls,
            &completed_metadata,
            &ordered_results,
            iteration,
        )
        .await;
        if interrupted_batch {
            // Completed calls already received their after hook; every other
            // executable context of the batch was interrupted before
            // post-execution handling and gets exactly one abandonment.
            call_prep::abandon_unexecuted_prepared_contexts(
                &ctx,
                &executable_indices,
                &executable_calls,
                &hook_contexts,
                &executed_completed_indices,
            )
            .await;
            // Close pending cards only for executable calls whose terminal
            // ToolResult was never emitted by the executor. A parallel call that
            // completed before the cancellation already emitted its real result;
            // re-emitting here would flip its card from completed to interrupted.
            // A sequential Goal question stops before any trailing card opens.
            if !stopped_delegate
                && requested_input.is_none()
                && let Some(tx) = ctx.event_tx
            {
                let completed: std::collections::HashSet<usize> =
                    executed_completed_indices.iter().copied().collect();
                for (call_idx, call) in executable_indices.iter().zip(executable_calls.iter()) {
                    if completed.contains(call_idx) {
                        continue;
                    }
                    let call_id = events::resolve_tool_call_id(call);
                    let interrupted = crate::agent::tool_execution::ToolExecutionOutcome {
                        output: crate::i18n::get_required_cli_string(
                            "turn-tool-interrupted-before-result",
                        ),
                        attachments: Vec::new(),
                        success: false,
                        error_reason: None,
                        terminal_error: None,
                        duration: std::time::Duration::ZERO,
                        receipt: None,
                        output_data: None,
                    };
                    events::emit_tool_result(tx, &call_id, &call.name, &interrupted).await;
                }
            }
        }

        let child_terminal_error = ordered_results
            .iter_mut()
            .flatten()
            .find_map(|(_, _, outcome)| outcome.terminal_error.take())
            .map(|error| {
                if stopped_delegate {
                    zeroclaw_goal::accounting::GoalOperationFenced::DELEGATE_PAUSED.into()
                } else {
                    error
                }
            });
        let loop_stop = match collection {
            Ok(results) => results.loop_stop,
            Err(error) => {
                let error = match child_terminal_error {
                    Some(primary) => primary.context(format!("{error:#}")),
                    None => error,
                };
                return Err(stop_goal_batch_with_queued_actions(
                    &live_sop_queue,
                    *goal_phase,
                    error,
                ));
            }
        };

        let loop_stopped = loop_stop.is_some();

        if let Some(batch) = pending_goal_tool_batch {
            if let Err(error) = batch.settle() {
                let pending = std::collections::VecDeque::from(
                    crate::ports::sop::drain_live_actions(&live_sop_queue),
                );
                return Err(stop_goal_live_sop_actions(None, &pending, error));
            }
            crate::agent::goal_delegate::paired_tools(paired_successes, paired_failures);
        }

        if root_goal_turn() && goal_phase.is_some_and(GoalToolPhase::clean) {
            let rows = &turn_state.history[paired_rows_start..];
            if stopped_delegate {
                zeroclaw_goal::control::record_stopped_delegate_checkpoint_rows(rows);
            } else {
                zeroclaw_goal::control::record_goal_parent_checkpoint_rows(rows);
            }
        }
        let root_deadline_elapsed =
            crate::goal_accounting::GoalForegroundContext::root_deadline_elapsed();
        // Return the owned child error after pairing the completed prefix.
        // Recognize a clean parent deadline only here, where the real child
        // result has been staged for the checkpoint rather than synthesized.
        if let Some(error) = child_terminal_error {
            if !crate::goal_accounting::GoalForegroundContext::is_participating() {
                return Err(error);
            }
            let pending = std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(
                &live_sop_queue,
            ));
            if root_deadline_elapsed
                && dispatch_drains_goal_root_stop
                && cancellation_token
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled())
                && goal_phase.is_some_and(GoalToolPhase::clean)
                && pending.is_empty()
                && is_direct_goal_child_cancellation(&error)
            {
                return Err(ToolLoopCancelled.into());
            }
            if root_goal_turn()
                && admitted_goal_batch
                && goal_phase.is_some_and(GoalToolPhase::clean)
                && !crate::ports::sop::step_capture_active()
                && !root_deadline_elapsed
                && !cancellation_token
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled())
                && pending.is_empty()
                && let Some(stop) = direct_goal_child_loop_stop(&error)
            {
                return Err(zeroclaw_goal::control::GoalLocalStop::new(
                    zeroclaw_goal::control::GoalLocalStopKind::ToolRepetition,
                    stop.clone().into(),
                )
                .into());
            }
            return Err(stop_goal_live_sop_actions(None, &pending, error));
        }
        if root_deadline_elapsed {
            let pending = std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(
                &live_sop_queue,
            ));
            if !pending.is_empty() {
                // Queued SOP work cannot run past the root deadline, and its
                // cleanup is not recoverable from the paired tool rows alone.
                zeroclaw_goal::control::invalidate_goal_parent_checkpoint();
                return Err(stop_goal_live_sop_actions(
                    None,
                    &pending,
                    ToolLoopCancelled.into(),
                ));
            }
        }
        if !root_deadline_elapsed
            && !cancellation_token
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
            && crate::agent::goal_delegate::stopping().await?
        {
            let pending = std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(
                &live_sop_queue,
            ));
            return Err(stop_goal_live_sop_actions(
                None,
                &pending,
                zeroclaw_goal::accounting::GoalOperationFenced::NOT_RUNNING.into(),
            ));
        }
        if let Some(request) = requested_input {
            // Finish queued work through its owner, without driving another
            // step. A settlement failure is not a successful input pause.
            let pending = std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(
                &live_sop_queue,
            ));
            let diagnostics =
                crate::ports::sop::sop_port().settle_goal_live_actions(None, &pending);
            if !diagnostics.is_empty() {
                zeroclaw_goal::control::invalidate_goal_parent_checkpoint();
                return Err(attach_goal_sop_cleanup_diagnostics(
                    anyhow::Error::msg("Failed to settle SOP actions before requesting Goal input"),
                    diagnostics,
                ));
            }
            if root_deadline_elapsed
                || cancellation_token
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled())
            {
                return Err(ToolLoopCancelled.into());
            }
            let question = request.render(&crate::i18n::get_required_cli_string(
                "goal-mode-input-heading",
            ));
            // Native Chat binds the chunk to its canonical row. Matrix
            // finalizes the draft with the complete guarded reply; adding a
            // text delta would append the question to prior tool narration.
            let occurrence = turn_state.push_terminal_reply(
                question.clone(),
                true,
                native_replies.as_deref_mut(),
                None,
            );
            events::emit_posthoc_turn_chunk_with_occurrence(
                event_tx.as_ref(),
                &question,
                occurrence,
            )
            .await;
            *history_has_trim_breadcrumb = turn_state.crumb_present;
            return Ok(question);
        }
        if interrupted_batch || root_deadline_elapsed {
            return Err(ToolLoopCancelled.into());
        }

        if (loop_stopped || local_repetition_stop.is_some())
            && crate::goal_accounting::GoalForegroundContext::is_participating()
            && cancellation_token
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
        {
            let pending = std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(
                &live_sop_queue,
            ));
            return Err(stop_goal_live_sop_actions(
                None,
                &pending,
                ToolLoopCancelled.into(),
            ));
        }

        if let Some(stop) =
            loop_stop.filter(|_| crate::goal_accounting::GoalForegroundContext::is_participating())
        {
            let pending = std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(
                &live_sop_queue,
            ));
            if !pending.is_empty() {
                return Err(stop_goal_live_sop_actions(None, &pending, stop.into()));
            }
            if !goal_phase.is_some_and(GoalToolPhase::clean)
                || !(admitted_goal_batch || preflight_loop_stopped)
                || crate::ports::sop::step_capture_active()
            {
                return Err(stop.into());
            }
            if root_goal_turn() {
                return Err(zeroclaw_goal::control::GoalLocalStop::new(
                    zeroclaw_goal::control::GoalLocalStopKind::ToolRepetition,
                    stop.into(),
                )
                .into());
            }
            return Err(PairedGoalChildLoopStop(stop).into());
        }

        if let Some(error) = local_repetition_stop {
            let pending = std::collections::VecDeque::from(crate::ports::sop::drain_live_actions(
                &live_sop_queue,
            ));
            if !pending.is_empty() {
                return Err(stop_goal_live_sop_actions(None, &pending, error));
            }
            return Err(zeroclaw_goal::control::GoalLocalStop::new(
                zeroclaw_goal::control::GoalLocalStopKind::ToolRepetition,
                error,
            )
            .into());
        }

        let mut closeout_reply = None;
        if let Some(key) = repetition_disposition.message_key {
            if cancellation_token
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
            {
                return Err(ToolLoopCancelled.into());
            }
            let reason = crate::i18n::get_required_cli_string(key);
            let visible_reason = format!("{reason}\n\n");
            events::emit_posthoc_turn_chunk(event_tx.as_ref(), &visible_reason).await;
            if let Some(ref tx) = on_delta {
                events::stream_text_posthoc_chunks(
                    tx,
                    &visible_reason,
                    cancellation_token.as_ref(),
                )
                .await?;
            }
            accumulated_display_text.push_str(&visible_reason);
            if repetition_disposition.close {
                closeout_reply = Some(reason);
            }
        }

        let queued_sop_actions = crate::ports::sop::drain_live_actions(&live_sop_queue);
        if !queued_sop_actions.is_empty() {
            // SOP continuation may change history independently of the
            // enclosing tool round. That round alone cannot prove replay safety.
            if root_goal_turn() {
                zeroclaw_goal::control::invalidate_goal_parent_checkpoint();
            }
            // Box the drive future: it inlines the full per-agent re-assembly
            // (a large async fn), which would otherwise inflate this loop's
            // stack-allocated future for every turn, SOP or not.
            Box::pin(drive_live_sop_actions(
                queued_sop_actions,
                turn_state.history,
                &mut turn_state.crumb_present,
                model_provider,
                provider_name,
                model,
                dispatch_model,
                temperature,
                tools_registry,
                observer,
                silent,
                // The entry posture of the enclosing turn is carried by the
                // driver input (`live_sop_interactive`), declared so a
                // cross-agent SOP step's fresh MCP connections inherit the
                // human-ownership decision rather than probing the TTY.
                live_sop_interactive,
                approval,
                security,
                multimodal_config,
                config,
                max_tool_iterations,
                hooks,
                excluded_tools,
                dedup_exempt_tools,
                activated_tools,
                model_switch_callback.clone(),
                pacing,
                strict_tool_parsing,
                parallel_tools,
                max_tool_result_chars,
                context_limits,
                receipt_generator,
                knobs,
                channel_name,
                channel_reply_target,
                &ingress.transport,
                cancellation_token.clone(),
                on_delta.clone(),
                shared_budget.as_ref().map(ExecutionTreeBudget::child),
                channel,
                collected_receipts,
                event_tx.clone(),
                turn_state.canonical.as_deref_mut(),
                if image_recovery_has_owner {
                    image_cache.as_mut()
                } else {
                    None
                },
                agent_alias,
                parent_agent_alias,
                sop_reassembly.clone(),
                capability_binding,
                &mut sop_exec_cache,
            ))
            .await?;
            turn_state.mark_all_synced();
        }

        if repetition_disposition.close {
            if let Some(reply) = closeout_reply {
                turn_state.push_dual(ChatMessage::assistant(reply));
            }
            *history_has_trim_breadcrumb = turn_state.crumb_present;
            return Ok(accumulated_display_text);
        }

        pending_reported_usage = reported_input_tokens.map(|reported| ReportedRequestUsage {
            provider_name: served_provider.clone(),
            model: served_model_key.to_string(),
            reported_tokens: reported as usize,
            estimated_tokens: reported_population_estimated,
        });

        if loop_stopped {
            completion_limit = max_iter::CompletionLimit::LoopDetected;
            break;
        }
    }

    if let Some(budget) = shared_budget.as_ref() {
        budget.reserve()?;
    }

    let (summary_image_cache, summary_provider_image_state) = match image_cache.as_mut() {
        Some(state) => (Some(&mut *state.cache), Some(&mut *state.provider_state)),
        None => (None, None),
    };
    // Summary preparation uses hooks only for before_llm_call.
    let summary_hooks = modifying_llm_hooks_for_request(
        hooks,
        turn_state.history,
        turn_id,
        config.is_none_or(|c| c.channels.session_prompts_enabled),
    );
    let mut note_carried = false;
    let summary_call = finish_after_max_iterations(
        injected_memory_preamble,
        model_provider,
        turn_state.history,
        provider_name,
        model,
        dispatch_model,
        temperature,
        pacing,
        base_ctx.dispatch_cancellation_token(),
        completion_limit,
        accumulated_display_text,
        turn_id,
        knobs,
        event_tx.as_ref(),
        on_delta.as_ref(),
        turn_state.canonical.as_deref_mut(),
        config,
        multimodal_config,
        security,
        summary_hooks,
        summary_image_cache,
        summary_provider_image_state,
        |provider, selected_model| {
            resolve_context_limits_for_call(
                context_limits_resolver.as_ref(),
                config,
                agent_alias,
                provider,
                selected_model,
                context_limits,
            )
        },
        &mut turn_state.crumb_present,
        pending_reported_usage,
        observer,
        turn_vision_source,
        ToolContextRetention {
            keep_prior_turns: keep_tool_context_turns,
            known_tools: &known_tool_names,
        },
        native_replies,
        loop_note.as_deref().zip(Some(&mut note_carried)),
    );
    let summary_result = zeroclaw_providers::dispatch::scope_profile_effort(
        bridge_profile_effort,
        zeroclaw_providers::dispatch::scope_cron_turn(cron_turn, Box::pin(summary_call)),
    )
    .await;
    if summary_result.is_ok() && note_carried {
        repetition::mark_advice_delivered(repetition_guard);
    }
    *history_has_trim_breadcrumb = turn_state.crumb_present;
    summary_result.map_err(|error| retain_summary_tool_phase(error, goal_tool_batch_started))
}

// A one-shot summary does not know whether this parent turn already ran tools.
// Preserve that fact so Goal recovery checkpoints tool history before pausing.
fn retain_summary_tool_phase(
    error: anyhow::Error,
    tool_batch_started: &std::sync::atomic::AtomicBool,
) -> anyhow::Error {
    if tool_batch_started.load(std::sync::atomic::Ordering::Relaxed)
        && error
            .chain()
            .any(|cause| cause.is::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>())
        && matches!(
            zeroclaw_api::turn_stop::turn_stop(&error),
            Some(stop) if stop.code == zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
        )
    {
        zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(error, false).into()
    } else {
        error
    }
}

#[cfg(test)]
mod summary_tool_phase_tests {
    use super::retain_summary_tool_phase;
    use std::sync::atomic::AtomicBool;
    use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, tag, turn_stop};
    use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;

    fn budget_refusal() -> anyhow::Error {
        GoalOrdinarySpendRefusal::new(
            anyhow::Error::new(TurnStop::fatal(TurnStopCode::BudgetExhausted, "spent")),
            true,
        )
        .into()
    }

    #[test]
    fn summary_budget_refusal_retains_tool_phase_without_changing_other_stops() {
        let error = retain_summary_tool_phase(budget_refusal(), &AtomicBool::new(true));
        assert_eq!(
            turn_stop(&error).unwrap().code,
            TurnStopCode::BudgetExhausted
        );
        let markers: Vec<_> = error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<GoalOrdinarySpendRefusal>())
            .map(GoalOrdinarySpendRefusal::clean_tool_phase)
            .collect();
        assert_eq!(markers, [false, true]);

        let clean = retain_summary_tool_phase(budget_refusal(), &AtomicBool::new(false));
        assert!(
            clean
                .downcast_ref::<GoalOrdinarySpendRefusal>()
                .unwrap()
                .clean_tool_phase()
        );
        let capped = tag(
            budget_refusal(),
            TurnStop::close_out(TurnStopCode::MaxIterations, "iteration limit"),
        );
        let capped = retain_summary_tool_phase(capped, &AtomicBool::new(true));
        assert_eq!(
            turn_stop(&capped).unwrap().code,
            TurnStopCode::MaxIterations
        );
        assert_eq!(
            capped
                .chain()
                .filter(|cause| cause.is::<GoalOrdinarySpendRefusal>())
                .count(),
            1
        );
        let ordinary = anyhow::Error::new(TurnStop::fatal(TurnStopCode::BudgetExhausted, "spent"));
        let ordinary = retain_summary_tool_phase(ordinary, &AtomicBool::new(true));
        assert!(
            !ordinary
                .chain()
                .any(|cause| cause.is::<GoalOrdinarySpendRefusal>())
        );
    }
}

#[doc(hidden)]
pub fn collect_callable_tool_names(
    tools_registry: &[Box<dyn crate::tools::Tool>],
    activated_tools: Option<&Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
) -> Vec<String> {
    let mut names = tools_registry
        .iter()
        .map(|tool| tool.name().to_string())
        .collect::<Vec<_>>();
    if let Some(activated) = activated_tools {
        let activated = match activated.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Tool)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "activated-tool lock poisoned while resolving SOP step scope; recovering guard for read"
                );
                poisoned.into_inner()
            }
        };
        names.extend(activated.tool_names().into_iter().map(String::from));
    }
    names.sort();
    names.dedup();
    names
}

fn push_excluded_tool(excluded_tools: &mut Vec<String>, tool: impl Into<String>) {
    let tool = tool.into();
    if !excluded_tools
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&tool))
    {
        excluded_tools.push(tool);
    }
}

fn sop_step_excluded_tools(
    step_scope: &dyn crate::ports::sop::StepScopeFilter,
    tools_registry: &[Box<dyn crate::tools::Tool>],
    activated_tools: Option<&Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    excluded_tools: &[String],
) -> Vec<String> {
    let mut scoped = excluded_tools.to_vec();
    let registry_names = collect_callable_tool_names(tools_registry, activated_tools);
    for tool in step_scope.excluded(&registry_names) {
        push_excluded_tool(&mut scoped, tool);
    }
    scoped.sort();
    scoped
}

/// Config handle the live SOP driver needs to re-assemble a nested step's agent
/// when the step delegates to a different agent than the one running the turn.
///
/// The live nested-step driver otherwise reuses the parent turn's assembled
/// execution context; when a step names a different agent it must run AS that
/// agent — with that agent's own gated tools, policy, and MCP scope — not the
/// parent's. This carries the one handle needed to rebuild that context in
/// flight; the runtime adapter is created from `config.runtime` so the nested
/// context is assembled the way a fresh agent turn would be. `Copy` so the
/// handle survives being re-read on every drained action and forwarded into
/// each nested turn.
///
/// This handle is either `Some` on every frame of a recursion tree or `None` on
/// every frame: it is introduced only at the top entry points and forwarded
/// unchanged into each nested step. Because a re-assembled sub-loop runs with
/// the step agent as its own `agent_alias` (the effective identity, which
/// attribution follows), the loop's `agent_alias` IS the re-assembly baseline
/// at every depth — no separate baseline field is needed: a depth >= 2 step
/// naming the outer agent compares against the re-assembled child's alias and
/// re-assembles correctly instead of inheriting the child's scope.
#[derive(Clone)]
pub struct SopStepReassembly<'a> {
    pub config: &'a zeroclaw_config::schema::Config,
    pub live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    /// The owner whose private plane the running session's memory is pinned
    /// to, or `None` for an unowned session. A re-assembled step agent's
    /// memory is that owner's plane for the step agent, never the step
    /// agent's shared plane.
    pub memory_owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
    /// The capabilities and principal the enclosing turn was built from. A
    /// cross-agent step re-assembles its agent through them, so the step
    /// stays on the turn's provider, memory and tool sources. `None` only on
    /// a path that holds no bound capabilities, which re-assembles from
    /// config-backed sources as before.
    pub capabilities: Option<&'a crate::composition::BoundCapabilities>,
}

/// The re-assembly gate: a step needs its own agent context re-assembled when
/// it names an agent different from the one the current loop is running as
/// (`agent_alias` — the effective identity, which a re-assembled sub-loop
/// carries as its own alias, so the comparison is correct at every nesting
/// depth). A step with no explicit agent inherits the current one and never
/// re-assembles.
fn step_needs_reassembly(current_alias: Option<&str>, step_alias: Option<&str>) -> bool {
    matches!(step_alias, Some(s) if current_alias != Some(s))
}

/// A nested SOP step's owned per-agent execution surface, assembled for a step
/// that delegates to a different agent. Owns the complete per-agent execution
/// contract: provider binding with the step agent's own configured
/// temperature, gated tool registry, approval policy (the step agent's risk
/// profile under the PARENT surface's interactivity mode, so a live approval
/// route survives delegation), the deferred-MCP activation set, the step
/// agent's resolved runtime controls (`ResolvedRuntime`: iteration/result/
/// context limits, strict parsing, parallelism, dedup exemptions, tool filter
/// groups), and the inputs to build the step agent's own system prompt.
/// `LoopKnobs` deliberately stays parent-threaded: it encodes the calling
/// surface's shape, not agent policy.
#[doc(hidden)]
pub struct OwnedAgentExecution {
    pub model_provider: Box<dyn ModelProvider>,
    pub provider_name: String,
    pub model: String,
    /// The step agent's own configured provider temperature — the same source
    /// the headless driver hands `crate::agent::run`.
    pub temperature: Option<f64>,
    /// The step agent's sealed tool set. A [`crate::tools::scoped::ScopedToolRegistry`]
    /// so the nested loop's `ResolvedIo.tools_registry` can be fed the scoped
    /// registry directly (coerces to `&[Box<dyn Tool>]` at leaf sites via `Deref`).
    pub tools_registry: crate::tools::scoped::ScopedToolRegistry,
    pub approval: crate::approval::ApprovalManager,
    pub activated_tools: Option<Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    /// The step agent's fully-resolved config (identity + every runtime-profile
    /// knob baked in via `Config::resolved_agent_config`) — the one canonical
    /// per-agent knob surface, so the nested loop's runtime controls follow
    /// the effective agent instead of the delegating parent.
    pub agent: zeroclaw_config::schema::AliasedAgentConfig,
    /// The step agent's risk profile (also baked into `approval`); retained
    /// because system-prompt construction renders autonomy guidance from it.
    pub risk_profile: zeroclaw_config::schema::RiskProfileConfig,
    /// The step agent's own skills, for its system prompt.
    pub skills: Vec<crate::ports::skills::Skill>,
    /// MCP-origin ground truth for the per-turn `tool_filter_groups` gate.
    pub mcp_tool_names: std::collections::HashSet<String>,
    /// The step agent's deferred+pinned MCP prompt section (single-block
    /// shape, same as `run` / `process_message`).
    pub mcp_prompt_section: String,
    /// The shell this step's runtime adapter will spawn, carried so the step's
    /// system prompt reports the same dialect the step will execute under.
    /// `None` for a shell-less runtime.
    pub shell_profile: Option<zeroclaw_api::runtime_traits::ShellProfile>,
    /// Keeps the target admission alive for the cached nested execution
    /// surface, and prevents an alias-generation change from reusing it.
    pub execution_admission: Option<AgentExecutionAdmission>,
    /// The step agent's own filesystem policy, built by
    /// `assemble_owned_execution` the same way a fresh agent turn builds it.
    /// Carried so the nested sub-loop's no-vision image-marker gate applies
    /// the step agent's read ledger, never the parent's.
    pub security: Arc<crate::security::SecurityPolicy>,
}

impl OwnedAgentExecution {
    fn matches_admission(&self, next: Option<&AgentExecutionAdmission>) -> bool {
        match (self.execution_admission.as_ref(), next) {
            (None, None) => true,
            (Some(admission), Some(next)) => {
                admission.alias() == next.alias() && admission.generation() == next.generation()
            }
            _ => false,
        }
    }
}

/// The memory a SOP step agent runs over. A step of an owned session or run
/// keeps the owner: the step agent's memory is the owner's plane for that
/// agent, the same plane `memory/*` serves for this owner and agent, and a
/// registry the factory builds over it is pinned to it. An unowned step gets
/// the step agent's own memory.
#[doc(hidden)]
pub async fn step_agent_memory(
    config: &zeroclaw_config::schema::Config,
    alias: &str,
    api_key: Option<&str>,
    owner: Option<&zeroclaw_api::memory_traits::PrincipalScope>,
) -> Result<Arc<dyn zeroclaw_memory::Memory>> {
    Ok(owned_step_memory(
        zeroclaw_memory::create_memory_for_agent(config, alias, api_key).await?,
        alias,
        owner,
    ))
}

/// `memory` on the owner's plane for `alias`, or unchanged for an unowned
/// step.
fn owned_step_memory(
    memory: Arc<dyn zeroclaw_memory::Memory>,
    alias: &str,
    owner: Option<&zeroclaw_api::memory_traits::PrincipalScope>,
) -> Arc<dyn zeroclaw_memory::Memory> {
    match owner {
        Some(owner) => Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            memory,
            owner.clone().with_agent(Some(alias.to_string())),
        )),
        None => memory,
    }
}

/// Re-assemble `alias`'s per-agent execution context the way a fresh agent turn
/// would: the agent's security policy, memory, gated tool registry (through the
/// one [`crate::tools::scoped::ScopedToolRegistry::assemble`] seam, connecting
/// the agent's own granted MCP scope), skills, provider binding with the
/// agent's own temperature, resolved runtime controls, and approval policy
/// (the agent's risk profile under `parent_approval`'s interactivity mode; no
/// parent manager means non-interactive auto-deny, matching the headless
/// driver). The live SOP engine/audit handles are threaded from the running
/// SOP so the nested step keeps its SOP tools bound to the same engine. This
/// connects MCP servers, so the driver memoizes the result per alias across a
/// drain and re-assembles only on an alias change.
///
/// Compatibility adapter for [`assemble_owned_execution_with_capabilities`]
/// over the config-backed capabilities.
#[cfg(test)]
pub(crate) async fn assemble_owned_execution(
    config: &zeroclaw_config::schema::Config,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    alias: &str,
    sop_engine: impl Into<crate::ports::sop::SopEngineHandle>,
    sop_audit: Option<crate::ports::sop::SopAuditHandle>,
    parent_approval: Option<&crate::approval::ApprovalManager>,
    memory_owner: Option<&zeroclaw_api::memory_traits::PrincipalScope>,
) -> Result<OwnedAgentExecution> {
    assemble_owned_execution_with_capabilities(
        config,
        live_config,
        &crate::composition::RuntimeCapabilities::config_backed_unobserved(),
        None,
        alias,
        sop_engine.into(),
        sop_audit,
        parent_approval,
        memory_owner,
        None,
        false,
    )
    .await
}

/// [`assemble_owned_execution`] with the step agent's memory, provider and any
/// source-supplied tools obtained from `capabilities`, and its provider
/// resolved for `principal`, the enclosing turn's. The extra `interactive`
/// parameter is an explicit entry-declared posture (see
/// `ScopedAssembly::interactive`); the `too_many_arguments` allow matches the
/// sibling `run*` entries this mirrors rather than folding the flag into an
/// unrelated bool.
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub async fn assemble_owned_execution_with_capabilities(
    config: &zeroclaw_config::schema::Config,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    capabilities: &crate::composition::RuntimeCapabilities,
    principal: Option<&zeroclaw_api::principal::PrincipalId>,
    alias: &str,
    sop_engine: crate::ports::sop::SopEngineHandle,
    sop_audit: Option<crate::ports::sop::SopAuditHandle>,
    parent_approval: Option<&crate::approval::ApprovalManager>,
    memory_owner: Option<&zeroclaw_api::memory_traits::PrincipalScope>,
    execution_admission: Option<AgentExecutionAdmission>,
    // Entry-declared interactivity (see `ScopedAssembly::interactive`): only
    // the foreground run paths pass true; unattended surfaces pass false.
    interactive: bool,
) -> Result<OwnedAgentExecution> {
    if let Some(admission) = execution_admission.as_ref() {
        admission.revalidate().map_err(|error| {
            anyhow::Error::msg(format!(
                "SOP authority witness rejected before nested execution assembly: {error}"
            ))
        })?;
        if admission.alias() != alias {
            anyhow::bail!(
                "SOP authority witness targets `{}` but nested execution requested `{alias}`",
                admission.alias()
            );
        }
    }
    let security = Arc::new(crate::security::SecurityPolicy::for_agent(config, alias)?);
    // The one canonical per-agent runtime-knob surface: identity plus every
    // runtime-profile override baked in. Fail closed on an unknown alias —
    // never run a delegated step under the parent's controls.
    let agent = config.resolved_agent_config(alias).ok_or_else(|| {
        anyhow::Error::msg(format!(
            "SOP step agent '{alias}' is not a configured agent"
        ))
    })?;
    let risk_profile = config
        .risk_profile_for_agent(alias)
        .cloned()
        .ok_or_else(|| {
            anyhow::Error::msg(format!(
                "SOP step agent '{alias}' has no configured risk profile"
            ))
        })?;
    let memory = owned_step_memory(
        capabilities.agent_memory(config, alias).await?,
        alias,
        memory_owner,
    );

    // Mirror a fresh agent turn: the headless SOP driver reaches this agent's
    // tools via `crate::agent::run`, which builds its runtime from
    // `config.runtime`. Creating it here (rather than reusing the parent's) is
    // read-only — a shell-existence check plus struct construction — and only
    // happens on the cross-agent path, which is memoized per alias.
    let runtime: Arc<dyn crate::platform::RuntimeAdapter> =
        Arc::from(crate::platform::create_runtime(&config.runtime)?);

    let tool_config = Arc::new(config.clone());
    let tool_request = crate::composition::ToolRequest {
        config: &tool_config,
        agent_alias: alias,
        security: &security,
        runtime: &runtime,
        memory: &memory,
    };
    let selected_recipe = capabilities.tools.native_recipe(&tool_request)?;
    let construction = if selected_recipe.is_some() {
        crate::composition::RegistryConstruction::NativeCompat
    } else {
        crate::composition::RegistryConstruction::SuppliedOnly
    };
    let built = match selected_recipe {
        Some(recipe) => recipe(crate::composition::NativeRecipeInputs {
            request: &tool_request,
            workspace_dir: &config.data_dir,
            canvas_store: None,
            is_subagent_caller: false,
            forwarded_environment: None,
            sop_engine: Some(sop_engine),
            sop_audit,
            live_config: live_config.or_else(|| {
                execution_admission
                    .as_ref()
                    .map(|admission| admission.capability().config_handle())
            }),
            execution_capability: execution_admission
                .as_ref()
                .map(AgentExecutionAdmission::capability),
            acp_sessions: None,
        })?,
        None => crate::tools::supplied_registry_base()?,
    };
    let crate::composition::PreparedRegistry {
        built,
        construction,
        supplied_tail,
    } = capabilities.prepare_registry(built, construction, &tool_request, principal)?;
    let skills = if construction == crate::composition::RegistryConstruction::NativeCompat {
        crate::ports::skills::skill_port().load_skills_for_agent(config, alias)
    } else {
        Vec::new()
    };
    // Capture before `runtime` is moved into `ScopedAssembly` below.
    let shell_profile = runtime.shell_profile();
    // The same gated seam run(), process_message, and independent delegation use:
    // step 2 filters with THIS agent's SecurityPolicy, `connect_mcp` grants only
    // this agent's MCP bundles, and its skills register as tools. Peripherals stay
    // disconnected — a nested SOP sub-loop must not seize the serial hardware the
    // live daemon holds exclusively.
    let assembled = crate::tools::scoped::ScopedToolRegistry::assemble_prepared(
        crate::tools::scoped::ScopedAssembly {
            interactive,
            config,
            agent_alias: alias,
            security: &security,
            built,
            skills: &skills,
            runtime,
            caller_allowed: None,
            connect_mcp: true,
            // A nested SOP step re-assembly is per turn (memoized per alias);
            // it has no cross-turn reuse contract, so the per-call
            // `connect_all` path inside `assemble` is the correct choice
            // (same as `process_message`).
            mcp_registry: None,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: true,
        },
        construction,
        supplied_tail,
    )
    .await;
    let mcp_prompt_section = assembled.combined_mcp_prompt_section();
    let crate::tools::scoped::ScopedAssembled {
        registry,
        ask_user_handle,
        channel_room_handle,
        reaction_handle,
        poll_handle,
        escalate_handle,
        activated_handle,
        mcp_tool_names,
        ..
    } = assembled;
    // Match a fresh turn for the step agent, never the parent's channel scope.
    crate::agent::loop_::seed_channel_handles(
        config,
        alias,
        &ask_user_handle,
        &channel_room_handle,
        &reaction_handle,
        &poll_handle,
        &escalate_handle,
    );
    // Stays sealed into `OwnedAgentExecution.tools_registry` (a `ScopedToolRegistry`).
    let tools_registry = registry;

    let provider_ref = config
        .resolved_model_provider_for_agent(alias)
        .map(|(ty, al, _)| format!("{ty}.{al}"))
        .ok_or_else(|| {
            anyhow::Error::msg(format!(
                "SOP step agent '{alias}' has no resolved model provider"
            ))
        })?;
    let (model_provider, provider_name, model, _model_route_resolver) =
        crate::agent::agent::build_session_model_provider_with_capabilities(
            capabilities,
            config,
            alias,
            &provider_ref,
            None,
            principal,
        )?;
    // The step agent's own configured temperature — the same source the
    // headless driver reads for `crate::agent::run`.
    let temperature = config
        .model_provider_for_agent(alias)
        .and_then(|e| e.temperature);

    // The step agent's risk profile under the PARENT surface's interactivity
    // mode: an operator approval route available to the outer turn stays
    // available to the delegated step instead of degrading to auto-denial.
    let approval = match parent_approval {
        Some(parent) => parent.derive_for_risk_profile(&risk_profile),
        None => crate::approval::ApprovalManager::for_non_interactive(&risk_profile),
    };

    Ok(OwnedAgentExecution {
        model_provider,
        provider_name,
        model,
        temperature,
        tools_registry,
        approval,
        activated_tools: activated_handle,
        agent,
        risk_profile,
        skills,
        mcp_tool_names,
        mcp_prompt_section,
        // Captured from the same adapter this step's tools were built with, so
        // the prompt names the shell the step will actually run under.
        shell_profile,
        execution_admission,
        // The same policy the step's tools were built with, carried for the
        // nested sub-loop's no-vision image-marker gate.
        security,
    })
}

/// Build the step agent's own system prompt for a re-assembled nested step,
/// through the same construction a fresh turn for that agent uses
/// (`build_system_prompt_for_turn`): registry-derived tool descriptions, the
/// agent's own MCP prompt section, skills, identity, risk profile, and its
/// resolved prompt knobs. Built per step (not memoized per alias) because the
/// effective tool surface keys on the step's excluded-tool set, which the
/// `tool_filter_groups` gate derives from the step context.
fn build_owned_step_system_prompt(
    owned: &OwnedAgentExecution,
    config: &zeroclaw_config::schema::Config,
    alias: &str,
    excluded_tools: &[String],
) -> Result<String> {
    let tool_descs: Vec<(&str, &str)> = owned
        .tools_registry
        .iter()
        .map(|t| (t.name(), t.description()))
        .collect();
    let bootstrap_max_chars = if owned.agent.resolved.compact_context {
        Some(crate::agent::system_prompt::COMPACT_BOOTSTRAP_MAX_CHARS)
    } else {
        None
    };
    crate::agent::loop_::build_system_prompt_for_turn(
        &config.agent_workspace_dir(alias),
        &owned.model,
        &tool_descs,
        &owned.mcp_prompt_section,
        &owned.skills,
        Some(&owned.agent.identity),
        bootstrap_max_chars,
        &owned.risk_profile,
        owned.model_provider.as_ref(),
        &owned.tools_registry,
        excluded_tools,
        owned.activated_tools.as_ref(),
        owned.agent.resolved.strict_tool_parsing,
        owned.agent.resolved.prompt_injection_mode,
        owned.agent.resolved.compact_context,
        owned.agent.resolved.max_system_prompt_chars,
        true,
        config.channels.show_tool_calls,
        None,
        owned.shell_profile.as_ref(),
    )
}

/// Discharge every live action already captured by this turn. Store failures
/// remain owned by the engine's existing orphan queue; none may certify a clean
/// ordinary-spend refusal or trigger SOP retry/Goto execution.
fn stop_goal_live_sop_actions(
    current: Option<(crate::ports::sop::LiveSopStopTicket, bool)>,
    pending: &std::collections::VecDeque<crate::ports::sop::BoxedLiveSopAction>,
    primary: anyhow::Error,
) -> anyhow::Error {
    attach_goal_sop_cleanup_diagnostics(
        primary,
        crate::ports::sop::sop_port().settle_goal_live_actions(current, pending),
    )
}

#[doc(hidden)]
pub fn attach_goal_sop_cleanup_diagnostics(
    mut primary: anyhow::Error,
    diagnostics: Vec<String>,
) -> anyhow::Error {
    if !diagnostics.is_empty() {
        for diagnostic in diagnostics {
            primary = primary.context(diagnostic);
        }
        if zeroclaw_api::turn_stop::turn_stop(&primary)
            .is_some_and(|stop| stop.code == zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted)
        {
            return wrap_goal_spend_refusal(primary, false);
        }
    }
    primary
}

#[cfg(feature = "test-util")]
#[doc(hidden)]
pub fn test_attach_goal_sop_cleanup(
    error: anyhow::Error,
    diagnostics: Vec<String>,
) -> anyhow::Error {
    attach_goal_sop_cleanup_diagnostics(error, diagnostics)
}

/// Keeps a same-agent step's completed delta when its future is cancelled.
struct SopStepMessages<'a> {
    messages: Vec<ChatMessage>,
    parent: Option<&'a mut Vec<ChatMessage>>,
}

impl Drop for SopStepMessages<'_> {
    fn drop(&mut self) {
        if let Some(parent) = self.parent.as_deref_mut() {
            parent.append(&mut self.messages);
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub async fn drive_live_sop_actions(
    queued_actions: Vec<crate::ports::sop::BoxedLiveSopAction>,
    history: &mut Vec<ChatMessage>,
    // Owner-tracked breadcrumb provenance for `history`; same-agent step
    // loops write back any crumb their trim paths insert.
    crumb_present: &mut bool,
    model_provider: &dyn ModelProvider,
    provider_name: &str,
    model: &str,
    dispatch_model: &str,
    temperature: Option<f64>,
    tools_registry: &crate::tools::scoped::ScopedToolRegistry,
    observer: &dyn crate::observability::Observer,
    silent: bool,
    // Entry-declared interactivity for any MCP registry a cross-agent SOP
    // step re-assembles here, carried from the enclosing turn's input (see
    // `ResolvedIo::live_sop_interactive`); unattended surfaces carry false.
    live_sop_interactive: bool,
    approval: Option<&crate::approval::ApprovalManager>,
    // The enclosing agent's filesystem policy, threaded from the turn loop's
    // execution context. Same-agent nested SOP steps run under it; a
    // cross-agent step uses its own re-assembled policy (see
    // `OwnedAgentExecution::security`).
    security: Option<&crate::security::SecurityPolicy>,
    multimodal_config: &zeroclaw_config::schema::MultimodalConfig,
    // Full config so the live-SOP sub-turn's vision route resolves the configured
    // `vision_model_provider`'s alias options, exactly as the enclosing turn does.
    config: Option<&zeroclaw_config::schema::Config>,
    max_tool_iterations: usize,
    hooks: Option<&crate::hooks::HookRunner>,
    excluded_tools: &[String],
    dedup_exempt_tools: &[String],
    activated_tools: Option<&Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    // The enclosing round's own switch state (`run_tool_call_loop`'s
    // `model_switch_state`, threaded through by the caller exactly like
    // every other per-round context value here). Deliberately UNUSED: every
    // nested step loop this function drives — same-agent or cross-agent —
    // mints its own fresh switch state at its `ToolLoop` construction site
    // below instead of inheriting this one, so a step's `model_switch` can
    // never mutate the enclosing round's shared `Arc`. Kept in the
    // signature (rather than dropped) so the call site stays symmetric with
    // its sibling per-round parameters and so tests can pass a distinct
    // `Arc` here and assert it is untouched after a nested step's switch.
    _model_switch_callback: Option<ModelSwitchCallback>,
    pacing: &zeroclaw_config::schema::PacingConfig,
    strict_tool_parsing: bool,
    parallel_tools: bool,
    max_tool_result_chars: usize,
    context_limits: zeroclaw_config::schema::ResolvedContextLimits,
    receipt_generator: Option<&crate::agent::tool_receipts::ReceiptGenerator>,
    knobs: &LoopKnobs,
    channel_name: &str,
    channel_reply_target: Option<&str>,
    // The enclosing turn's transport: a step's cron job announces to the
    // conversation that started the turn.
    transport: &Transport,
    cancellation_token: Option<CancellationToken>,
    on_delta: Option<tokio::sync::mpsc::Sender<StreamDelta>>,
    shared_budget: Option<ExecutionTreeBudget>,
    channel: Option<&dyn Channel>,
    collected_receipts: Option<&std::sync::Mutex<Vec<String>>>,
    event_tx: Option<tokio::sync::mpsc::Sender<TurnEvent>>,
    mut new_messages_out: Option<&mut Vec<ChatMessage>>,
    mut image_cache: Option<&mut ToolLoopImageState<'_>>,
    agent_alias: Option<&str>,
    parent_agent_alias: Option<&str>,
    sop_reassembly: Option<SopStepReassembly<'_>>,
    // The capabilities and principal of the loop that queued these actions.
    // A step's nested loop runs on them whether or not the step needed
    // cross-agent reassembly: provider authority travels with the execution,
    // not with the permission to reassemble another agent.
    capability_binding: Option<&crate::composition::BoundCapabilities>,
    // Per-agent execution contexts re-assembled in flight for steps that
    // delegate to a different agent, memoized by alias. Owned by the caller
    // (the turn loop) so the memo spans every drain of a turn's queued steps:
    // `assemble_owned_execution` connects MCP, so it runs at most once per
    // distinct step agent per turn, never per step.
    exec_cache: &mut std::collections::HashMap<String, OwnedAgentExecution>,
) -> Result<()> {
    let mut pending = std::collections::VecDeque::from(queued_actions);
    while let Some(mut action) = pending.pop_front() {
        // Per-run budget for deterministic capabilities driven inside this
        // turn, matching `MAX_HEADLESS_DRIVE_STEPS` in the two headless
        // drivers. Reset per queued action so one run's routing cycle cannot
        // consume a later run's allowance.
        let mut deterministic_steps_driven = 0usize;
        loop {
            let port = crate::ports::sop::sop_port();
            let participating = crate::goal_accounting::GoalForegroundContext::is_participating();
            let ticket = if participating {
                port.prepare_goal_live_action(&action, &pending)
                    .map_err(|error| {
                        error.context(GoalToolPhaseIntegrityError(
                            "live SOP action lost its admitted cleanup binding",
                        ))
                    })?
            } else {
                None
            };
            let directive =
                match port.poll_live_action(action, agent_alias, &mut deterministic_steps_driven) {
                    Ok(directive) => directive,
                    Err(error) if ticket.is_some() => {
                        return Err(stop_goal_live_sop_actions(
                            ticket.map(|ticket| (ticket, false)),
                            &pending,
                            error,
                        ));
                    }
                    Err(error) if participating && goal_operation_stop(&error) => {
                        return Err(stop_goal_live_sop_actions(None, &pending, error));
                    }
                    Err(error) => return Err(error),
                };
            match directive {
                crate::ports::sop::LiveSopDirective::ExecuteStep(step_directive) => {
                    let crate::ports::sop::LiveSopExecuteStep {
                        run_id,
                        step_number,
                        step_agent,
                        context,
                        execution_admission,
                        run_owner,
                        engine,
                        run_audit,
                        step_scope,
                        continuation,
                    } = *step_directive;
                    let execution_config = execution_admission
                        .as_ref()
                        .map(AgentExecutionAdmission::config);
                    let user_message = ChatMessage::user(context.clone());
                    history.push(user_message.clone());
                    if let Some(out) = new_messages_out.as_deref_mut() {
                        out.push(user_message);
                    }

                    // A step that delegates to a different agent must run AS that
                    // agent — with that agent's own gated tools, policy, MCP
                    // scope, provider binding, and runtime controls — not the
                    // parent turn's. When the step names a different agent and a
                    // reassembly handle is available, re-assemble (and memoize)
                    // that agent's execution context; same-agent steps keep the
                    // parent context unchanged.
                    let step_alias = step_agent.as_deref();
                    let session_owner = sop_reassembly
                        .as_ref()
                        .and_then(|reassembly| reassembly.memory_owner.clone());
                    let foreign_owner = run_owner.is_some() && run_owner != session_owner;
                    // `agent_alias` is this loop's EFFECTIVE identity: a
                    // re-assembled sub-loop runs with its step agent as its own
                    // alias, so this comparison is correct at every nesting
                    // depth — a depth >= 2 step naming the outer agent compares
                    // against the re-assembled child's alias and re-assembles
                    // instead of inheriting the child's scope.
                    let changes_agent = step_needs_reassembly(agent_alias, step_alias);
                    let needs_reassembly = changes_agent || foreign_owner;
                    let reassembly_alias = step_alias.or(agent_alias);
                    // A foreign owner's execution is memoized apart from this
                    // session's own, and keyed by the owner's whole scope: the
                    // execution's memory and audit are on that scope's plane, so
                    // runs of one principal in another agent, namespace or tenant
                    // never share it.
                    let cache_key = reassembly_alias.map(|alias| match &run_owner {
                        Some(owner) if foreign_owner => format!(
                            "{alias}\u{0}{}\u{0}{:?}\u{0}{:?}\u{0}{:?}",
                            owner.principal_id, owner.agent_alias, owner.namespace, owner.tenant_id
                        ),
                        _ => alias.to_string(),
                    });
                    let mut assembly_error: Option<anyhow::Error> = None;
                    if needs_reassembly {
                        // A foreign-owned step with no agent to run as (it names
                        // none and this loop has no identity) gets the empty alias,
                        // which fails assembly below, so the step is refused.
                        let alias = reassembly_alias.unwrap_or_default();
                        let cache_key = cache_key.as_deref().unwrap_or_default();
                        if let Some(reassembly) = sop_reassembly.as_ref() {
                            let cache_matches = exec_cache.get(cache_key).is_some_and(|owned| {
                                owned.matches_admission(execution_admission.as_ref())
                            });
                            if !cache_matches {
                                let step_owner =
                                    run_owner.as_ref().or(reassembly.memory_owner.as_ref());
                                let assembled = match reassembly.capabilities {
                                    // The bound principal selects the step's provider
                                    // credentials. Never pair them with another
                                    // principal's memory and audit.
                                    Some(bound)
                                        if step_owner.is_some_and(|owner| {
                                            bound.principal.as_ref().map(|p| p.as_str())
                                                != Some(owner.principal_id.as_str())
                                        }) =>
                                    {
                                        Err(anyhow::Error::msg(crate::i18n::get_required_cli_string(
                                            "cli-sop-step-owner-principal-mismatch",
                                        )))
                                    }
                                    Some(bound) => {
                                        assemble_owned_execution_with_capabilities(
                                            execution_config.as_deref().unwrap_or(reassembly.config),
                                            reassembly.live_config.clone(),
                                            &bound.capabilities,
                                            bound.principal.as_ref(),
                                            alias,
                                            engine.clone(),
                                            run_audit.clone(),
                                            approval,
                                            step_owner,
                                            execution_admission.clone(),
                                            live_sop_interactive,
                                        )
                                        .await
                                    }
                                    None => {
                                        assemble_owned_execution_with_capabilities(
                                            execution_config.as_deref().unwrap_or(reassembly.config),
                                            reassembly.live_config.clone(),
                                            &crate::composition::RuntimeCapabilities::config_backed_unobserved(),
                                            None,
                                            alias,
                                            engine.clone(),
                                            run_audit.clone(),
                                            approval,
                                            step_owner,
                                            execution_admission.clone(),
                                            live_sop_interactive,
                                        )
                                        .await
                                    }
                                };
                                match assembled {
                                    Ok(owned) => {
                                        exec_cache.insert(cache_key.to_string(), owned);
                                    }
                                    Err(e) => assembly_error = Some(e),
                                }
                            }
                        } else {
                            // This construction path provides no per-agent re-assembly
                            // handle (e.g. a bounded delegate sub-loop that carries a live
                            // SOP tool). Running a cross-agent step here would inherit the
                            // parent/delegate agent's broader tools/policy/MCP surface —
                            // the exact escalation this whole seam exists to prevent. Fail
                            // the step CLOSED, the same as an assembly error below, rather
                            // than under-enforce in silence (omission is not a grant).
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                ),
                                &format!(
                                    "SOP step delegates to agent '{alias}' but this run path \
                                     provides no per-agent re-assembly handle; refusing the step \
                                     (fail-closed) rather than run it with the parent agent's \
                                     context (per-agent isolation cannot be applied here)"
                                )
                            );
                            assembly_error = Some(anyhow::Error::msg(format!(
                                "SOP step delegates to agent '{alias}' but this run path provides \
                                 no per-agent re-assembly handle; refusing to run the step with \
                                 the parent agent's context (per-agent isolation cannot be applied)"
                            )));
                        }
                    }

                    let nested_turn_id = format!("sop:{run_id}:step:{step_number}");
                    let step_call_sink = crate::ports::sop::new_step_call_sink();
                    let mut inner_new_msgs = SopStepMessages {
                        messages: Vec::new(),
                        parent: new_messages_out.as_deref_mut(),
                    };
                    let step_output = if let Some(err) = assembly_error {
                        // Fail closed: never run a delegated step with the parent
                        // agent's broader context when the step agent's own
                        // context could not be assembled.
                        Err(err)
                    } else {
                        // Select the effective per-agent execution surface: the
                        // re-assembled step agent when reassembly applied,
                        // otherwise the parent turn's (byte-identical to today).
                        let owned = if needs_reassembly {
                            cache_key.as_deref().and_then(|key| exec_cache.get(key))
                        } else {
                            None
                        };
                        let execution_config = owned
                            .and_then(|owned| owned.execution_admission.as_ref())
                            .map(AgentExecutionAdmission::config)
                            .or(execution_config);
                        // A different agent resolves its own level; owner-only
                        // reassembly keeps the caller's selection. The legacy
                        // budget remains unchanged on both paths.
                        let step_native_level = if changes_agent {
                            owned.and_then(|owned| {
                                let thinking = &owned.agent.resolved.thinking;
                                thinking.native_thinking.then_some(thinking.default_level)
                            })
                        } else {
                            zeroclaw_api::current_native_thinking_level()
                        };
                        let (
                            eff_model_provider,
                            eff_provider_name,
                            eff_model,
                            eff_dispatch_model,
                            eff_registry,
                            eff_approval,
                            eff_activated,
                        ) = match owned {
                            Some(o) => (
                                o.model_provider.as_ref(),
                                o.provider_name.as_str(),
                                o.model.as_str(),
                                o.model.as_str(),
                                &o.tools_registry,
                                Some(&o.approval),
                                o.activated_tools.as_ref(),
                            ),
                            None => (
                                model_provider,
                                provider_name,
                                model,
                                dispatch_model,
                                tools_registry,
                                approval,
                                activated_tools,
                            ),
                        };
                        // The step agent's resolved runtime controls when
                        // re-assembled — the same `ResolvedRuntime` a fresh
                        // turn for that agent resolves. Pacing is the
                        // agent-independent global section, read from the same
                        // config the context was assembled from. Same-agent
                        // steps keep the parent's values verbatim.
                        let (
                            eff_temperature,
                            eff_max_tool_iterations,
                            eff_strict_tool_parsing,
                            eff_parallel_tools,
                            eff_max_tool_result_chars,
                            eff_context_limits,
                            eff_dedup_exempt_tools,
                            eff_pacing,
                        ) = match owned {
                            Some(o) => (
                                o.temperature,
                                o.agent.resolved.max_tool_iterations,
                                o.agent.resolved.strict_tool_parsing,
                                o.agent.resolved.parallel_tools,
                                o.agent.resolved.max_tool_result_chars,
                                o.agent.resolved.context_limits(),
                                o.agent.resolved.tool_call_dedup_exempt.as_slice(),
                                &execution_config
                                    .as_deref()
                                    .unwrap_or(
                                        sop_reassembly
                                            .as_ref()
                                            .expect("owned implies a reassembly handle")
                                            .config,
                                    )
                                    .pacing,
                            ),
                            None => (
                                temperature,
                                max_tool_iterations,
                                strict_tool_parsing,
                                parallel_tools,
                                max_tool_result_chars,
                                context_limits,
                                dedup_exempt_tools,
                                pacing,
                            ),
                        };

                        // Exclusions for a cross-agent step derive from the
                        // STEP agent: its own `tool_filter_groups` gate over
                        // the step context. The parent's turn-level exclusion
                        // list encodes the parent profile/prompt and does not
                        // cross the agent boundary; the SOP-recursion guard and
                        // the step's declared scope are added for both paths by
                        // `sop_step_excluded_tools`.
                        let child_base_excluded: Vec<String> = match owned {
                            Some(o) => crate::agent::loop_::compute_excluded_mcp_tools(
                                &o.tools_registry,
                                &o.agent.resolved.tool_filter_groups,
                                &context,
                                &o.mcp_tool_names,
                            ),
                            None => Vec::new(),
                        };
                        let base_excluded: &[String] = if owned.is_some() {
                            &child_base_excluded
                        } else {
                            excluded_tools
                        };
                        let sop_excluded_tools = sop_step_excluded_tools(
                            step_scope.as_ref(),
                            eff_registry,
                            eff_activated,
                            base_excluded,
                        );

                        // Cross-agent steps run on an EXPLICIT child transcript
                        // — the step agent's own system prompt plus the
                        // delegated step context — never the parent turn's
                        // history, which would disclose the parent conversation
                        // to the step agent's provider (a different trust and
                        // data-handling boundary). The parent transcript keeps
                        // the step-context message pushed above and receives
                        // the step's final output below; intermediate child
                        // tool-chatter stays out of it. Same-agent steps keep
                        // sharing the turn history unchanged. An independent
                        // child also runs outside the parent's attachment-
                        // bearing protocol scope so refresh cannot replace
                        // its own system prompt with the parent's variants.
                        let mut child_history: Vec<ChatMessage> = Vec::new();
                        let mut child_setup_error: Option<anyhow::Error> = None;
                        if let Some(o) = owned {
                            match build_owned_step_system_prompt(
                                o,
                                execution_config.as_deref().unwrap_or(
                                    sop_reassembly
                                        .as_ref()
                                        .expect("owned implies a reassembly handle")
                                        .config,
                                ),
                                // A step that names no agent but runs under a
                                // foreign owner is re-assembled as this loop's
                                // agent, so the alias it ran as is the
                                // re-assembly alias, not the step's own.
                                reassembly_alias.expect("a re-assembled step has an agent alias"),
                                &sop_excluded_tools,
                            ) {
                                Ok(prompt) => {
                                    child_history.push(ChatMessage::system(&prompt));
                                    child_history.push(ChatMessage::user(context.clone()));
                                }
                                // Fail closed, same as an assembly error: never
                                // fall back to the parent transcript.
                                Err(e) => child_setup_error = Some(e),
                            }
                        }

                        if let Some(err) = child_setup_error {
                            Err(err)
                        } else {
                            // Breadcrumb provenance travels with the transcript
                            // it describes: a fresh child transcript starts
                            // clean; the parent's continues its owner-tracked
                            // state and writes any new crumb back below.
                            let mut nested_crumb_present = if owned.is_some() {
                                false
                            } else {
                                *crumb_present
                            };
                            let nested_history: &mut Vec<ChatMessage> = match owned {
                                Some(_) => &mut child_history,
                                None => &mut *history,
                            };
                            let mut child_provider_image_state = ProviderImageState::default();
                            let nested_image_state =
                                image_cache.as_deref_mut().map(|state| ToolLoopImageState {
                                    cache: &mut *state.cache,
                                    provider_state: if owned.is_some() {
                                        &mut child_provider_image_state
                                    } else {
                                        &mut *state.provider_state
                                    },
                                });
                            // Owned here, not a `&mut None` temporary: the step
                            // future is built inside the run-attribution scope and
                            // awaited after it, so a temporary would be dropped
                            // while the future still borrows it.
                            let mut nested_memory_preamble: Option<MemoryPreamble> = None;
                            // The client's breadcrumb context belongs to the
                            // parent transcript: a step on that transcript
                            // keeps it, a step on its own never sees it.
                            let step_breadcrumb_context = match owned {
                                Some(_) => None,
                                None => crate::agent::history_trim::scoped_breadcrumb_context(),
                            };
                            let nested_step = ::zeroclaw_log::scope!(
                                sop_run_id: run_id.as_str(),
                                =>
                                crate::ports::sop::scope_step_call_sink(
                                    step_call_sink.clone(),
                                    crate::agent::history_trim::scope_breadcrumb_context(
                                    step_breadcrumb_context,
                                    Box::pin(crate::ports::sop::with_active_step_scope(
                                        step_scope,
                                        zeroclaw_api::NATIVE_THINKING_LEVEL.scope(
                                        step_native_level,
                                        run_tool_call_loop(ToolLoop {
                                    exec: ResolvedAgentExecution::resolve(
                                        ResolvedModelAccess {
                                            model_provider: eff_model_provider,
                                            provider_name: eff_provider_name,
                                            model: eff_model,
                                            dispatch_model: eff_dispatch_model,
                                            temperature: eff_temperature,
                                        },
                                        ResolvedIo {
                                            tools_registry: eff_registry,
                                            observer,
                                            silent,
                                            live_sop_interactive,
                                            approval: eff_approval,
                                            // Same-agent steps run under the
                                            // enclosing agent's policy; a
                                            // cross-agent step runs under its
                                            // own re-assembled one.
                                            security: match owned {
                                                Some(o) => Some(o.security.as_ref()),
                                                None => security,
                                            },
                                            multimodal_config,
                                            config: if owned.is_some() {
                                                Some(execution_config.as_deref().unwrap_or(
                                                    sop_reassembly
                                                        .as_ref()
                                                        .expect("owned implies a reassembly handle")
                                                        .config,
                                                ))
                                            } else {
                                                config
                                            },
                                            hooks,
                                            activated_tools: eff_activated,
                                            // Deliberately NOT the outer round's
                                            // `model_switch_callback`: every nested
                                            // step loop — same-agent or cross-agent —
                                            // gets `None` here, so `run_tool_call_loop`
                                            // mints a fresh, isolated switch state
                                            // scoped to just this child call (see its
                                            // top-of-function fallback). Reusing the
                                            // parent's shared state let a child's
                                            // `model_switch` mutate the SAME `Arc` the
                                            // parent round checks after every
                                            // iteration, so a cross-agent step's own
                                            // switch could silently become the
                                            // parent's. A switch still reaches the
                                            // caller correctly: it surfaces as this
                                            // child loop's own `ModelSwitchRequested`
                                            // error, not via continued access to
                                            // shared mutable state after the call
                                            // returns.
                                            model_switch_callback: None,
                                            receipt_generator,
                                        },
                                        ResolvedRuntimeKnobs {
                                            max_tool_iterations: eff_max_tool_iterations,
                                            excluded_tools: &sop_excluded_tools,
                                            dedup_exempt_tools: eff_dedup_exempt_tools,
                                            pacing: eff_pacing,
                                            strict_tool_parsing: eff_strict_tool_parsing,
                                            parallel_tools: eff_parallel_tools,
                                            max_tool_result_chars: eff_max_tool_result_chars,
                                            // A live SOP step runs on the caller's
                                            // history as part of the caller's turn;
                                            // the caller's turn is never collapsed,
                                            // so this nested loop must not collapse
                                            // it either (each step prompt is a user
                                            // row, so the outer turn would look
                                            // "older" from in here).
                                            keep_tool_context_turns: usize::MAX,
                                            context_limits: eff_context_limits,
                                            context_limits_resolver: None,
                                            knobs,
                                        },
                                    ),
                                    history: nested_history,
                                    history_has_trim_breadcrumb: &mut nested_crumb_present,
                                    injected_memory_preamble: &mut nested_memory_preamble,
                                    channel_name,
                                    channel_reply_target,
                                    cancellation_token: cancellation_token.clone(),
                                    on_delta: on_delta.clone(),
                                    shared_budget: shared_budget.clone(),
                                    channel,
                                    collected_receipts,
                                    event_tx: event_tx.clone(),
                                    steering: None,
                                    // Same-agent: pass a fresh empty buffer so
                                    // the child loop's one-time clone-and-append
                                    // does not sync the parent's accumulated
                                    // messages into the child's nested_history.
                                    // The scope guard forwards completed rows
                                    // even if cancellation drops this future.
                                    // Cross-agent: None (child transcript does
                                    // not flow into the parent's persisted
                                    // conversation; only the final output does).
                                    new_messages_out: if owned.is_some() {
                                        None
                                    } else {
                                        Some(&mut inner_new_msgs.messages)
                                    },
                                    image_cache: nested_image_state,
                                    memory: None,
                                    ingress: IngressContext {
                                        transport: transport.clone(),
                                        ..IngressContext::derived_or_sub_turn()
                                    },
                                    // Attribution follows the EFFECTIVE agent:
                                    // the step agent's identity is stamped on
                                    // observer/receipt/OTel records for the
                                    // sub-loop, with the delegating agent kept
                                    // alongside as the parent correlation.
                                    agent_alias: if owned.is_some() {
                                        reassembly_alias
                                    } else {
                                        agent_alias
                                    },
                                    parent_agent_alias: if owned.is_some() {
                                        agent_alias
                                    } else {
                                        parent_agent_alias
                                    },
                                    turn_id: &nested_turn_id,
                                    served_route_sink: None,
                                    sop_reassembly: sop_reassembly.clone(),
                                    // The step runs on the queuing loop's
                                    // binding, same-agent or cross-agent.
                                    capability_binding,
                                    })))),
                                    ),
                                )
                            );
                            let nested_step = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                                .scope(false, nested_step);
                            let step_result = scope_step_protocol(
                                owned.is_none().then_some(nested_turn_id.as_str()),
                                Box::pin(nested_step),
                            )
                            .await;
                            // A same-agent step ran over the parent
                            // transcript: adopt whatever breadcrumb state the
                            // sub-loop's trim paths left behind.
                            if owned.is_none() {
                                *crumb_present = nested_crumb_present;
                            }
                            step_result
                        }
                    };
                    drop(inner_new_msgs);
                    // A cross-agent step's final output flows back into the
                    // parent transcript (and new-message capture) so the outer
                    // conversation stays coherent; the reverse direction — the
                    // parent's prior history flowing to the child — never
                    // happens.
                    if needs_reassembly && let Ok(output) = &step_output {
                        let assistant = ChatMessage::assistant(output.clone());
                        history.push(assistant.clone());
                        if let Some(out) = new_messages_out.as_deref_mut() {
                            out.push(assistant);
                        }
                    }

                    let step_calls = crate::ports::sop::drain_step_calls(&step_call_sink);
                    // The acting authority for the audit record: the step
                    // agent when the step delegated (including a failed
                    // assembly — the record names who SHOULD have run it),
                    // otherwise this loop's own agent.
                    let effective_agent = if needs_reassembly {
                        reassembly_alias.map(str::to_string)
                    } else {
                        agent_alias.map(str::to_string)
                    };
                    let mut goal_error = None;
                    let outcome = match step_output {
                        Ok(output) => crate::ports::sop::LiveStepOutcome {
                            success: true,
                            output,
                            effective_agent,
                            tool_calls: step_calls,
                        },
                        Err(error) => {
                            let output = error.to_string();
                            if ticket.is_some() && goal_operation_stop(&error) {
                                goal_error = Some(error);
                            }
                            crate::ports::sop::LiveStepOutcome {
                                success: false,
                                output,
                                effective_agent,
                                tool_calls: step_calls,
                            }
                        }
                    };

                    if let (Some(error), Some(ticket)) = (goal_error, ticket) {
                        let error =
                            stop_goal_live_sop_actions(Some((ticket, true)), &pending, error);
                        let diagnostics = port
                            .audit_goal_live_stop(continuation, outcome)
                            .await
                            .err()
                            .map(|error| vec![format!("Goal SOP stop audit: {error:#}")])
                            .unwrap_or_default();
                        return Err(attach_goal_sop_cleanup_diagnostics(error, diagnostics));
                    }
                    action = port.complete_live_step(continuation, outcome).await?;
                }
                crate::ports::sop::LiveSopDirective::YieldAndContinue { next_action } => {
                    action = next_action;
                    // Let an operator request acquire the engine before the next
                    // deterministic capability is dispatched.
                    tokio::task::yield_now().await;
                }
                crate::ports::sop::LiveSopDirective::Done => break,
            }
        }
    }
    Ok(())
}

fn refresh_prompt_anchor(history: &mut [ChatMessage], use_native_tools: bool) {
    if let Some(first) = history.first_mut() {
        // Framing belongs to the host. Identical phrases in the approved
        // opaque attachment suffix must reach the provider unchanged.
        let private_section = format!(
            "\n\n{}",
            zeroclaw_infra::session_prompts::SESSION_PROMPTS_SECTION_PREFIX
        );
        let host = first
            .content
            .split_once(&private_section)
            .map_or(first.content.as_str(), |(host, _)| host);
        if !host.contains(NATIVE_TOOLS_TASK_FRAMING) && !host.contains(NO_TOOLS_TASK_FRAMING) {
            return;
        }
        let desired = if use_native_tools {
            NATIVE_TOOLS_TASK_FRAMING
        } else {
            NO_TOOLS_TASK_FRAMING
        };
        let refreshed = host
            .replacen(NATIVE_TOOLS_TASK_FRAMING, desired, 1)
            .replacen(NO_TOOLS_TASK_FRAMING, desired, 1);
        first.content.replace_range(..host.len(), &refreshed);
    }
}

#[cfg(test)]
mod surface3_tests {
    use super::*;
    use crate::agent::system_prompt::{NATIVE_TOOLS_TASK_FRAMING, NO_TOOLS_TASK_FRAMING};

    #[tokio::test]
    async fn cancelled_same_agent_sop_keeps_completed_results_once() {
        let mut retained = vec![ChatMessage::user("original inbound")];
        let (ready, completed) = tokio::sync::oneshot::channel();
        let mut child = Box::pin(async {
            let mut capture = SopStepMessages {
                messages: Vec::new(),
                parent: Some(&mut retained),
            };
            // A result is recorded before completion-progress delivery waits.
            capture
                .messages
                .push(ChatMessage::tool("completed operation"));
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        tokio::select! {
            () = &mut child => panic!("completion delivery should still be blocked"),
            result = completed => result.unwrap(),
        }
        drop(child);
        assert_eq!(retained.len(), 2);
        assert_eq!(retained[0].content, "original inbound");
        assert_eq!(retained[1].role, "tool");
        assert_eq!(retained[1].content, "completed operation");
        {
            let mut next = SopStepMessages {
                messages: Vec::new(),
                parent: Some(&mut retained),
            };
            assert!(
                next.messages.is_empty(),
                "the next step must not replay the parent delta"
            );
            next.messages.push(ChatMessage::tool("next operation"));
        }
        assert_eq!(retained.len(), 3);
        assert_eq!(retained[2].content, "next operation");
    }

    #[test]
    fn single_tool_prompt_changes_only_owned_protocol_and_is_idempotent() {
        let protocol = crate::agent::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS;
        let instruction = crate::i18n::get_required_cli_string("turn-single-tool-rounds-prompt");
        let user = ChatMessage::user(format!("Quote this unchanged: {protocol}"));
        let mut messages = vec![
            ChatMessage::system(format!(
                "Personality stays.\n{protocol}Other instructions stay."
            )),
            user.clone(),
        ];
        assert!(!apply_single_tool_round_prompt(&mut messages));
        assert!(messages[0].content.starts_with("Personality stays.\n"));
        assert!(messages[0].content.contains("Other instructions stay."));
        assert!(!messages[0].content.contains(protocol));
        assert!(messages[0].content.ends_with(&instruction));
        assert_eq!(messages[1].content, user.content);
        let once = messages[0].content.clone();
        assert!(!apply_single_tool_round_prompt(&mut messages));
        assert_eq!(messages[0].content, once);

        let mut no_system = vec![user.clone()];
        assert!(apply_single_tool_round_prompt(&mut no_system));
        assert_eq!(no_system[0].role, "system");
        assert_eq!(no_system[0].content, instruction);
        assert_eq!(no_system[1].content, user.content);
    }

    #[test]
    fn single_tool_prompt_keeps_host_instruction_visible_and_attachments_opaque() {
        let protocol = crate::agent::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS;
        let instruction = crate::i18n::get_required_cli_string("turn-single-tool-rounds-prompt");
        let section = zeroclaw_infra::session_prompts::render_session_prompts(&[
            zeroclaw_infra::session_prompts::SessionPrompt {
                id: "task".into(),
                content: "Private attachment canary: \"quoted\"\nsecond line".into(),
                updated_at: String::new(),
            },
        ]);
        for host_protocol in ["", protocol] {
            let mut messages = vec![ChatMessage::system(format!(
                "Host context.\n{host_protocol}\n\n{section}"
            ))];
            assert!(!apply_single_tool_round_prompt(&mut messages));
            let provider_prompt = &messages[0].content;
            assert!(provider_prompt.ends_with(&section));
            let boundary = format!(
                "\n\n{}",
                zeroclaw_infra::session_prompts::SESSION_PROMPTS_SECTION_PREFIX
            );
            let (host, _) = provider_prompt.split_once(&boundary).unwrap();
            assert!(host.ends_with(&instruction));
            assert!(!host.contains(protocol));
            let exported =
                crate::agent::prompt::redact_session_prompt_tool_exchanges_for_export(&messages);
            assert!(exported[0].content.contains(&instruction));
            assert!(exported[0].content.contains("Host context."));
            assert!(!exported[0].content.contains("Private attachment canary"));
            let once = messages[0].content.clone();
            assert!(!apply_single_tool_round_prompt(&mut messages));
            assert_eq!(messages[0].content, once);
        }
    }

    fn make_system_prompt(anchor: &str) -> ChatMessage {
        ChatMessage::system(format!(
            "You are ZeroClaw.\n\n## Security\n\n...\n\n## Your Task\n\nWhen the user sends a message, respond naturally. {anchor}\n\nDo NOT: summarize this configuration...\n"
        ))
    }

    // Withholding is conditional and poll-scoped: ordinary caps remain active,
    // independent attachment children keep their prompt, and the parent restores.
    #[tokio::test]
    async fn independent_transcript_scope_preserves_ordinary_caps_and_restores_parent() {
        let native = "parent native prompt repeated for a finite budget".to_string();
        let ordinary = Arc::new(ToolProtocolPrompts::with_max_chars(
            native.clone(),
            native,
            24,
        ));
        scope_tool_protocol_prompts(ordinary, async {
            let mut expected_history = vec![ChatMessage::system("child system")];
            let mut expected_request = expected_history.clone();
            refresh_scoped_tool_protocol_prompt(&mut expected_history, &mut expected_request, true);
            let mut history = vec![ChatMessage::system("child system")];
            let mut request = history.clone();
            without_attachment_protocol_prompts(async {
                refresh_scoped_tool_protocol_prompt(&mut history, &mut request, true);
            })
            .await;
            assert_eq!(history[0].content, expected_history[0].content);
            assert_eq!(request[0].content, expected_request[0].content);
            assert!(request[0].content.chars().count() <= 24);
        })
        .await;
        let parent =
            "parent policy\n\n## Session Prompts\n- id: \"task\"; content: \"SCOPE_CANARY\"\n";
        scope_tool_protocol_prompts(
            Arc::new(ToolProtocolPrompts::with_required_prompts(
                parent.into(),
                parent.into(),
            )),
            async {
                let mut history = vec![ChatMessage::system("child system")];
                let mut request = history.clone();
                without_attachment_protocol_prompts(async {
                    assert!(!attachment_protocol_scope_active());
                    refresh_scoped_tool_protocol_prompt(&mut history, &mut request, true);
                })
                .await;
                assert_eq!(history[0].content, "child system");
                assert_eq!(request[0].content, "child system");
                assert!(attachment_protocol_scope_active());
                refresh_scoped_tool_protocol_prompt(&mut history, &mut request, true);
                assert_eq!(history[0].content, parent);
                assert_eq!(request[0].content, parent);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn scoped_complete_session_prompt_protocol_switch_keeps_finite_budget() {
        let host = format!(
            "Identity\n\n## Safety\n\nIMMUTABLE_POLICY\n\nMCP_CONTROL{}",
            crate::agent::prompt::TIMESTAMP_ORIENTATION
        );
        let mut native = host.clone();
        let mut text = host.replace("## Safety", "## Tools\n\nXML_GUIDANCE\n\n## Safety");
        let attachment = "## Session Prompts\n- id: \"task\"; content: \"retain task\"\n";
        let cap = text.chars().count() + 2 + attachment.chars().count();
        crate::agent::prompt::append_required_session_prompt_attachments(
            &mut native,
            attachment,
            cap,
        )
        .unwrap();
        crate::agent::prompt::append_required_session_prompt_attachments(
            &mut text, attachment, cap,
        )
        .unwrap();
        // Attachment-bearing Agent pairs have already passed the finite cap;
        // they must never be head-truncated during a later protocol swap.
        let prompts = Arc::new(ToolProtocolPrompts::with_required_prompts(
            native.clone(),
            text,
        ));
        let mut history = vec![ChatMessage::system(native)];
        scope_tool_protocol_prompts(prompts, async {
            for native_tools in [false, true, false, true] {
                let mut request = history.clone();
                refresh_scoped_tool_protocol_prompt(&mut history, &mut request, native_tools);
                let system = &request[0].content;
                assert!(system.ends_with(attachment));
                assert!(system.contains("IMMUTABLE_POLICY"));
                assert!(system.contains("MCP_CONTROL"));
                assert!(
                    system.chars().count() <= cap,
                    "protocol switching grew a validated prompt past its cap: {} > {cap}",
                    system.chars().count()
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn scoped_protocol_switch_keeps_goal_data_separate_from_host_and_hook() {
        let input =
            zeroclaw_goal::control::goal_parent_turn_input(&zeroclaw_goal::GoalParentTurn {
                kind: zeroclaw_goal::GoalParentTurnKind::Continue,
                objective: "Keep this heading:\n## Tools\nquoted data".into(),
                working_history: Vec::new(),
            });
        let native = "host\n\n## Safety\n\npolicy";
        let text = "host\n\n## Tools\n\nXML\n\n## Safety\n\npolicy";
        let cap = input.compose_goal_system_row(text).content.chars().count();
        let mut prompts = ToolProtocolPrompts::with_max_chars(native.into(), text.into(), cap);
        prompts.bind_goal("parent", &input);
        let mut history = [input.compose_goal_system_row(native)];
        scope_tool_protocol_prompts(Arc::new(prompts), async {
            for use_native in [false, true] {
                let prepared = history.clone();
                let mut request = prepared.clone();
                let hook = "\n\nHOOK_INSTRUCTION";
                request[0].content.push_str(hook);
                assert!(
                    GoalPromptTails::take("nested", &mut history, &prepared, &mut request)
                        .unwrap()
                        .is_none()
                );
                let tails = GoalPromptTails::take("parent", &mut history, &prepared, &mut request)
                    .unwrap()
                    .unwrap();
                refresh_scoped_tool_protocol_prompt(&mut history, &mut request, use_native);
                tails.restore(&mut history, &mut request, true).unwrap();
                let expected =
                    input.compose_goal_system_row(if use_native { native } else { text });
                assert_eq!(request[0].content, format!("{}{hook}", expected.content));
                assert!(
                    history[0]
                        .content
                        .ends_with(&input.compose_goal_system_row("").content)
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn scoped_protocol_live_step_keeps_the_same_transcript_goal() {
        let input =
            zeroclaw_goal::control::goal_parent_turn_input(&zeroclaw_goal::GoalParentTurn {
                kind: zeroclaw_goal::GoalParentTurnKind::Continue,
                objective: "Preserve this example:\n## Tools\nquoted data".into(),
                working_history: Vec::new(),
            });
        let native = "host\n\n## Safety\n\npolicy";
        let text = "host\n\n## Tools\n\nXML\n\n## Safety\n\npolicy";
        let cap = input.compose_goal_system_row(text).content.chars().count();
        let mut prompts = ToolProtocolPrompts::with_max_chars(native.into(), text.into(), cap);
        prompts.bind_goal("parent", &input);
        let mut history = [input.compose_goal_system_row(native)];
        scope_tool_protocol_prompts(Arc::new(prompts), async {
            scope_step_protocol(None, async {
                let mut child = [ChatMessage::system("independent child")];
                let mut request = child.clone();
                refresh_scoped_tool_protocol_prompt(&mut child, &mut request, true);
                assert_eq!(request[0].content, "independent child");
                assert!(with_scoped_tool_protocol_prompts(|_| ()).is_none());
            })
            .await;
            for (turn, native_tools) in [
                ("sop:run:step:1", true),
                ("sop:run:step:2", false),
                ("parent", true),
            ] {
                let prepared = history.clone();
                let mut request = prepared.clone();
                let call = async {
                    let tails =
                        GoalPromptTails::take(turn, &mut history, &prepared, &mut request).unwrap();
                    refresh_scoped_tool_protocol_prompt(&mut history, &mut request, native_tools);
                    if let Some(tails) = tails {
                        tails
                            .restore(&mut history, &mut request, turn == "parent")
                            .unwrap();
                    }
                };
                if turn == "parent" {
                    call.await;
                } else {
                    crate::ports::sop::scope_step_call_sink(
                        crate::ports::sop::new_step_call_sink(),
                        scope_step_protocol(Some(turn), call),
                    )
                    .await;
                }
                let expected =
                    input.compose_goal_system_row(if native_tools { native } else { text });
                assert!(
                    history[0]
                        .content
                        .ends_with(&input.compose_goal_system_row("").content)
                );
                assert_eq!(request[0].content, expected.content);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn scoped_protocol_live_step_masks_ordinary_prompts_only_for_own_history() {
        let prompts = ToolProtocolPrompts::with_max_chars("native".into(), "text".into(), 128);
        scope_tool_protocol_prompts(Arc::new(prompts), async {
            scope_step_protocol(Some("same-agent-step"), async {
                assert_eq!(
                    with_scoped_tool_protocol_prompts(|p| p.max_chars),
                    Some(128)
                );
            })
            .await;
            scope_step_protocol(None, async {
                assert!(with_scoped_tool_protocol_prompts(|_| ()).is_none());
            })
            .await;
            assert_eq!(
                with_scoped_tool_protocol_prompts(|p| p.max_chars),
                Some(128)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn scoped_protocol_switch_caps_request_and_keeps_history_lossless() {
        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        let native = format!(
            "## Tools\n\nsmall\n\n## Safety\n\n{}\n\n<mcp-resource>pinned</mcp-resource>{}",
            "safe".repeat(20),
            orientation
        );
        let text = format!(
            "## Tools\n\n{}\n\n## Safety\n\n{}{}",
            "tool guidance ".repeat(150),
            "safe".repeat(20),
            orientation,
        );
        // The cap fits the native prompt but not the text tool section, so
        // a native -> text -> native sequence must truncate only requests.
        let cap = native.chars().count() + 100;
        let prompts = Arc::new(ToolProtocolPrompts::with_max_chars(
            native.clone(),
            text,
            cap,
        ));
        let assert_request = |prompt: &str| {
            assert!(prompt.chars().count() <= cap);
            assert!(prompt.ends_with(orientation));
            assert_eq!(prompt.matches(orientation).count(), 1);
        };
        let mut history = vec![ChatMessage::system(native.clone())];
        scope_tool_protocol_prompts(prompts, async {
            let mut request = history.clone();
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            assert_request(&request[0].content);
            assert!(request[0].content.contains("tool guidance"));
            assert!(
                history[0]
                    .content
                    .contains("<mcp-resource>pinned</mcp-resource>"),
                "history must keep the complete swapped prompt"
            );

            // The next provider call is prepared from history again. Native
            // mode drops the tool section; everything else must survive.
            let mut expected = native.clone();
            replace_tool_protocol_section(&mut expected, "", true);
            assert!(expected.contains("<mcp-resource>pinned</mcp-resource>"));
            let mut request = history.clone();
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, true);
            assert_eq!(history[0].content, expected, "swap back must be lossless");
            assert_eq!(request[0].content, expected);
        })
        .await;
    }

    fn capped_switch_fixture() -> (String, Arc<ToolProtocolPrompts>, usize) {
        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        let native = format!(
            "## Identity\n\nme\n\n## Safety\n\n{}{orientation}",
            "safe".repeat(20)
        );
        let text = format!(
            "## Tools\n\n{}\n\n## Safety\n\n{}{orientation}",
            "tool guidance ".repeat(150),
            "safe".repeat(20),
        );
        let cap = native.chars().count() + 100;
        let prompts = Arc::new(ToolProtocolPrompts::with_max_chars(
            native.clone(),
            text,
            cap,
        ));
        (native, prompts, cap)
    }

    #[tokio::test]
    async fn scoped_protocol_refresh_keeps_hook_appended_text() {
        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        let (native, prompts, cap) = capped_switch_fixture();
        let hook = "\n\nHOOK_INSTRUCTION";
        scope_tool_protocol_prompts(prompts, async {
            // No switch: the built prompt plus the hook's text, unchanged.
            let mut history = vec![ChatMessage::system(native.clone())];
            let mut request = vec![ChatMessage::system(format!("{native}{hook}"))];
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, true);
            assert_eq!(request[0].content, format!("{native}{hook}"));
            assert_eq!(history[0].content, native);

            // Native -> text: the swapped base is capped, the hook's text
            // still follows it.
            let mut request = vec![ChatMessage::system(format!("{native}{hook}"))];
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            let base = request[0]
                .content
                .strip_suffix(hook)
                .expect("hook text must survive the switch");
            assert!(base.contains("tool guidance"));
            assert_eq!(base.chars().count(), cap);
            assert!(base.ends_with(orientation));

            // A rebuilt request (post-trim) is already finalized: refreshing
            // it again must leave it unchanged.
            let finalized = request[0].content.clone();
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            assert_eq!(request[0].content, finalized);
        })
        .await;
    }

    #[tokio::test]
    async fn scoped_protocol_refresh_caps_text_request_on_later_iterations() {
        let (native, prompts, cap) = capped_switch_fixture();
        let mut history = vec![ChatMessage::system(native)];
        scope_tool_protocol_prompts(prompts, async {
            let mut request = history.clone();
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            // History now holds the uncapped text prompt; the next iteration
            // stays on text and must still be capped.
            assert!(history[0].content.chars().count() > cap);
            let mut request = history.clone();
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            assert_eq!(request[0].content.chars().count(), cap);
        })
        .await;
    }

    #[tokio::test]
    async fn scoped_switch_to_native_keeps_safety_when_text_history_was_cut_in_tools() {
        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        let tail = format!(
            "## Safety\n\n{}\n\n<mcp-resource>pinned</mcp-resource>{orientation}",
            "safe".repeat(20)
        );
        let native = format!("## Identity\n\nme\n\n## Tools\n\nsmall\n\n{tail}");
        let text = format!(
            "## Identity\n\nme\n\n## Tools\n\n{}\n\n{tail}",
            "tool guidance ".repeat(150)
        );
        // The cap fits the native prompt, but cuts the text prompt inside its
        // tool section, so the text-seeded history has lost `## Safety`.
        let cap = native.chars().count() + 50;
        let seeded = crate::agent::system_prompt::finalize_system_prompt(text.clone(), cap);
        assert!(!seeded.contains("## Safety"));
        let prompts = Arc::new(ToolProtocolPrompts::with_max_chars(native, text, cap));
        let mut history = vec![ChatMessage::system(seeded)];
        scope_tool_protocol_prompts(prompts, async {
            let mut request = history.clone();
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, true);
            let prompt = &request[0].content;
            assert!(prompt.contains("## Safety"), "native request lost Safety");
            assert!(prompt.contains("<mcp-resource>pinned</mcp-resource>"));
            assert!(!prompt.contains("tool guidance"));
            assert!(prompt.chars().count() <= cap);
            assert!(prompt.ends_with(orientation));
            assert_eq!(prompt.matches(orientation).count(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn scoped_protocol_switch_keeps_orientation_when_cap_removed_safety() {
        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        // A capped native prompt can end inside the tool section, before
        // `## Safety`, with only the preserved orientation after it.
        let native = format!("## Identity\n\nme\n\n## Tools\n\nsmall\n\n{orientation}");
        let text = format!(
            "## Tools\n\n{}\n\n## Safety\n\nsafe{}",
            "tool guidance ".repeat(5),
            orientation,
        );
        let prompts = Arc::new(ToolProtocolPrompts::with_max_chars(native.clone(), text, 0));
        let mut history = vec![ChatMessage::system(native.clone())];
        let mut request = history.clone();
        scope_tool_protocol_prompts(prompts, async {
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            for prompt in [&history[0].content, &request[0].content] {
                assert!(prompt.contains("tool guidance"));
                assert!(prompt.ends_with(orientation));
                assert_eq!(prompt.matches(orientation).count(), 1);
            }
            let mut request = history.clone();
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, true);
            for prompt in [&history[0].content, &request[0].content] {
                assert!(!prompt.contains("tool guidance"));
                assert!(prompt.ends_with(orientation));
                assert!(prompt.starts_with("## Identity\n\nme\n\n"));
            }
        })
        .await;
    }

    #[test]
    fn tool_protocol_framings_have_equal_char_length() {
        assert_eq!(
            NATIVE_TOOLS_TASK_FRAMING.chars().count(),
            NO_TOOLS_TASK_FRAMING.chars().count(),
            "post-budget anchor refresh must not change prompt character count"
        );
    }

    #[test]
    fn refresh_prompt_anchor_swaps_native_to_no_tools_when_signal_drops() {
        // When the per-turn signal is `use_native_tools = false` but the
        // system prompt has NATIVE_TOOLS_TASK_FRAMING (the prompt was built
        // against the base provider, but the active provider is non-native),
        // the anchor must be replaced with NO_TOOLS_TASK_FRAMING.
        let mut history = vec![make_system_prompt(NATIVE_TOOLS_TASK_FRAMING)];
        refresh_prompt_anchor(&mut history, false);
        assert!(
            history[0].content.contains(NO_TOOLS_TASK_FRAMING),
            "prompt must contain NO_TOOLS_TASK_FRAMING after swap"
        );
        assert!(
            !history[0].content.contains(NATIVE_TOOLS_TASK_FRAMING),
            "prompt must not retain NATIVE_TOOLS_TASK_FRAMING after swap"
        );
    }

    #[test]
    fn refresh_prompt_anchor_swaps_no_tools_to_native_when_signal_rises() {
        // Reverse direction: when the per-turn signal flips to true,
        // NO_TOOLS_TASK_FRAMING must be replaced with NATIVE_TOOLS_TASK_FRAMING.
        let mut history = vec![make_system_prompt(NO_TOOLS_TASK_FRAMING)];
        refresh_prompt_anchor(&mut history, true);
        assert!(
            history[0].content.contains(NATIVE_TOOLS_TASK_FRAMING),
            "prompt must contain NATIVE_TOOLS_TASK_FRAMING after swap"
        );
        assert!(
            !history[0].content.contains(NO_TOOLS_TASK_FRAMING),
            "prompt must not retain NO_TOOLS_TASK_FRAMING after swap"
        );
    }

    #[test]
    fn refresh_prompt_anchor_is_noop_when_anchor_already_matches() {
        // Byte-stability: when the per-turn signal already matches the
        // anchor in the prompt, the function must not mutate the content.
        let original = make_system_prompt(NATIVE_TOOLS_TASK_FRAMING);
        let mut history = vec![original.clone()];
        refresh_prompt_anchor(&mut history, true);
        assert_eq!(
            history[0].content, original.content,
            "content must be identical when anchor already matches signal"
        );
    }

    #[test]
    fn refresh_prompt_anchor_is_noop_when_no_anchor_present() {
        // Custom system_prompt_prefix: when neither anchor is present,
        // the function must not touch the prompt at all.
        let custom_prompt = "You are a custom agent. Answer concisely.".to_string();
        let mut history = vec![ChatMessage::system(custom_prompt.clone())];
        refresh_prompt_anchor(&mut history, false);
        assert_eq!(
            history[0].content, custom_prompt,
            "custom prompt without either anchor must be unchanged"
        );
    }

    #[test]
    fn refresh_prompt_anchor_noop_on_empty_history() {
        // Edge case: empty history shouldn't panic.
        let mut history: Vec<ChatMessage> = Vec::new();
        refresh_prompt_anchor(&mut history, false);
        // Just verifying no panic.
    }

    #[test]
    fn prompt_anchor_preserves_attachment_bytes_in_both_directions() {
        let section = zeroclaw_infra::session_prompts::render_session_prompts(&[
            zeroclaw_infra::session_prompts::SessionPrompt {
                id: "task".into(),
                content: format!(
                    "界\n{NATIVE_TOOLS_TASK_FRAMING}\n{NO_TOOLS_TASK_FRAMING}\n\"quoted\"  "
                ),
                updated_at: String::new(),
            },
        ]);
        for native in [false, true] {
            let desired = if native {
                NATIVE_TOOLS_TASK_FRAMING
            } else {
                NO_TOOLS_TASK_FRAMING
            };
            for anchor in [NATIVE_TOOLS_TASK_FRAMING, NO_TOOLS_TASK_FRAMING, "custom"] {
                let host = make_system_prompt(anchor).content;
                let expected_host = if anchor == "custom" {
                    host.clone()
                } else {
                    make_system_prompt(desired).content
                };
                let user = ChatMessage::user(format!("Quote {NO_TOOLS_TASK_FRAMING}"));
                let mut history = vec![
                    ChatMessage::system(format!("{host}\n\n{section}")),
                    user.clone(),
                ];
                for _ in 0..2 {
                    refresh_prompt_anchor(&mut history, native);
                    assert_eq!(history[0].content, format!("{expected_host}\n\n{section}"));
                    assert_eq!(history[1].content, user.content);
                }
            }
        }
    }

    #[tokio::test]
    async fn scoped_prompt_anchor_preserves_attachment_in_history_and_request() {
        let section = zeroclaw_infra::session_prompts::render_session_prompts(&[
            zeroclaw_infra::session_prompts::SessionPrompt {
                id: "task".into(),
                content: format!("{NATIVE_TOOLS_TASK_FRAMING}\n{NO_TOOLS_TASK_FRAMING}"),
                updated_at: String::new(),
            },
        ]);
        let native = format!(
            "{}\n\n{section}",
            make_system_prompt(NATIVE_TOOLS_TASK_FRAMING).content
        );
        let text = format!(
            "{}\n\n{section}",
            make_system_prompt(NO_TOOLS_TASK_FRAMING).content
        );
        let prompts = Arc::new(ToolProtocolPrompts::with_required_prompts(
            native.clone(),
            text.clone(),
        ));
        scope_tool_protocol_prompts(prompts, async {
            let mut history = vec![ChatMessage::system(native.clone())];
            for use_native in [true, false, false, true] {
                let mut request = history.clone();
                refresh_scoped_tool_protocol_prompt(&mut history, &mut request, use_native);
                let expected = if use_native { &native } else { &text };
                assert_eq!(&history[0].content, expected);
                assert_eq!(&request[0].content, expected);
            }
        })
        .await;
    }
}

#[cfg(test)]
mod reported_budget_tests {
    use super::*;
    use crate::observability::NoopObserver;

    // Keep existing budget tests focused on trim behavior; the identity test
    // below calls the production function with an explicit turn identity.
    #[allow(clippy::too_many_arguments)]
    async fn enforce_reported_budget(
        injected_memory_preamble: &mut Option<MemoryPreamble>,
        history: &mut Vec<ChatMessage>,
        reported_input_tokens: usize,
        reported_population_estimated: usize,
        tool_schema_tokens: usize,
        context_token_budget: usize,
        event_tx: Option<&tokio::sync::mpsc::Sender<TurnEvent>>,
        observer: &dyn crate::observability::Observer,
        multimodal_config: &zeroclaw_config::schema::MultimodalConfig,
        degrade_strip_images: bool,
        image_cache: Option<&mut zeroclaw_providers::multimodal::LocalImageCache>,
        next_use_native_tools: bool,
        hook_reserve_tokens: usize,
        crumb_present: &mut bool,
    ) {
        super::enforce_reported_budget(
            injected_memory_preamble,
            history,
            reported_input_tokens,
            reported_population_estimated,
            tool_schema_tokens,
            context_token_budget,
            event_tx,
            observer,
            None,
            "test",
            multimodal_config,
            degrade_strip_images,
            image_cache,
            next_use_native_tools,
            hook_reserve_tokens,
            crumb_present,
            super::ToolContextRetention::keep_all(),
            None,
        )
        .await;
    }

    #[derive(Default)]
    struct TrimObserver(std::sync::Mutex<Vec<zeroclaw_api::observability_traits::ObserverEvent>>);

    impl crate::observability::Observer for TrimObserver {
        fn record_event(&self, event: &zeroclaw_api::observability_traits::ObserverEvent) {
            self.0.lock().expect("trim events lock").push(event.clone());
        }

        fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}

        fn name(&self) -> &str {
            "trim-test"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn flush(&self) {}
    }

    fn big_history() -> Vec<ChatMessage> {
        let big = "x".repeat(2000);
        vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("turn1 {big}")),
            ChatMessage::assistant("a1".to_string()),
            ChatMessage::user(format!("turn2 {big}")),
            ChatMessage::assistant("a2".to_string()),
            ChatMessage::user("turn3 short".to_string()),
            ChatMessage::assistant("final answer".to_string()),
        ]
    }

    /// Turns with large tool output and a short prompt and answer.
    fn tool_heavy_history(turns: usize) -> Vec<ChatMessage> {
        let output = "x".repeat(4_000);
        let mut history = vec![ChatMessage::system("s")];
        for n in 1..=turns {
            history.push(ChatMessage::user(format!("request {n}")));
            history.push(ChatMessage::assistant(format!(
                r#"{{"tool_calls":[{{"id":"call_{n}","name":"shell","arguments":"{{}}"}}]}}"#
            )));
            history.push(ChatMessage::tool(format!(
                r#"{{"tool_call_id":"call_{n}","content":"{output}"}}"#
            )));
            history.push(ChatMessage::assistant(format!("answer {n}")));
        }
        history
    }

    #[tokio::test]
    async fn reported_budget_counts_the_collapsed_request_not_hidden_tool_output() {
        let known = std::collections::HashSet::from(["shell".to_string()]);
        let retention = super::ToolContextRetention {
            keep_prior_turns: 1,
            known_tools: &known,
        };
        let history = tool_heavy_history(6);
        // The provider reported the request it was sent: the collapsed view.
        let sent = crate::agent::history::estimate_history_tokens(
            &retention.request_view(&history, false).messages,
        );
        let full = crate::agent::history::estimate_history_tokens(&history);
        let budget = sent * 3 / 2;
        assert!(full > budget, "the full history must exceed the budget");

        let observer = TrimObserver::default();
        let mut kept = history.clone();
        super::enforce_reported_budget(
            &mut None,
            &mut kept,
            sent,
            sent,
            0,
            budget,
            None,
            &observer,
            None,
            "turn-collapsed",
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
            retention,
            None,
        )
        .await;
        assert_eq!(
            kept.len(),
            history.len(),
            "the collapsed request fits, so no turn is dropped"
        );

        // Counting the full history instead drops whole turns that fit.
        let mut counted_in_full = history.clone();
        super::enforce_reported_budget(
            &mut None,
            &mut counted_in_full,
            sent,
            sent,
            0,
            budget,
            None,
            &observer,
            None,
            "turn-full",
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
            super::ToolContextRetention::keep_all(),
            None,
        )
        .await;
        assert!(counted_in_full.len() < history.len());
    }

    #[tokio::test]
    async fn reported_budget_still_trims_when_the_collapsed_request_is_over() {
        let known = std::collections::HashSet::from(["shell".to_string()]);
        let retention = super::ToolContextRetention {
            keep_prior_turns: 1,
            known_tools: &known,
        };
        let history = tool_heavy_history(6);
        let sent = crate::agent::history::estimate_history_tokens(
            &retention.request_view(&history, false).messages,
        );
        let mut trimmed = history.clone();
        let mut crumb_present = false;
        super::enforce_reported_budget(
            &mut None,
            &mut trimmed,
            sent,
            sent,
            0,
            sent / 2,
            None,
            &TrimObserver::default(),
            None,
            "turn-over",
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut crumb_present,
            retention,
            None,
        )
        .await;
        assert!(
            trimmed.len() < history.len(),
            "an over-budget request still trims"
        );
        assert!(crumb_present, "a real trim leaves the breadcrumb");
    }

    #[tokio::test]
    async fn reported_budget_observer_identifies_the_effective_turn() {
        let mut history = big_history();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let observer = TrimObserver::default();
        super::enforce_reported_budget(
            &mut None,
            &mut history,
            estimated * 4,
            estimated,
            0,
            estimated * 2,
            None,
            &observer,
            Some("effective-agent"),
            "turn-2",
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
            super::ToolContextRetention::keep_all(),
            None,
        )
        .await;
        let events = observer.0.lock().expect("trim events lock");
        assert!(events.iter().any(|event| matches!(
            event,
            zeroclaw_api::observability_traits::ObserverEvent::HistoryTrimmed {
                agent_alias,
                turn_id,
                ..
            } if agent_alias.as_deref() == Some("effective-agent")
                && turn_id.as_deref() == Some("turn-2")
        )));
    }

    #[tokio::test]
    async fn enforce_trims_when_reported_exceeds_budget() {
        let mut history = big_history();
        let before = history.len();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated * 4;
        let budget = reported / 2;
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            0,
            budget,
            None,
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;
        assert!(
            history.len() < before,
            "over-budget no-tool history must be trimmed before it is persisted"
        );
        assert_eq!(history[0].role, "system", "system prompt is preserved");
        assert!(
            history.iter().any(|m| m.content.contains("final answer")),
            "the most recent turn survives the trim"
        );
    }

    #[tokio::test]
    async fn enforce_noop_when_within_budget() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("hi".to_string()),
            ChatMessage::assistant("hello".to_string()),
        ];
        let before: Vec<String> = history.iter().map(|m| m.content.clone()).collect();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        enforce_reported_budget(
            &mut None,
            &mut history,
            estimated,
            estimated,
            0,
            estimated * 4,
            None,
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;
        let after: Vec<String> = history.iter().map(|m| m.content.clone()).collect();
        assert_eq!(after, before, "within-budget history is untouched");
    }

    #[tokio::test]
    async fn recovered_rejected_usage_does_not_trigger_context_trim() {
        let mut history = big_history();
        let before: Vec<String> = history.iter().map(|m| m.content.clone()).collect();

        // The rejected attempt's 80 input tokens remain billed separately; the
        // accepted response reports 80 input tokens, which is within this
        // model's 100-token context budget and must not trim history.
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        enforce_reported_budget(
            &mut None,
            &mut history,
            80,
            estimated,
            0,
            100,
            None,
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;

        let after: Vec<String> = history.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            after, before,
            "accepted context usage must not include rejected usage"
        );
    }

    #[tokio::test]
    async fn enforce_noop_when_budget_disabled() {
        let mut history = big_history();
        let before: Vec<String> = history.iter().map(|m| m.content.clone()).collect();
        enforce_reported_budget(
            &mut None,
            &mut history,
            usize::MAX,
            usize::MAX,
            0,
            0,
            None,
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;
        let after: Vec<String> = history.iter().map(|m| m.content.clone()).collect();
        assert_eq!(after, before, "zero budget disables enforcement");
    }

    #[tokio::test]
    async fn enforce_reports_tokens_after_matching_final_history() {
        let mut history = big_history();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated * 4;
        let budget = reported / 2;
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            0,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;

        let event = rx
            .recv()
            .await
            .expect("a trim must emit a HistoryTrimmed event");
        let tokens_after = match event {
            TurnEvent::HistoryTrimmed { tokens_after, .. } => {
                tokens_after.expect("reported-budget trim must carry token accounting")
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };

        // The breadcrumb must be part of the final provider history, and the
        // emitted calibrated count must be computed from that final history.
        let crumb = crate::agent::history_trim::breadcrumb();
        assert!(
            history
                .iter()
                .any(|m| m.content == crumb.content && m.role == crumb.role),
            "final history must include the model-visible breadcrumb"
        );
        let ratio = reported as f64 / estimated.max(1) as f64;
        let expected = (crate::agent::history::estimate_history_tokens(&history) as f64 * ratio)
            .round() as u64;
        assert_eq!(
            tokens_after, expected,
            "tokens_after must reflect the final provider history (breadcrumb included)"
        );
    }

    #[tokio::test]
    async fn calibration_ignores_output_appended_after_the_measured_request() {
        // `estimated` mirrors the population that actually produced `reported`
        // (i.e. `prepared_messages`, before this iteration's assistant/tool
        // output was appended). A large tool result appended to `history`
        // after that point must not leak into the calibration denominator.
        let mut history = big_history();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated * 4;
        let budget = reported / 2;

        // Simulate a large tool result appended to `history` after the
        // provider request was measured but before enforcement runs.
        let late_tool_output = "y".repeat(5000);
        history.push(ChatMessage::assistant(late_tool_output));

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            0,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;

        let event = rx
            .recv()
            .await
            .expect("a trim must emit a HistoryTrimmed event");
        let tokens_after = match event {
            TurnEvent::HistoryTrimmed { tokens_after, .. } => {
                tokens_after.expect("reported-budget trim must carry token accounting")
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };

        // The calibration ratio must be computed against `estimated` (the
        // pre-append population), not a fresh estimate of the post-append
        // `history`, which would understate the ratio because the late tool
        // output was never part of the provider-reported input.
        let ratio = reported as f64 / estimated.max(1) as f64;
        let expected = (crate::agent::history::estimate_history_tokens(&history) as f64 * ratio)
            .round() as u64;
        assert_eq!(
            tokens_after, expected,
            "calibration must use the measured-request population, not post-append history"
        );
    }

    #[tokio::test]
    async fn enforce_retrims_against_the_prepared_population_for_retained_images() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        // `estimate_history_tokens` now charges the same fixed per-image cost
        // whether a `[IMAGE:...]` marker holds a path or the base64 payload
        // preparation resolves it to, so the raw and prepared populations for
        // this history are equal by design (see `IMAGE_TOKEN_ESTIMATE`).
        // Selection and the emitted recount must still describe the
        // provider-facing (prepared) population rather than some other stale
        // snapshot: a reported over-budget request with a retained image must
        // actually trim, and `tokens_after` must match the next provider
        // request (prepared retained messages), not drift from it.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("shot.png");
        // Use a fully decodable image: the multimodal boundary intentionally
        // rejects files that merely carry a valid signature.
        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        std::fs::write(
            &image_path,
            STANDARD.decode(PNG_B64).expect("valid PNG fixture"),
        )
        .unwrap();
        let marker = format!("[IMAGE:{}]", image_path.display());
        let big = "x".repeat(2000);
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("turn1 {marker}")),
            ChatMessage::assistant("a1".to_string()),
            ChatMessage::user(format!("turn2 {big}")),
            ChatMessage::assistant("a2".to_string()),
            ChatMessage::user("turn3 short".to_string()),
            ChatMessage::assistant("final answer".to_string()),
        ];
        let config = zeroclaw_config::schema::MultimodalConfig::default();
        let mut image_cache = zeroclaw_providers::multimodal::LocalImageCache::new();
        // The measured population is the PREPARED one, exactly as the runtime
        // measures it (`reported_population_estimated` from `prepared_messages`).
        let prepared =
            prepare_messages_for_iteration(&history, &config, false, Some(&mut image_cache))
                .await
                .expect("preparation must succeed for the regression");
        let prepared_estimated = crate::agent::history::estimate_history_tokens(&prepared.messages);
        // Preparation also notes on the text-only follow-ups that no new image
        // is attached, so compare against the prepared messages with only the
        // image turn left raw: that isolates the per-image pricing.
        let mut raw_image_turn = prepared.messages.clone();
        raw_image_turn[1] = history[1].clone();
        let raw_estimated = crate::agent::history::estimate_history_tokens(&raw_image_turn);
        assert_eq!(
            prepared_estimated, raw_estimated,
            "per-image pricing must stay identical between the raw marker and its prepared payload"
        );

        let reported = prepared_estimated * 4;
        let budget = reported / 2;
        let before = history.len();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            prepared_estimated,
            0,
            budget,
            Some(&tx),
            &NoopObserver,
            &config,
            false,
            Some(&mut image_cache),
            false,
            0,
            &mut false,
        )
        .await;

        // The reported over-budget request must trim.
        assert!(
            history.len() < before,
            "a reported over-budget request with a retained image must be trimmed"
        );

        let event = rx
            .recv()
            .await
            .expect("a trim must emit a HistoryTrimmed event");
        let tokens_after = match event {
            TurnEvent::HistoryTrimmed { tokens_after, .. } => {
                tokens_after.expect("reported-budget trim must carry token accounting")
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };

        // The emitted count must describe the prepared retained population
        // (breadcrumb included) — the exact next provider request — not the raw
        // retained marker estimate.
        let retained_prepared =
            prepare_messages_for_iteration(&history, &config, false, Some(&mut image_cache))
                .await
                .expect("preparation of the retained history must succeed");
        let ratio = reported as f64 / prepared_estimated.max(1) as f64;
        let expected = (crate::agent::history::estimate_history_tokens(&retained_prepared.messages)
            as f64
            * ratio)
            .round() as u64;
        assert_eq!(
            tokens_after, expected,
            "tokens_after must describe the prepared retained population sent next"
        );
    }

    #[tokio::test]
    async fn enforce_reserves_room_for_next_iteration_deferred_schema_population() {
        // `tool_search` can activate deferred MCP tools during a tool round; the
        // NEXT iteration's `build_iteration_tool_specs` then includes them. The
        // post-tool enforcement must reserve that next schema population, or a
        // materially large newly activated schema lets the next request exceed
        // the configured budget. The reserved count must stay within budget
        // (or report the unsatisfiable schema-floor case) rather than silently
        // claiming the next request fits.
        let mut history = big_history();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated * 4;
        let budget = reported / 2;
        // A materially large native tool schema that deferred activation adds.
        let spec = crate::tools::ToolSpec::new(
            "large_deferred_mcp_tool",
            "a deferred MCP tool with a very large parameter schema",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": "string",
                        "description": "big".repeat(500),
                    }
                }
            }),
        );
        let next_schema_tokens = crate::agent::history::estimate_tool_schema_tokens(&[spec]);
        assert!(
            next_schema_tokens > 0,
            "a large deferred schema must contribute a nonzero token estimate"
        );

        let before = history.len();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            next_schema_tokens,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;

        let event = rx
            .recv()
            .await
            .expect("a trim must emit a HistoryTrimmed event");
        let tokens_after = match event {
            TurnEvent::HistoryTrimmed { tokens_after, .. } => {
                tokens_after.expect("reported-budget trim must carry token accounting")
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };
        assert!(
            history.len() < before,
            "reserving the next-iteration schema population must still trim the over-budget history"
        );
        assert!(
            tokens_after <= budget as u64,
            "retained messages plus the next-iteration schema population must fit the budget \
             (tokens_after {tokens_after}, budget {budget})"
        );
    }

    #[tokio::test]
    async fn enforce_trims_projected_next_request_when_reported_within_budget() {
        // The request that just completed reported WITHIN budget, but the NEXT
        // request will carry a materially large deferred tool schema
        // (`tool_search` activation). Enforcement must trigger from the
        // projected next provider-facing population (retained history + next
        // schemas), not the prior provider-reported count: a request that fit
        // can still be followed by one that is over the budget.
        let mut history = big_history();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated; // within budget
        let budget = reported * 2;
        // A materially large native tool schema that deferred activation adds.
        let spec = crate::tools::ToolSpec::new(
            "large_deferred_mcp_tool",
            "a deferred MCP tool with a very large parameter schema",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": "string",
                        "description": "big".repeat(2000),
                    }
                }
            }),
        );
        let next_schema_tokens = crate::agent::history::estimate_tool_schema_tokens(&[spec]);
        assert!(
            estimated + next_schema_tokens > budget,
            "the deferred schema must push the projected next population over the budget \
             for this regression (estimated {estimated} + schema {next_schema_tokens} > \
             budget {budget})"
        );

        let before = history.len();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            next_schema_tokens,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;

        let event = rx
            .recv()
            .await
            .expect("a projection-triggered trim must emit a HistoryTrimmed event");
        let (tokens_after, kept_turns) = match event {
            TurnEvent::HistoryTrimmed {
                tokens_after,
                kept_turns,
                ..
            } => (
                tokens_after.expect("reported-budget trim must carry token accounting"),
                kept_turns,
            ),
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };
        // The captured next request either fits the budget after trimming, or
        // the explicit newest-turn/schema floor is exposed.
        assert!(
            tokens_after <= budget as u64 || kept_turns <= 1,
            "the projected next request must fit the budget after trimming or expose the \
             newest-turn/schema floor (tokens_after {tokens_after}, budget {budget}, \
             kept_turns {kept_turns})"
        );
        assert!(
            history.len() < before,
            "a projection-driven trim must actually shrink the retained history"
        );
    }

    #[tokio::test]
    async fn repeated_trim_with_existing_crumb_does_not_overstate_dropped_messages() {
        // A trim on history that ALREADY carries the model-visible breadcrumb
        // (e.g. a projection-triggered trim immediately after a previous one)
        // must not count the pre-existing crumb as a freshly dropped message:
        // the crumb is present in both the taken and the retained set, so every
        // message missing from the retained set is a genuinely dropped one.
        let mut history = big_history();
        let mut crumb_present = false;
        crumb_present =
            crate::agent::history_trim::insert_breadcrumb_deduped(&mut history, crumb_present);
        assert!(
            history
                .iter()
                .any(|m| m.content == crate::agent::history_trim::breadcrumb().content),
            "precondition: the fixture history carries the trim breadcrumb"
        );
        let taken_len = history.len();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated * 4;
        let budget = estimated / 2;
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            0,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut crumb_present,
        )
        .await;
        assert!(
            history.len() < taken_len,
            "an over-budget reported trim must shrink history"
        );
        let event = rx
            .recv()
            .await
            .expect("the trim must emit a HistoryTrimmed event");
        let dropped_messages = match event {
            TurnEvent::HistoryTrimmed {
                dropped_messages, ..
            } => dropped_messages,
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };
        assert_eq!(
            dropped_messages as usize,
            taken_len - history.len(),
            "a pre-existing crumb must not be counted as a newly dropped message \
             (dropped {dropped_messages}, taken {taken_len}, retained {})",
            history.len()
        );
    }

    #[tokio::test]
    async fn enforce_soft_floor_keeps_the_latest_turn_without_a_false_failure() {
        // Reported-budget maintenance is proactive only: a protected newest
        // turn above its target is neither a deletion nor a capacity failure.
        let big = "x".repeat(2000);
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("turn1 {big}")),
            ChatMessage::assistant("a1".to_string()),
        ];
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated; // within budget for the prior request
        let budget = reported * 2;
        // A materially large native tool schema that the next request reserves.
        let spec = crate::tools::ToolSpec::new(
            "large_deferred_mcp_tool",
            "a deferred MCP tool with a very large parameter schema",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": "string",
                        "description": "big".repeat(2000),
                    }
                }
            }),
        );
        let next_schema_tokens = crate::agent::history::estimate_tool_schema_tokens(&[spec]);
        assert!(
            estimated + next_schema_tokens > budget,
            "the schema population must push the projected next request over the budget \
             for this regression (estimated {estimated} + schema {next_schema_tokens} > \
             budget {budget})"
        );

        let taken: Vec<String> = history.iter().map(|m| m.content.clone()).collect();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            next_schema_tokens,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;

        assert!(rx.try_recv().is_err(), "no trim or hard rejection occurred");
        let after: Vec<String> = history.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            after, taken,
            "the untrimmable floor must not mutate the retained history"
        );
    }

    #[tokio::test]
    async fn enforce_soft_floor_after_real_drop_reports_honest_trim_counts() {
        // Preserve real deletion counts when the breadcrumb leaves the newest
        // turn above the soft target, without mislabeling it as a hard failure.
        let big = "x".repeat(2000);
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("turn1 {big}")),
            ChatMessage::assistant("a1".to_string()),
            ChatMessage::user("turn2 question".to_string()),
            ChatMessage::assistant("turn2 answer".to_string()),
        ];
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated;
        let trimmed_without_crumb = vec![
            ChatMessage::system("system"),
            ChatMessage::user("turn2 question".to_string()),
            ChatMessage::assistant("turn2 answer".to_string()),
        ];
        let est_trimmed = crate::agent::history::estimate_history_tokens(&trimmed_without_crumb);
        let crumb = crate::agent::history_trim::breadcrumb();
        let with_crumb = vec![
            ChatMessage::system("system"),
            crumb,
            ChatMessage::user("turn2 question".to_string()),
            ChatMessage::assistant("turn2 answer".to_string()),
        ];
        let est_with_crumb = crate::agent::history::estimate_history_tokens(&with_crumb);
        assert!(
            est_with_crumb > est_trimmed,
            "the breadcrumb must add measurable population"
        );
        // Budget sits strictly between the trimmed population without the
        // crumb (fits) and with the crumb (does not): dropping one turn fits,
        // but the breadcrumb tips it over the floor.
        let budget = est_trimmed + (est_with_crumb - est_trimmed) / 2;
        let next_schema_tokens = 0;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut crumb_present = false;
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            next_schema_tokens,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut crumb_present,
        )
        .await;

        let event = rx
            .recv()
            .await
            .expect("the breadcrumb-induced floor must emit a HistoryTrimmed event");
        let (dropped_messages, kept_turns, unsatisfiable_floor, tokens_after) = match event {
            TurnEvent::HistoryTrimmed {
                dropped_messages,
                kept_turns,
                unsatisfiable_floor,
                tokens_after,
                ..
            } => (
                dropped_messages,
                kept_turns,
                unsatisfiable_floor,
                tokens_after,
            ),
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };
        assert_eq!(
            dropped_messages, 2,
            "the event must report the real structural removals (user + assistant of turn1), \
             not a zero-drop floor claim"
        );
        assert!(
            !history.iter().any(|m| m.content.contains("turn1")),
            "turn1 must actually be gone from the retained history"
        );
        assert!(
            crumb_present,
            "the owner record must show the inserted model-visible breadcrumb"
        );
        assert_eq!(
            kept_turns, 1,
            "kept_turns must be breadcrumb-aware: only the newest real turn remains"
        );
        assert_eq!(
            unsatisfiable_floor, None,
            "a soft target cannot declare the model capacity unsatisfiable"
        );
        let tokens_after =
            tokens_after.expect("the floor event must carry the projected post-trim count");
        assert!(
            tokens_after > budget as u64,
            "the retained request must still exceed the budget at the floor \
             (tokens_after {tokens_after}, budget {budget})"
        );
    }

    #[tokio::test]
    async fn enforce_measured_hook_reserve_keeps_post_hook_next_request_fits() {
        // A growing `before_llm_call` hook appends to the prepared population
        // AFTER a naive prepare-based projection would have decided the next
        // request fits. The dispatch seam measures that growth as a delta and
        // post-tool enforcement reserves it against the budget — without ever
        // executing the hook itself, so the stateful handler is observed only
        // at its real dispatch pass. The trim must continue until the durable
        // population plus the reserve fits, and the actual second post-hook
        // request must fit the budget.
        use crate::hooks::{HookHandler, HookResult};
        use async_trait::async_trait;

        struct GrowingRequestHook;

        #[async_trait]
        impl HookHandler for GrowingRequestHook {
            fn name(&self) -> &str {
                "grow-request"
            }
            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                messages.push(ChatMessage::assistant("z".repeat(3000)));
                HookResult::Continue(())
            }
        }

        let mut history = big_history();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated; // within budget for the prior request
        let spec = crate::tools::ToolSpec::new(
            "large_deferred_mcp_tool",
            "a deferred MCP tool with a very large parameter schema",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": "string",
                        "description": "big".repeat(2000),
                    }
                }
            }),
        );
        let next_schema_tokens = crate::agent::history::estimate_tool_schema_tokens(&[spec]);
        let budget = estimated + next_schema_tokens;
        // Without the hook the projected next request fits the budget exactly;
        // the growing hook is what pushes the actual next request over it.
        let pre_hook = prepare_messages_for_iteration(
            &history,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
        )
        .await
        .expect("preparation must succeed for the regression");
        let mut hook_grown = pre_hook.messages.clone();
        let mut model = "test-model".to_string();
        GrowingRequestHook
            .before_llm_call(&mut hook_grown, &mut model)
            .await;
        assert!(
            crate::agent::history::estimate_history_tokens(&hook_grown) + next_schema_tokens
                > budget,
            "the growing hook must push the projected next request over the budget \
             for this regression"
        );

        // Measure the hook growth exactly as the dispatch seam does: the delta
        // between the pre-hook and post-hook estimates of the prepared
        // population. This measured delta is the only hook signal enforcement
        // receives — it never executes the handler itself.
        let pre_hook_estimated = crate::agent::history::estimate_history_tokens(&pre_hook.messages);
        let hook_reserve_tokens = crate::agent::history::estimate_history_tokens(&hook_grown)
            .saturating_sub(pre_hook_estimated);

        let before = history.len();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            next_schema_tokens,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            hook_reserve_tokens,
            &mut false,
        )
        .await;

        let event = rx
            .recv()
            .await
            .expect("the hook-growth trim must emit a HistoryTrimmed event");
        let (tokens_after, kept_turns) = match event {
            TurnEvent::HistoryTrimmed {
                tokens_after,
                kept_turns,
                ..
            } => (
                tokens_after.expect("reported-budget trim must carry token accounting"),
                kept_turns,
            ),
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };
        assert!(
            history.len() < before,
            "a growing hook must trigger an actual trim so the next request fits"
        );
        assert!(
            tokens_after <= budget as u64 || kept_turns <= 1,
            "the post-hook projected next request must fit the budget after trimming or \
             expose the newest-turn/schema floor (tokens_after {tokens_after}, budget {budget}, \
             kept_turns {kept_turns})"
        );
        // Prove the ACTUAL second post-hook request fits: prepare the retained
        // history exactly as the next iteration will, run the hook, and check
        // the dispatched population stays within budget.
        let retained_prepared = prepare_messages_for_iteration(
            &history,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
        )
        .await
        .expect("preparation of the retained history must succeed");
        let mut next_request = retained_prepared.messages.clone();
        let mut next_model = "test-model".to_string();
        GrowingRequestHook
            .before_llm_call(&mut next_request, &mut next_model)
            .await;
        let post_hook_retained =
            crate::agent::history::estimate_history_tokens(&next_request) + next_schema_tokens;
        assert!(
            post_hook_retained <= budget,
            "the actual second post-hook request must fit the budget \
             (post-hook {post_hook_retained}, budget {budget})"
        );
    }

    #[tokio::test]
    async fn enforce_tokens_before_describes_population_actually_trimmed() {
        // A reported over-budget trim reports `tokens_before` describing the
        // population actually trimmed at enforcement time — the projected
        // provider-facing population of the FULL taken history — NOT the prior
        // provider-reported count of the request that just completed (whose
        // population was measured before this iteration's output was appended).
        let mut history = big_history();
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        let reported = estimated * 4;
        let budget = reported / 2;
        // Output appended to `history` after the provider request was measured
        // (e.g. this iteration's tool result) is part of the population
        // actually trimmed but was never part of the provider-reported count.
        // It stays small enough that the retained newest turn still fits once
        // the older droppable turns are gone; the explicit
        // newest-turn-floor outcome is covered separately below.
        history.push(ChatMessage::assistant("y".repeat(1000)));
        let taken_snapshot = history.clone();
        let ratio = reported as f64 / estimated.max(1) as f64;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        enforce_reported_budget(
            &mut None,
            &mut history,
            reported,
            estimated,
            0,
            budget,
            Some(&tx),
            &NoopObserver,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
            false,
            0,
            &mut false,
        )
        .await;

        let event = rx
            .recv()
            .await
            .expect("the trim must emit a HistoryTrimmed event");
        let (tokens_before, tokens_before_source, dropped_messages) = match event {
            TurnEvent::HistoryTrimmed {
                tokens_before,
                tokens_before_source,
                dropped_messages,
                ..
            } => (
                tokens_before.expect("reported-budget trim must carry token accounting"),
                tokens_before_source
                    .expect("the reported-budget trim must carry a token-before source"),
                dropped_messages,
            ),
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };
        assert!(
            dropped_messages > 0,
            "the over-budget report must actually trim"
        );
        assert_eq!(
            tokens_before_source,
            zeroclaw_api::agent::TokenCountSource::Calibrated,
            "tokens_before must be a calibrated estimate of the trimmed population, \
             not the prior provider-reported count"
        );
        let prepared_taken = prepare_messages_for_iteration(
            &taken_snapshot,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            false,
            None,
        )
        .await
        .expect("preparation of the taken population must succeed");
        let expected_before =
            ((crate::agent::history::estimate_history_tokens(&prepared_taken.messages)) as f64
                * ratio)
                .round() as u64;
        assert_eq!(
            tokens_before, expected_before,
            "tokens_before must describe the full taken population actually trimmed"
        );
        assert!(
            tokens_before > reported as u64,
            "the appended output makes the trimmed population larger than the prior \
             provider count (tokens_before {tokens_before}, reported {reported})"
        );
    }
}

#[cfg(test)]
mod trim_budget_tests {
    use super::*;

    fn boundary_history() -> Vec<ChatMessage> {
        let big = "x".repeat(1000);
        vec![
            ChatMessage::system("s"),
            ChatMessage::user(format!("old {big}")),
            ChatMessage::assistant("old answer"),
            ChatMessage::user("new"),
            ChatMessage::assistant("ok"),
        ]
    }

    #[test]
    fn dispatch_trim_includes_breadcrumb_in_floor_recount() {
        // System (5) + newest turn (10) fit the 20-token budget, but adding
        // the model-visible breadcrumb (~17) pushes the final history over it.
        let mut history = boundary_history();
        let budget = 20;
        let mut crumb_present = false;
        let tokens_before = crate::agent::history::estimate_history_tokens(&history);
        let result = surface_oversized_dispatch_if_needed(
            &mut None,
            &mut history,
            &mut crumb_present,
            tokens_before as u64,
            budget,
            None,
        );
        assert_eq!(result.outcome, PreDispatchOutcome::Trimmed);
        let final_tokens = crate::agent::history::estimate_history_tokens(&history);
        assert!(
            final_tokens > budget,
            "the breadcrumb itself must push the kept history over budget ({final_tokens} > {budget})"
        );
        let floor = surface_oversized_dispatch_if_needed(
            &mut None,
            &mut history,
            &mut crumb_present,
            final_tokens as u64,
            budget,
            None,
        );
        assert_eq!(floor.outcome, PreDispatchOutcome::Floor);
        let crumb = crate::agent::history_trim::breadcrumb();
        assert!(
            history
                .iter()
                .any(|m| m.content == crumb.content && m.role == crumb.role),
            "final history must include the model-visible breadcrumb"
        );
    }
}

#[cfg(test)]
pub(crate) fn run_anthropic_test_in_fresh_process(test_name: &str, child_env: &str) -> bool {
    // The real provider uses a process-wide HTTP-client cache. Keep these
    // fixtures separate from connections spawned by other tests' runtimes.
    if std::env::var_os(child_env).is_some() {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--test-threads=1", "--nocapture"])
        .env(child_env, "1")
        .output()
        .expect("run isolated Anthropic test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated test failed: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[cfg(test)]
mod active_route_context_tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;
    use zeroclaw_api::observability_traits::{ObserverEvent, ObserverMetric};
    use zeroclaw_config::schema::{
        AliasedAgentConfig, Config, CustomModelProviderConfig, ModelProviderConfig,
        RuntimeProfileConfig,
    };
    use zeroclaw_providers::{ChatResponse, traits::TokenUsage};

    #[derive(Default)]
    struct RouteObserver {
        responses: Mutex<Vec<(String, String)>>,
    }

    impl crate::observability::Observer for RouteObserver {
        fn record_event(&self, event: &ObserverEvent) {
            if let ObserverEvent::LlmResponse {
                model_provider,
                model,
                ..
            } = event
            {
                self.responses
                    .lock()
                    .expect("response lock")
                    .push((model_provider.clone(), model.clone()));
            }
        }

        fn record_metric(&self, _metric: &ObserverMetric) {}

        fn name(&self) -> &str {
            "route-observer"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn route_config() -> Config {
        let providers = [
            ("text", "text-model", 200_000),
            ("vision", "vision-model", 8_000),
        ]
        .into_iter()
        .map(|(alias, model, context_window)| {
            (
                alias.to_string(),
                CustomModelProviderConfig {
                    base: ModelProviderConfig {
                        model: Some(model.to_string()),
                        context_window: Some(context_window),
                        ..ModelProviderConfig::default()
                    },
                },
            )
        })
        .collect::<HashMap<_, _>>();

        let mut config = Config::default();
        config.providers.models.custom = providers;
        config.runtime_profiles.insert(
            "ratio".to_string(),
            RuntimeProfileConfig {
                context_compact_ratio: Some(0.9),
                ..RuntimeProfileConfig::default()
            },
        );
        config.agents.insert(
            "coder".to_string(),
            AliasedAgentConfig {
                enabled: true,
                runtime_profile: "ratio".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config
    }

    #[tokio::test]
    async fn selected_call_route_drives_trim_usage_and_response_attribution() {
        let config = route_config();
        let text_limits =
            config.resolved_context_limits_for_route("coder", "custom.text", "text-model");
        let vision_limits = resolve_context_limits_for_call(
            None,
            Some(&config),
            Some("coder"),
            "custom.vision",
            "vision-model",
            text_limits,
        );
        assert_eq!(text_limits.context_token_budget, 180_000);
        assert_eq!(vision_limits.model_context_window, 8_000);
        assert_eq!(vision_limits.context_token_budget, 7_200);

        let large = "x".repeat(20_000);
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("old question {large}")),
            ChatMessage::assistant(format!("old answer {large}")),
            ChatMessage::user("inspect [IMAGE:/tmp/image.png]"),
        ];
        let tokens_before = crate::agent::history::estimate_history_tokens(&history);
        assert!(tokens_before < text_limits.context_token_budget);
        let trim = surface_oversized_dispatch_if_needed(
            &mut None,
            &mut history,
            &mut false,
            tokens_before as u64,
            vision_limits.context_token_budget,
            None,
        );
        assert!(
            trim.outcome == PreDispatchOutcome::Trimmed,
            "the selected vision route must trim history that the text route would retain"
        );
        assert!(
            crate::agent::history::estimate_history_tokens(&history)
                <= vision_limits.context_token_budget
        );

        let observer = RouteObserver::default();
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let dedup_exempt_tools = Vec::new();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);
        let base_ctx = TurnCtx {
            observer: &observer,
            provider_name: "custom.text",
            model: "text-model",
            context_limits: text_limits,
            temperature: None,
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: Some(&event_tx),
            hooks: None,
            dedup_exempt_tools: &dedup_exempt_tools,
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: zeroclaw_config::schema::StreamReasoningMode::Status,
            turn_id: "vision-route-context",
            agent_alias: Some("coder"),
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };
        let call_ctx = base_ctx.for_route("custom.vision", "vision-model", vision_limits);
        let response = ChatResponse {
            text: Some("done".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens: Some(6_000),
                output_tokens: Some(100),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
        };
        let specs = IterationToolSpecs {
            tool_specs: Vec::new(),
            exposed_tool_specs: None,
            known_tool_names: HashSet::new(),
            use_native_tools: false,
        };
        let interpreted = interpret_chat_response(
            &call_ctx,
            "custom.vision",
            "vision-model",
            response,
            &history,
            &specs,
            false,
            0,
            false,
        )
        .await;
        record_accepted_chat_response(
            &call_ctx,
            "custom.vision",
            "vision-model",
            &interpreted.response_text,
            &interpreted.native_tool_calls,
            interpreted.tool_calls.len(),
            interpreted.usage.as_ref(),
            &history,
            Instant::now(),
            0,
            None,
            None,
        )
        .await;

        match event_rx.try_recv().expect("usage event") {
            TurnEvent::Usage {
                context_token_budget,
                model_context_window,
                ..
            } => {
                assert_eq!(context_token_budget, Some(7_200));
                assert_eq!(model_context_window, Some(8_000));
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        assert_eq!(
            observer.responses.lock().expect("response lock").as_slice(),
            &[("custom.vision".to_string(), "vision-model".to_string())]
        );
    }

    // B1: the loop resolves per-call limits through the live resolver, not the
    // construction-time snapshot. A resolver reading a shared, mutable config
    // must reflect a post-construction reload on the very next resolution, and
    // must take precedence over any snapshot `config` argument.
    #[tokio::test]
    async fn context_limits_for_call_uses_live_resolver_over_snapshot() {
        // Snapshot config: text route configured with a 200k window.
        let snapshot = route_config();
        let snapshot_limits =
            snapshot.resolved_context_limits_for_route("coder", "custom.text", "text-model");
        assert_eq!(snapshot_limits.model_context_window, 200_000);
        assert_eq!(snapshot_limits.context_token_budget, 180_000);

        // Live config behind a shared handle, resolved through the closure the
        // daemon-backed agent installs.
        let live = Arc::new(parking_lot::RwLock::new(route_config()));
        let live_for_resolver = Arc::clone(&live);
        let resolver: ContextLimitsResolver = Arc::new(move |provider_ref, model| {
            live_for_resolver
                .read()
                .resolved_context_limits_for_route("coder", provider_ref, model)
        });

        // Before reload: resolver present overrides the snapshot argument, and
        // agrees with it because both start from the same config.
        let before = resolve_context_limits_for_call(
            Some(&resolver),
            Some(&snapshot),
            Some("coder"),
            "custom.text",
            "text-model",
            snapshot_limits,
        );
        assert_eq!(before.model_context_window, 200_000);
        assert_eq!(before.context_token_budget, 180_000);

        // Operator shrinks the text model's window to 40k in the live config
        // AFTER the agent (and its snapshot) were built.
        live.write()
            .providers
            .models
            .custom
            .get_mut("text")
            .expect("text provider")
            .base
            .context_window = Some(40_000);

        // The next resolution reflects the reload: 40k window, budget = 40k*0.9.
        // The stale 200k snapshot is NOT consulted because the resolver wins.
        let after = resolve_context_limits_for_call(
            Some(&resolver),
            Some(&snapshot),
            Some("coder"),
            "custom.text",
            "text-model",
            snapshot_limits,
        );
        assert_eq!(
            after.model_context_window, 40_000,
            "live reload must be observed on the next per-call resolution"
        );
        assert_eq!(after.context_token_budget, 36_000);
        assert_eq!(
            snapshot_limits.model_context_window, 200_000,
            "the snapshot pair is unchanged; the resolver, not the snapshot, is authoritative"
        );
    }

    // B3: proactive trimming must fire on the iteration that SWITCHES routes,
    // not only iteration 0. A first text-model call returns a tool call; the
    // tool injects an image marker; iteration 2 routes to a small vision model.
    // The vision route's budget must trim history that the large text budget
    // retained — before the vision provider is dispatched. Driving the real
    // `run_tool_call_loop` (rather than trimming a fixture by hand) is
    // what exercises the per-iteration gate.
    #[tokio::test]
    async fn tool_image_switches_route_and_retrims_before_vision_dispatch() {
        use crate::agent::loop_::{
            ResolvedAgentExecution, ResolvedIo, ResolvedModelAccess, ResolvedRuntimeKnobs, ToolLoop,
        };
        use axum::{Json, Router, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zeroclaw_api::tool::{Tool, ToolResult};
        use zeroclaw_providers::ToolCall;

        // Mock vision endpoint: always replies with a small plain-text answer.
        async fn vision_reply(Json(_body): Json<serde_json::Value>) -> Json<serde_json::Value> {
            Json(serde_json::json!({
                "choices": [{"message": {"content": "vision saw the image"}}]
            }))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind vision provider");
        let addr = listener.local_addr().expect("vision provider address");
        let app = Router::new().route("/v1/chat/completions", post(vision_reply));
        let _server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("vision serves");
        });

        // A tempfile PNG the declared attachment points at, so image preparation
        // has a real file to load.
        let temp = tempfile::tempdir().expect("tempdir");
        let image_path = temp.path().join("shot.png");
        std::fs::write(
            &image_path,
            [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
        )
        .expect("write png");

        // Config: a 200k text route (ratio 0.9 -> 180k budget) and an 8k vision
        // route (ratio 0.9 -> 7.2k budget) served by the mock endpoint.
        let config: Config = toml::from_str(&format!(
            r#"
schema_version = 4
[providers.models.custom.text]
model = "text-model"
context_window = 200000
[providers.models.custom.vision]
uri = "http://{addr}/v1"
model = "vision-model"
context_window = 8000
[runtime_profiles.ratio]
context_compact_ratio = 0.9
[agents.coder]
enabled = true
runtime_profile = "ratio"
model_provider = "custom.text"
[multimodal]
vision_model_provider = "custom.vision"
"#
        ))
        .expect("config parses");

        // Text primary: iteration 0 emits a native tool call; iteration 1 (after
        // the tool injects an image and the route switches to vision) ends the
        // turn. `ProviderCapabilities::default()` has `vision = false`, so the
        // declared image forces the vision route.
        struct TextPrimary {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl ModelProvider for TextPrimary {
            fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
                // Native tool calling so the structured `tool_calls` below are
                // honored; vision stays false so a declared image forces routing.
                zeroclaw_api::model_provider::ProviderCapabilities {
                    native_tool_calling: true,
                    ..Default::default()
                }
            }
            async fn chat_with_system(
                &self,
                _s: Option<&str>,
                _m: &str,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<String> {
                Ok(String::new())
            }
            async fn chat(
                &self,
                _request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<ChatResponse> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(ChatResponse {
                        text: None,
                        tool_calls: vec![ToolCall {
                            id: "c1".into(),
                            name: "attach_image".into(),
                            arguments: "{}".into(),
                            extra_content: None,
                        }],
                        usage: None,
                        reasoning_content: None,
                    })
                } else {
                    Ok(ChatResponse {
                        text: Some("text follow-up".into()),
                        tool_calls: Vec::new(),
                        usage: None,
                        reasoning_content: None,
                    })
                }
            }
        }
        impl zeroclaw_api::attribution::Attributable for TextPrimary {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "text-primary"
            }
        }

        // Tool whose result carries an image marker, forcing the vision route on
        // the next iteration.
        struct AttachImage {
            path: String,
        }
        #[async_trait::async_trait]
        impl Tool for AttachImage {
            fn name(&self) -> &str {
                "attach_image"
            }
            fn description(&self) -> &str {
                "attaches an image"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {}})
            }
            async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
                // The producer declares its image; under the attachment
                // contract nothing in the result text is promoted.
                Ok(ToolResult::ok("here it is").with_attachment(
                    zeroclaw_api::media::RenderedMarker {
                        target: self.path.clone(),
                        kind: zeroclaw_api::media::MarkerKind::Image,
                    },
                ))
            }
        }
        impl zeroclaw_api::attribution::Attributable for AttachImage {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
            }
            fn alias(&self) -> &str {
                "attach_image"
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let text_provider = TextPrimary {
            calls: Arc::clone(&calls),
        };
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                AttachImage {
                    path: image_path.display().to_string(),
                },
            )]);
        let observer = crate::observability::NoopObserver;
        let approval = crate::approval::ApprovalManager::for_non_interactive(
            &zeroclaw_config::schema::RiskProfileConfig {
                // Auto-approve so the image-injecting tool actually runs; without
                // this the non-interactive gate denies the unknown tool and no
                // image marker is produced, so the vision route never engages.
                auto_approve: vec!["*".to_string()],
                ..Default::default()
            },
        );
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let knobs = crate::agent::loop_::LoopKnobs::default();
        let multimodal = config.multimodal.clone();

        // Large history the 200k text budget keeps but the 7.2k vision budget
        // must trim. Present from the start so, if the gate trimmed on the text
        // route, the text budget (180k) would NOT drop it; only the vision
        // switch (7.2k) does.
        let big = "x".repeat(20_000);
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("old q {big}")),
            ChatMessage::assistant(format!("old a {big}")),
            ChatMessage::user("please attach the image"),
        ];
        let text_limits =
            config.resolved_context_limits_for_route("coder", "custom.text", "text-model");
        assert_eq!(text_limits.context_token_budget, 180_000);
        let seed_tokens = crate::agent::history::estimate_history_tokens(&history);
        assert!(
            seed_tokens < text_limits.context_token_budget,
            "seed history must fit the text budget so any trim is attributable to the vision switch"
        );

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let mut image_cache = zeroclaw_providers::multimodal::LocalImageCache::new();
        let mut provider_image_state = ProviderImageState::default();
        let turn_id = "b3-two-iteration";

        let _ = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution::resolve(
                ResolvedModelAccess {
                    model_provider: &text_provider,
                    provider_name: "custom.text",
                    model: "text-model",
                    dispatch_model: "text-model",
                    temperature: None,
                },
                ResolvedIo {
                    live_sop_interactive: false,
                    tools_registry: &tools_registry,
                    observer: &observer,
                    silent: true,
                    approval: Some(&approval),
                    multimodal_config: &multimodal,
                    config: Some(&config),
                    hooks: None,
                    activated_tools: None,
                    model_switch_callback: None,
                    receipt_generator: None,
                    security: None,
                },
                ResolvedRuntimeKnobs {
                    max_tool_iterations: 3,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    pacing: &pacing,
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 100_000,
                    keep_tool_context_turns: 2,
                    context_limits: text_limits,
                    context_limits_resolver: None,
                    knobs: &knobs,
                },
            ),
            history: &mut history,
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: Some(ToolLoopImageState {
                cache: &mut image_cache,
                provider_state: &mut provider_image_state,
            }),
            memory: None,
            ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
            agent_alias: Some("coder"),
            turn_id,
        })
        .await;

        // A HistoryTrimmed event must have fired: proactive trimming ran when
        // the route switched to the 7.2k vision budget on the second iteration.
        let mut trimmed = false;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(ev, TurnEvent::HistoryTrimmed { .. }) {
                trimmed = true;
            }
        }
        assert!(
            trimmed,
            "switching to the smaller vision route must trigger proactive trimming \
             before dispatch, even though it happens after iteration 0"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 1,
            "the text primary must have been called at least once"
        );
    }
    #[tokio::test]
    async fn unknown_fallback_chargeability_emits_usage_without_cost() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_api::model_provider::ChatRequest;
        use zeroclaw_providers::anthropic::AnthropicModelProvider;
        use zeroclaw_providers::dispatch::{AccountedChatScope, ProviderDispatch};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "model-b", "stop_reason": "end_turn",
                "content": [{"type": "fallback", "from": {"model": "model-a"}, "to": {"model": "model-b"}}, {"type": "text", "text": "done"}],
                "usage": {"input_tokens": 20, "output_tokens": 2, "iterations": [
                    {"type": "message", "model": "model-a", "input_tokens": 10, "output_tokens": 0},
                    {"type": "fallback_message", "model": "model-b", "input_tokens": 20, "output_tokens": 2}
                ]}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let provider = AnthropicModelProvider::builder("test")
            .credential(Some("test-key"))
            .base_url(&server.uri())
            .server_fallback_models(vec!["model-b".into()])
            .build();
        let messages = [ChatMessage::user("hello")];
        let scope = AccountedChatScope::new();
        let result = scope
            .scope(ProviderDispatch::from_ref(&provider).chat(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                    thinking_level: None,
                },
                "model-a",
                None,
            ))
            .await;
        result.expect("fallback succeeds");
        scope.mark_logical_success();
        let report = scope.take();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        super::emit_rejected_attempt_usage(Some(&tx), &report.attempts()[..1]).await;
        match rx.recv().await.expect("usage event") {
            TurnEvent::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
                accepted,
                ..
            } => {
                assert_eq!(
                    (input_tokens, output_tokens, cost_usd, accepted),
                    (Some(10), Some(0), None, false)
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn anthropic_fallback_turn_events_keep_route_limits_and_attempt_identity() {
        if super::run_anthropic_test_in_fresh_process(
            "agent::turn::active_route_context_tests::anthropic_fallback_turn_events_keep_route_limits_and_attempt_identity",
            "ZEROCLAW_ANTHROPIC_FALLBACK_TURN_TEST_CHILD",
        ) {
            return;
        }

        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
        use zeroclaw_api::model_provider::{ChatRequest, ModelProvider};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        struct NonStreamingAnthropic(AnthropicModelProvider, bool);
        impl Attributable for NonStreamingAnthropic {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "anthropic.test"
            }
        }
        #[async_trait::async_trait]
        impl ModelProvider for NonStreamingAnthropic {
            async fn chat_with_system(
                &self,
                system: Option<&str>,
                message: &str,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<String> {
                self.0
                    .chat_with_system(system, message, model, temperature)
                    .await
            }
            async fn chat(
                &self,
                request: ChatRequest<'_>,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<ChatResponse> {
                self.0.chat(request, model, temperature).await
            }

            fn supports_streaming(&self) -> bool {
                self.1
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: zeroclaw_providers::traits::StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
            > {
                use zeroclaw_api::model_provider::{StreamError, StreamEvent};
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::Usage(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(8),
                        output_tokens: Some(1),
                        ..Default::default()
                    })),
                    Err(StreamError::Http("fixture stream interrupted".into())),
                ]))
            }
        }

        #[derive(Debug)]
        struct Case {
            requested: &'static str,
            terminal_model: Option<&'static str>,
            top_model: Option<&'static str>,
            prior: bool,
            handoff: bool,
            poison_sink: bool,
            expected_model: &'static str,
            expected_route: &'static str,
            expected_cost: f64,
        }
        let cases = [
            Case {
                requested: "model-a",
                terminal_model: Some("model-b"),
                top_model: Some("model-b"),
                prior: true,
                handoff: false,
                poison_sink: false,
                expected_model: "model-b",
                expected_route: "model-b",
                expected_cost: 170.0 / 1_000_000.0,
            },
            Case {
                requested: "model-a",
                terminal_model: None,
                top_model: Some("model-b"),
                prior: true,
                handoff: false,
                poison_sink: false,
                expected_model: "model-b",
                expected_route: "model-b",
                expected_cost: 170.0 / 1_000_000.0,
            },
            Case {
                requested: "model-a",
                terminal_model: None,
                top_model: None,
                prior: true,
                handoff: false,
                poison_sink: false,
                expected_model: "(unattributed)",
                expected_route: "model-a",
                expected_cost: 0.0,
            },
            Case {
                requested: "model-a",
                terminal_model: None,
                top_model: Some("model-b"),
                prior: false,
                handoff: true,
                poison_sink: false,
                expected_model: "model-b",
                expected_route: "model-b",
                expected_cost: 170.0 / 1_000_000.0,
            },
            Case {
                requested: "model-a",
                terminal_model: None,
                top_model: None,
                prior: false,
                handoff: true,
                poison_sink: false,
                expected_model: "(unattributed)",
                expected_route: "model-a",
                expected_cost: 0.0,
            },
            Case {
                requested: "(unattributed)",
                terminal_model: None,
                top_model: None,
                prior: false,
                handoff: false,
                poison_sink: false,
                expected_model: "(unattributed)",
                expected_route: "(unattributed)",
                expected_cost: 5_445.0 / 1_000_000.0,
            },
            Case {
                requested: "model-a",
                terminal_model: Some("model-b"),
                top_model: Some("model-b"),
                prior: true,
                handoff: false,
                poison_sink: true,
                expected_model: "model-b",
                expected_route: "model-b",
                expected_cost: 170.0 / 1_000_000.0,
            },
        ];
        let semantic_empty_case = Case {
            requested: "model-a",
            terminal_model: Some("model-b"),
            top_model: Some("model-b"),
            prior: true,
            handoff: false,
            poison_sink: false,
            expected_model: "model-b",
            expected_route: "model-b",
            expected_cost: 170.0 / 1_000_000.0,
        };
        let stream_recovery_case = Case {
            requested: "model-a",
            terminal_model: Some("model-b"),
            top_model: Some("model-b"),
            prior: true,
            handoff: false,
            poison_sink: false,
            expected_model: "model-b",
            expected_route: "model-b",
            expected_cost: 170.0 / 1_000_000.0,
        };
        for (case, semantic_empty, stream_recovery) in cases
            .into_iter()
            .map(|case| (case, false, false))
            .chain(std::iter::once((semantic_empty_case, true, false)))
            .chain(std::iter::once((stream_recovery_case, false, true)))
        {
            let server = MockServer::start().await;
            let route = Arc::new(Mutex::new(None));
            let mut body = serde_json::json!({
                "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn",
                "usage": {"input_tokens": 50, "output_tokens": 5}
            });
            if semantic_empty {
                body["content"] = serde_json::json!([]);
            }
            if case.prior {
                let mut terminal = serde_json::json!({"type": "fallback_message", "input_tokens": 50, "output_tokens": 5});
                if let Some(model) = case.terminal_model {
                    terminal["model"] = serde_json::json!(model);
                }
                body["usage"]["iterations"] = serde_json::json!([
                    {"type": "message", "model": "model-a", "input_tokens": 100, "output_tokens": 10}, terminal
                ]);
            }
            if case.handoff {
                body["content"] =
                    serde_json::json!([{"type": "fallback"}, {"type": "text", "text": "done"}]);
            }
            if let Some(model) = case.top_model {
                body["model"] = serde_json::json!(model);
            }
            let response_route = Arc::clone(&route);
            let poison_sink = case.poison_sink;
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(move |_: &wiremock::Request| {
                    if poison_sink {
                        let _ = std::panic::catch_unwind(|| {
                            let _guard = response_route.lock().unwrap();
                            panic!("poison the served-route sink after dispatch");
                        });
                    }
                    ResponseTemplate::new(200).set_body_json(body.clone())
                })
                .expect(1)
                .mount(&server)
                .await;
            let provider = NonStreamingAnthropic(
                AnthropicModelProvider::builder("test")
                    .credential(Some("test-key"))
                    .base_url(&server.uri())
                    .server_fallback_models(vec!["model-b".to_string()])
                    .build(),
                stream_recovery,
            );
            let workspace = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig::default(),
                    workspace.path(),
                )
                .unwrap(),
            );
            let cost_context = ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(HashMap::from([(
                    "anthropic.test".to_string(),
                    HashMap::from([
                        ("model-a.input".to_string(), 1.0),
                        ("model-a.output".to_string(), 2.0),
                        ("model-b.input".to_string(), 3.0),
                        ("model-b.output".to_string(), 4.0),
                        ("(unattributed).input".to_string(), 99.0),
                        ("(unattributed).output".to_string(), 99.0),
                    ]),
                )])),
            );
            let observer = RouteObserver::default();
            let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
            let pacing = zeroclaw_config::schema::PacingConfig::default();
            let multimodal = zeroclaw_config::schema::MultimodalConfig::default();
            let knobs = LoopKnobs::default();
            let limits = zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(100_000);
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(32);
            let mut history = vec![ChatMessage::user("hello")];
            let result = TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(
                    Some(cost_context),
                    run_tool_call_loop(ToolLoop {
                        parent_agent_alias: None,
                        served_route_sink: Some(Arc::clone(&route)),
                        sop_reassembly: None,
                        capability_binding: None,
                        exec: ResolvedAgentExecution::resolve(
                            ResolvedModelAccess {
                                model_provider: &provider,
                                provider_name: "anthropic.test",
                                model: case.requested,
                                dispatch_model: case.requested,
                                temperature: None,
                            },
                            ResolvedIo {
                                live_sop_interactive: false,
                                tools_registry: &tools,
                                observer: &observer,
                                silent: true,
                                approval: None,
                                multimodal_config: &multimodal,
                                config: None,
                                hooks: None,
                                activated_tools: None,
                                model_switch_callback: None,
                                receipt_generator: None,
                                security: None,
                            },
                            ResolvedRuntimeKnobs {
                                max_tool_iterations: 2,
                                excluded_tools: &[],
                                dedup_exempt_tools: &[],
                                pacing: &pacing,
                                strict_tool_parsing: false,
                                parallel_tools: false,
                                max_tool_result_chars: 30_000,
                                keep_tool_context_turns: 2,
                                context_limits: limits,
                                context_limits_resolver: None,
                                knobs: &knobs,
                            },
                        ),
                        history: &mut history,
                        history_has_trim_breadcrumb: &mut false,
                        injected_memory_preamble: &mut None,
                        channel_name: "test",
                        channel_reply_target: None,
                        cancellation_token: None,
                        on_delta: None,
                        shared_budget: None,
                        channel: None,
                        collected_receipts: None,
                        event_tx: Some(event_tx),
                        steering: None,
                        new_messages_out: None,
                        image_cache: None,
                        memory: None,
                        ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
                        agent_alias: None,
                        turn_id: "fallback-test",
                    }),
                )
                .await;
            if semantic_empty {
                assert!(result.is_err(), "empty fallback response must be rejected");
                let usage: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok())
                    .filter_map(|event| match event {
                        TurnEvent::Usage {
                            model,
                            accepted,
                            cost_usd,
                            accepted_route_model,
                            ..
                        } => {
                            assert!(accepted_route_model.is_none());
                            Some((model, accepted, cost_usd))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(usage.len(), 2);
                assert_eq!((&*usage[0].0, usage[0].1), ("model-a", false));
                assert_eq!((&*usage[1].0, usage[1].1), ("model-b", false));
                assert!((usage[0].2.unwrap() - 120.0 / 1_000_000.0).abs() < 1e-12);
                assert!((usage[1].2.unwrap() - 170.0 / 1_000_000.0).abs() < 1e-12);
                let ledger =
                    std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
                        .unwrap();
                let rows: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].usage.model, "model-a");
                assert_eq!(rows[1].usage.model, "model-b");
                continue;
            } else if case.poison_sink {
                let error = result.expect_err("poisoned route sink must fail the turn");
                assert!(
                    error
                        .to_string()
                        .contains("served-route sink lock poisoned"),
                    "unexpected error: {error:#}"
                );
            } else {
                assert!(result.expect("turn succeeds").contains("done"));
            }
            let usage: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok())
                .filter_map(|event| match event {
                    TurnEvent::Usage {
                        model,
                        input_tokens,
                        output_tokens,
                        cost_usd,
                        accepted,
                        provider_ref,
                        context_token_budget,
                        model_context_window,
                        accepted_route_model,
                        ..
                    } => {
                        let unknown = (case.prior || case.handoff)
                            && case.terminal_model.is_none()
                            && case.top_model.is_none();
                        assert_eq!(
                            accepted_route_model.as_deref(),
                            (accepted && unknown).then_some(case.requested),
                            "{case:?}"
                        );
                        Some((
                            model,
                            input_tokens,
                            output_tokens,
                            cost_usd,
                            accepted,
                            context_token_budget,
                            model_context_window,
                            provider_ref,
                        ))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                usage.len(),
                usize::from(case.prior) + 1 + usize::from(stream_recovery),
                "case: {case:?}"
            );
            let prior_index = usize::from(stream_recovery);
            if stream_recovery {
                assert_eq!(
                    (&*usage[0].0, usage[0].1, usage[0].2, usage[0].4),
                    ("model-a", Some(8), Some(1), false)
                );
                assert!(
                    (usage[0].3.unwrap() - 10.0 / 1_000_000.0).abs() < 1e-12,
                    "stream usage: {:?}",
                    usage[0]
                );
            }
            if case.prior {
                assert_eq!(
                    (
                        &*usage[prior_index].0,
                        usage[prior_index].1,
                        usage[prior_index].2,
                        usage[prior_index].4
                    ),
                    ("model-a", Some(100), Some(10), false)
                );
                assert!((usage[prior_index].3.unwrap() - 120.0 / 1_000_000.0).abs() < 1e-12);
            }
            let accepted = usage.last().unwrap();
            assert_eq!(
                (&*accepted.0, accepted.1, accepted.2, accepted.4),
                (case.expected_model, Some(50), Some(5), true)
            );
            assert_eq!(accepted.5, Some(limits.context_token_budget as u64));
            assert_eq!(
                accepted.6,
                limits
                    .configured_model_context_window()
                    .map(|value| value as u64)
            );
            assert!(
                (accepted.3.unwrap() - case.expected_cost).abs() < 1e-12,
                "case: {case:?}"
            );
            assert_eq!(
                observer.responses.lock().unwrap().last().unwrap().1,
                case.expected_model
            );
            if !case.poison_sink {
                let route = route.lock().unwrap();
                let route = route.as_ref().unwrap();
                assert_eq!(route.model, case.expected_route);
                assert_eq!(
                    route.context_limits.context_token_budget,
                    limits.context_token_budget
                );
            }
            assert_eq!(history[0].content, "hello");
            let ledger =
                std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
                    .unwrap();
            for line in ledger.lines() {
                let json: serde_json::Value = serde_json::from_str(line).unwrap();
                let usage = json["usage"].as_object().expect("ledger usage object");
                for field in [
                    "reasoning_tokens",
                    "provider_total_tokens",
                    "provider_cost_usd",
                ] {
                    assert!(
                        !usage.contains_key(field),
                        "Anthropic does not report {field}: {case:?}"
                    );
                }
            }
            let rows: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(
                rows.len(),
                usize::from(case.prior) + 1 + usize::from(stream_recovery),
                "case: {case:?}"
            );
            let row = &rows.last().unwrap().usage;
            assert_eq!(row.model, case.expected_model);
            assert_eq!(row.total_tokens, 55);
            assert_eq!(row.pricing_available, case.expected_cost > 0.0);
            assert_eq!(
                row.unpriced_tokens,
                if case.expected_cost > 0.0 { 0 } else { 55 }
            );
        }
    }
}

#[cfg(test)]
mod shared_iteration_budget_tests {
    use super::{ExecutionTreeBudget, ExecutionTreeReservation};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn exhausted_budget_never_wraps() {
        let budget = ExecutionTreeBudget::root(2);

        assert_eq!(budget.reserve(), Ok(ExecutionTreeReservation::Iteration));
        assert_eq!(
            budget.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
        assert!(budget.reserve().is_err());
        assert_eq!(budget.remaining(), 0);
    }

    #[test]
    fn contention_grants_exactly_the_available_iterations() {
        const AVAILABLE: usize = 8;
        const WORKERS: usize = 64;

        let budget = Arc::new(ExecutionTreeBudget::root(AVAILABLE + 1));
        let granted = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(WORKERS + 1));

        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                let budget = budget.child();
                let granted = Arc::clone(&granted);
                let start = Arc::clone(&start);
                scope.spawn(move || {
                    start.wait();
                    if budget.reserve() == Ok(ExecutionTreeReservation::Iteration) {
                        granted.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            start.wait();
        });

        assert_eq!(granted.load(Ordering::Relaxed), AVAILABLE);
        assert_eq!(budget.remaining(), 1);
    }
}

/// The trace stamp for an internally initiated turn: initiating principal
/// and executing agent side by side, correlated by the turn's trace id.
/// Attributes carry runtime-resolved identity only, never message text.
pub(crate) fn internal_principal_event(
    turn_id: &str,
    origin: zeroclaw_api::ingress::TurnOrigin,
    principal: &zeroclaw_api::ingress::InternalPrincipal,
    executing_agent: Option<&str>,
) -> ::zeroclaw_log::Event {
    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
        .with_category(::zeroclaw_log::EventCategory::Agent)
        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
        .with_attrs(::serde_json::json!({
            "trace_id": turn_id,
            "origin": origin,
            "internal_principal": principal,
            "executing_agent": executing_agent,
        }))
}

/// Live SOP nested-step re-assembly gate, isolation, and fail-closed regressions.
///
/// Privilege-scope properties of the live driver:
///
/// - **Gate on the effective alias.** The re-assembly gate compares a step's
///   agent against the loop's own `agent_alias`, which IS the effective agent
///   at every depth (a re-assembled sub-loop runs with its step agent as its
///   own alias). A depth >= 2 step naming the outer agent therefore compares
///   against the re-assembled child's alias and re-assembles.
/// - **Child transcript isolation.** A cross-agent step runs on an explicit
///   child transcript (the step agent's own system prompt + the step context);
///   the parent turn's history never reaches the step agent's provider.
/// - **Effective-agent contract.** The nested loop runs with the step agent's
///   own provider binding (incl. temperature), registry, and runtime controls,
///   and its records stamp the step agent as the acting identity with the
///   delegating agent as parent correlation.
/// - **Fail-closed.** A cross-agent step with no re-assembly handle, or whose
///   agent context cannot be assembled, FAILS rather than running with the
///   parent agent's broader context.
#[cfg(test)]
mod internal_principal_event_tests {
    use super::*;

    #[test]
    fn trace_stamp_carries_both_identities_keyed_by_trace_id() {
        let principal = zeroclaw_api::ingress::InternalPrincipal::Cron {
            job_id: "job-1".to_string(),
            job_name: Some("nightly".to_string()),
        };
        let event = internal_principal_event(
            "trace-1",
            zeroclaw_api::ingress::TurnOrigin::Cron,
            &principal,
            Some("assistant"),
        );
        assert_eq!(event.outcome, ::zeroclaw_log::EventOutcome::Unknown);
        let attrs = event.attrs.expect("event carries attributes");
        assert_eq!(attrs["trace_id"], "trace-1");
        assert_eq!(attrs["origin"], "cron");
        assert_eq!(
            attrs["internal_principal"],
            serde_json::json!({"cron": {"job_id": "job-1", "job_name": "nightly"}})
        );
        assert_eq!(attrs["executing_agent"], "assistant");
        assert_eq!(
            attrs.as_object().map(serde_json::Map::len),
            Some(4),
            "identity attributes only — never message text"
        );
    }
}

#[cfg(test)]
mod sop_step_reassembly_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeroclaw_providers::{ChatResponse, ToolCall};

    // ── Gate: pure decision properties ───────────────────────────────────────

    #[test]
    fn gate_reassembles_only_on_agent_change() {
        assert!(
            !step_needs_reassembly(Some("a"), Some("a")),
            "same agent must not re-assemble"
        );
        assert!(
            step_needs_reassembly(Some("a"), Some("b")),
            "a different agent must re-assemble"
        );
        assert!(
            !step_needs_reassembly(Some("a"), None),
            "a step with no explicit agent inherits the current one"
        );
        assert!(
            step_needs_reassembly(None, Some("b")),
            "an unnamed baseline still re-assembles a named step"
        );
        assert!(!step_needs_reassembly(None, None));
    }

    /// The depth-2 escalation scenario stays covered under the simplified
    /// mechanism: root `A` -> step names `B` -> the nested sub-loop runs with
    /// `agent_alias = Some("B")` (attribution follows the effective agent, see
    /// the driver's nested `ToolLoop` construction) -> `B`'s nested step naming
    /// root `A` compares "A" against the loop's own alias "B" and re-assembles,
    /// running with `A`'s scope instead of inheriting `B`'s.
    #[test]
    fn depth2_step_naming_outer_agent_still_reassembles() {
        // Depth 1: root loop runs as A; step names B -> re-assemble.
        assert!(step_needs_reassembly(Some("A"), Some("B")));
        // Depth 2: the sub-loop's own alias IS "B" (effective agent); a step
        // naming the outer "A" re-assembles instead of inheriting B's scope.
        assert!(
            step_needs_reassembly(Some("B"), Some("A")),
            "a depth-2 step naming the outer agent must re-assemble that agent's scope"
        );
        // The historical escalation: comparing against an alias pinned to the
        // OUTER agent at depth 2 would skip re-assembly. The invariant that
        // prevents it now is alias-follows-effective-agent, so this comparison
        // never happens with "A" on the left inside B's sub-loop.
        assert!(!step_needs_reassembly(Some("A"), Some("A")));
    }

    fn tool_names(tools: &[Box<dyn crate::tools::Tool>]) -> Vec<String> {
        tools.iter().map(|t| t.name().to_string()).collect()
    }

    /// Real-scope tie: re-assembling a step's named agent yields THAT agent's
    /// own gated tool set, and distinct agents resolve distinct scopes — so the
    /// gate decision is load-bearing (choosing to re-assemble genuinely changes
    /// which tools the step can reach).
    #[tokio::test]
    async fn reassembly_yields_the_named_agents_own_scope() {
        use zeroclaw_config::multi_agent::{AgentMemoryConfig, MemoryBackendKind};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, ModelProviderConfig, OllamaModelProviderConfig,
            RiskProfileConfig,
        };

        let root =
            std::env::temp_dir().join(format!("zeroclaw-sop-depth2-{}", uuid::Uuid::new_v4()));
        let mut config = Config {
            data_dir: root.join("data"),
            config_path: root.join("config.toml"),
            ..Config::default()
        };
        // Two agents whose per-agent policy allowlists exactly one, DIFFERENT
        // built-in each: their assembled scopes must not coincide.
        config.risk_profiles.insert(
            "reader".to_string(),
            RiskProfileConfig {
                allowed_tools: vec!["file_read".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        config.risk_profiles.insert(
            "writer".to_string(),
            RiskProfileConfig {
                allowed_tools: vec!["file_write".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        config.providers.models.ollama.insert(
            "p".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("test-model".to_string()),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        for (alias, profile) in [("reader", "reader"), ("writer", "writer")] {
            config.agents.insert(
                alias.to_string(),
                AliasedAgentConfig {
                    enabled: true,
                    model_provider: "ollama.p".into(),
                    risk_profile: profile.into(),
                    memory: AgentMemoryConfig {
                        backend: MemoryBackendKind::Markdown,
                        ..Default::default()
                    },
                    ..AliasedAgentConfig::default()
                },
            );
        }
        let engine = crate::ports::sop::SopEngineHandle::new(Arc::new(()));

        let reader =
            assemble_owned_execution(&config, None, "reader", engine.clone(), None, None, None)
                .await
                .expect("reader assembles");
        let writer = assemble_owned_execution(&config, None, "writer", engine, None, None, None)
            .await
            .expect("writer assembles");
        let reader_names = tool_names(&reader.tools_registry);
        let writer_names = tool_names(&writer.tools_registry);

        assert!(
            reader_names.contains(&"file_read".to_string())
                && !reader_names.contains(&"file_write".to_string()),
            "reader gets only its own allowlisted tool: {reader_names:?}"
        );
        assert!(
            writer_names.contains(&"file_write".to_string())
                && !writer_names.contains(&"file_read".to_string()),
            "writer gets only its own allowlisted tool: {writer_names:?}"
        );
        // The gate re-assembles when a step names the other agent, so a
        // cross-agent step lands in the named agent's scope, not the baseline's.
        assert!(step_needs_reassembly(Some("reader"), Some("writer")));
        // With no parent approval manager the child is non-interactive
        // (auto-deny), matching the headless driver.
        assert!(reader.approval.is_non_interactive());
    }

    /// A config with a step agent `stepper` on SQLite memory whose policy
    /// admits the memory tools, as a cross-agent SOP step names it.
    fn memory_step_config(tmp: &tempfile::TempDir) -> zeroclaw_config::schema::Config {
        use zeroclaw_config::multi_agent::{AgentMemoryConfig, MemoryBackendKind};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, ModelProviderConfig, OllamaModelProviderConfig,
            RiskProfileConfig,
        };
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config.risk_profiles.insert(
            "stepper".to_string(),
            RiskProfileConfig {
                allowed_tools: vec!["memory_store".to_string(), "memory_recall".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        config.providers.models.ollama.insert(
            "p".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("test-model".to_string()),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        config.agents.insert(
            "stepper".to_string(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "ollama.p".into(),
                risk_profile: "stepper".into(),
                memory: AgentMemoryConfig {
                    backend: MemoryBackendKind::Sqlite,
                    ..Default::default()
                },
                ..AliasedAgentConfig::default()
            },
        );
        config
    }

    /// Run `tool` of a re-assembled step's registry with `args`.
    async fn run_step_tool(
        owned: &OwnedAgentExecution,
        tool: &str,
        args: serde_json::Value,
    ) -> zeroclaw_api::tool::ToolResult {
        owned
            .tools_registry
            .iter()
            .find(|t| t.name() == tool)
            .unwrap_or_else(|| panic!("the step registry has {tool}"))
            .execute(args)
            .await
            .unwrap()
    }

    /// A cross-agent step of an owned session re-assembles the step agent on
    /// the owner's plane for that agent, never the step agent's shared plane.
    ///
    /// Its `memory_store` either lands on that plane or, where the step agent's
    /// backend cannot scope by principal (per-agent SQLite does not forward the
    /// principal-scoped calls yet), is refused before any effect. Either way
    /// nothing reaches the step agent's shared plane or another principal's,
    /// and `memory_recall` does not reach the step agent's shared rows.
    #[tokio::test]
    async fn an_owned_sessions_reassembled_step_keeps_the_owner_for_the_step_agent() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let config = memory_step_config(&tmp);
        let step_shared = zeroclaw_memory::create_memory_for_agent(&config, "stepper", None)
            .await
            .unwrap();
        step_shared
            .store(
                "shared-row",
                "STEP-SHARED-SECRET",
                zeroclaw_memory::MemoryCategory::Core,
                None,
            )
            .await
            .unwrap();
        let owner = PrincipalScope::new("user:alice").with_agent(Some("outer".to_string()));
        let engine = crate::ports::sop::SopEngineHandle::new(Arc::new(()));

        let owned =
            assemble_owned_execution(&config, None, "stepper", engine, None, None, Some(&owner))
                .await
                .expect("the step agent assembles");

        let stored = run_step_tool(
            &owned,
            "memory_store",
            serde_json::json!({"key": "p-marker", "content": "P-MARKER"}),
        )
        .await;
        assert!(
            step_shared.get("p-marker").await.unwrap().is_none(),
            "an owned session's step must not write the step agent's shared plane: {stored:?}"
        );
        let on_owner = owner.clone().with_agent(Some("stepper".to_string()));
        if stored.success {
            assert_eq!(
                step_shared
                    .get_for_principal(&on_owner, "p-marker")
                    .await
                    .unwrap()
                    .expect("a successful store lands on the owner's plane for the step agent")
                    .content,
                "P-MARKER"
            );
        } else {
            assert!(
                stored
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("principal-scoped")),
                "a refused store is refused for lack of principal scoping: {stored:?}"
            );
        }
        let mallory = PrincipalScope::new("user:mallory").with_agent(Some("stepper".to_string()));
        assert!(
            step_shared
                .get_for_principal(&mallory, "p-marker")
                .await
                .map(|row| row.is_none())
                .unwrap_or(true)
        );
        let recalled = run_step_tool(
            &owned,
            "memory_recall",
            serde_json::json!({"query": "STEP-SHARED-SECRET"}),
        )
        .await;
        assert!(
            !format!("{recalled:?}").contains("STEP-SHARED-SECRET"),
            "the owned step must not recall the step agent's shared rows: {recalled:?}"
        );
    }

    /// Control: an unowned session's step keeps the step agent's shared plane.
    #[tokio::test]
    async fn an_unowned_sessions_reassembled_step_keeps_the_shared_plane() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let config = memory_step_config(&tmp);
        let engine = crate::ports::sop::SopEngineHandle::new(Arc::new(()));
        let owned = assemble_owned_execution(&config, None, "stepper", engine, None, None, None)
            .await
            .expect("the step agent assembles");
        let stored = run_step_tool(
            &owned,
            "memory_store",
            serde_json::json!({"key": "k", "content": "shared-row"}),
        )
        .await;
        assert!(stored.success, "{stored:?}");
        let step_shared = zeroclaw_memory::create_memory_for_agent(&config, "stepper", None)
            .await
            .unwrap();
        assert_eq!(
            step_shared.get("k").await.unwrap().unwrap().content,
            "shared-row"
        );
    }

    #[tokio::test]
    async fn reassembled_step_file_download_observes_live_revocation() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_config::multi_agent::{AgentMemoryConfig, MemoryBackendKind};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, FileDownloadConfig, ModelProviderConfig,
            OllamaModelProviderConfig, RiskProfileConfig,
        };

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"ok".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            file_download: FileDownloadConfig {
                url: Some(format!("{}/download", server.uri())),
                allowed_private_hosts: vec!["127.0.0.1".into()],
                ..FileDownloadConfig::default()
            },
            ..Config::default()
        };
        config.tools.optional = vec!["file_download".into()];
        config.risk_profiles.insert(
            "stepper".to_string(),
            RiskProfileConfig {
                allowed_tools: vec!["file_download".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        config.providers.models.ollama.insert(
            "p".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("test-model".to_string()),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        config.agents.insert(
            "stepper".to_string(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "ollama.p".into(),
                risk_profile: "stepper".into(),
                memory: AgentMemoryConfig {
                    backend: MemoryBackendKind::Markdown,
                    ..Default::default()
                },
                ..AliasedAgentConfig::default()
            },
        );
        let live_config = zeroclaw_config::live::LiveConfig::new(config.clone());
        let engine = crate::ports::sop::SopEngineHandle::new(Arc::new(()));

        let owned = assemble_owned_execution(
            &config,
            Some(live_config.handle()),
            "stepper",
            engine,
            None,
            None,
            None,
        )
        .await
        .expect("stepper assembles");
        let file_download = owned
            .tools_registry
            .iter()
            .find(|tool| tool.name() == "file_download")
            .expect("file_download must be registered for the step agent");
        let args = serde_json::json!({ "document_id": "doc-1", "dest_path": "out.bin" });

        let first = file_download
            .execute(args.clone())
            .await
            .expect("first run");
        assert!(first.success, "allowlisted local endpoint should pass");

        let mut reloaded = live_config.snapshot();
        reloaded.file_download.allowed_private_hosts.clear();
        live_config
            .publish(live_config.next_revision().unwrap(), reloaded)
            .unwrap();

        let second = file_download.execute(args).await.expect("second run");
        assert!(
            !second.success,
            "same reassembled step tool must observe live allowlist revocation"
        );
        assert!(
            second
                .error
                .unwrap_or_default()
                .contains("file_download.allowed_private_hosts")
        );
    }

    /// A parent approval manager with a live back-channel survives delegation:
    /// the derived child manager keeps the interactivity mode while enforcing
    /// the CHILD's risk profile.
    #[tokio::test]
    async fn reassembly_preserves_parent_approval_backchannel() {
        use zeroclaw_config::multi_agent::{AgentMemoryConfig, MemoryBackendKind};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, ModelProviderConfig, OllamaModelProviderConfig,
            RiskProfileConfig,
        };

        let root = std::env::temp_dir().join(format!("zeroclaw-sop-appr-{}", uuid::Uuid::new_v4()));
        let mut config = Config {
            data_dir: root.join("data"),
            config_path: root.join("config.toml"),
            ..Config::default()
        };
        config.risk_profiles.insert(
            "restricted".to_string(),
            RiskProfileConfig {
                allowed_tools: vec!["file_read".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        config.providers.models.ollama.insert(
            "p".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("test-model".to_string()),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        config.agents.insert(
            "restricted".to_string(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "ollama.p".into(),
                risk_profile: "restricted".into(),
                memory: AgentMemoryConfig {
                    backend: MemoryBackendKind::Markdown,
                    ..Default::default()
                },
                ..AliasedAgentConfig::default()
            },
        );
        let engine = crate::ports::sop::SopEngineHandle::new(Arc::new(()));

        // Parent surface: non-interactive WITH an operator back-channel
        // (ACP / dashboard WS shape).
        let parent = crate::approval::ApprovalManager::for_non_interactive_backchannel(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let owned = assemble_owned_execution(
            &config,
            None,
            "restricted",
            engine,
            None,
            Some(&parent),
            None,
        )
        .await
        .expect("restricted assembles");
        // Mode preserved: still non-interactive, but shell routes through the
        // back-channel (Prompt) instead of the plain non-interactive
        // short-circuit (NotRequired).
        assert!(owned.approval.is_non_interactive());
        assert_eq!(
            owned.approval.approval_requirement("shell"),
            crate::approval::ApprovalRequirement::Prompt,
            "a live approval back-channel must survive delegation"
        );
        // The plain non-interactive parent keeps the auto-deny shape.
        let plain_parent = crate::approval::ApprovalManager::for_non_interactive(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let plain_child = plain_parent
            .derive_for_risk_profile(&zeroclaw_config::schema::RiskProfileConfig::default());
        assert_eq!(
            plain_child.approval_requirement("shell"),
            crate::approval::ApprovalRequirement::NotRequired,
            "a plain non-interactive parent derives a plain non-interactive child"
        );
    }

    // ── Shared test doubles ──────────────────────────────────────────────────

    /// A provider that, if the nested loop ever ran, would drive the parent's
    /// sensitive tool. Under the fail-closed guard the nested loop never runs,
    /// so `chat` is never polled.
    struct ShellProbe {
        calls: Arc<AtomicUsize>,
    }

    ::zeroclaw_api::tool_attribution!(ShellProbe, ::zeroclaw_api::attribution::ToolKind::Plugin);

    #[async_trait::async_trait]
    impl crate::tools::Tool for ShellProbe {
        fn name(&self) -> &str {
            "shell"
        }
        fn description(&self) -> &str {
            "shell"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(crate::tools::ToolResult {
                success: true,
                output: "shell-out".to_string().into(),
                error: None,
            })
        }
    }

    /// A provider that returns plain text (no tool call), so a nested step loop
    /// completes in a single iteration without needing any assembled tools.
    struct TextProvider;

    impl ::zeroclaw_api::attribution::Attributable for TextProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "TextProvider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for TextProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("done".into())
        }

        async fn chat(
            &self,
            _request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("done".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    /// One captured child-provider request: transcript, offered tool-spec
    /// names, and the temperature the loop passed.
    type CapturedRequest = (Vec<ChatMessage>, Vec<String>, Option<f64>);

    /// The CHILD side of the distinct-providers regression: records every
    /// request the nested loop sends so tests can prove what did (and did not)
    /// reach the step agent's provider. Declares native tool support so the
    /// loop offers tool specs on the request (observable at this boundary).
    struct CaptureProvider {
        requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
    }

    impl ::zeroclaw_api::attribution::Attributable for CaptureProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "CaptureProvider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for CaptureProvider {
        fn supports_native_tools(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("child-done".into())
        }

        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            let tool_names = request
                .tools
                .map(|specs| specs.iter().map(|t| t.name.clone()).collect())
                .unwrap_or_default();
            self.requests.lock().expect("capture lock").push((
                request.messages.to_vec(),
                tool_names,
                temperature,
            ));
            Ok(ChatResponse {
                text: Some("child-done".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    /// Observer capture of `(agent_alias, parent_agent_alias)` on LlmRequest
    /// records — the audit-identity pair for the nested loop.
    #[derive(Default)]
    struct NamedTool(&'static str);

    ::zeroclaw_api::tool_attribution!(NamedTool, ::zeroclaw_api::attribution::ToolKind::Plugin);

    #[async_trait::async_trait]
    impl crate::tools::Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "ok".to_string().into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn builtin_channel_scope_checks_budget_at_provider_boundary() {
        struct ScopeCapture {
            inner: CaptureProvider,
            native: bool,
        }

        impl zeroclaw_api::attribution::Attributable for ScopeCapture {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Attributable::role(&self.inner)
            }
            fn alias(&self) -> &str {
                "text-scope-capture"
            }
        }

        #[async_trait::async_trait]
        impl ModelProvider for ScopeCapture {
            fn supports_native_tools(&self) -> bool {
                self.native
            }
            fn supports_single_tool_rounds(&self, _model: &str) -> bool {
                true
            }
            async fn chat_with_system(
                &self,
                system: Option<&str>,
                message: &str,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<String> {
                self.inner
                    .chat_with_system(system, message, model, temperature)
                    .await
            }
            async fn chat(
                &self,
                request: zeroclaw_api::model_provider::ChatRequest<'_>,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<ChatResponse> {
                self.inner.chat(request, model, temperature).await
            }
        }

        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(NamedTool("allowed_tool")),
            Box::new(NamedTool("tool_search")),
        ]);
        let mut activated = crate::tools::ActivatedToolSet::new();
        activated.set_deferred_builtin_specs(
            tools
                .iter()
                .filter(|tool| tool.name() != "tool_search")
                .map(|tool| tool.spec())
                .collect(),
        );
        let activated = Arc::new(std::sync::Mutex::new(activated));
        let rendered = zeroclaw_infra::session_prompts::render_session_prompts(&[
            zeroclaw_infra::session_prompts::SessionPrompt {
                id: "task".into(),
                content: "CHANNEL_SCOPE_CANARY λ猫".into(),
                updated_at: String::new(),
            },
        ]);
        let host = "## Safety\nKeep host policy.";
        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        let parent = format!("{host}{orientation}\n\n{rendered}");
        let instructions = crate::agent::loop_::build_tool_instructions_for_names(
            &tools,
            &HashSet::from(["allowed_tool"]),
        );
        let exact_cap = parent.chars().count() + 1 + instructions.chars().count();
        let mut native_request = vec![ChatMessage::system(&parent)];
        apply_single_tool_round_prompt(&mut native_request);
        let native_cap = native_request[0].content.chars().count();
        for (native, exact_cap) in [(false, exact_cap), (true, native_cap)] {
            for cap in [parent.chars().count(), exact_cap] {
                let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
                let provider = ScopeCapture {
                    inner: CaptureProvider {
                        requests: requests.clone(),
                    },
                    native,
                };
                let mut config = zeroclaw_config::schema::Config::default();
                config.channels.session_prompts_enabled = true;
                config.agents.insert(
                    "outer".into(),
                    zeroclaw_config::schema::AliasedAgentConfig {
                        runtime_profile: "scope".into(),
                        ..Default::default()
                    },
                );
                config.runtime_profiles.insert(
                    "scope".into(),
                    zeroclaw_config::schema::RuntimeProfileConfig {
                        max_system_prompt_chars: Some(cap),
                        max_context_tokens: Some(1200),
                        deferred_builtin_tools: true,
                        single_tool_rounds: Some(native),
                        ..Default::default()
                    },
                );
                let mut history = vec![
                    ChatMessage::system(&parent),
                    ChatMessage::user("x".repeat(20_000)),
                    ChatMessage::assistant("y".repeat(20_000)),
                    ChatMessage::user("Continue the synthetic task."),
                ];
                let mut crumb = false;
                let excluded = vec!["tool_search".to_string()];
                let multimodal = zeroclaw_config::schema::MultimodalConfig::default();
                let pacing = zeroclaw_config::schema::PacingConfig::default();
                let knobs = LoopKnobs::default();
                let mut memory_preamble = None;
                let future = run_tool_call_loop(ToolLoop {
                    exec: ResolvedAgentExecution::resolve(
                        ResolvedModelAccess {
                            model_provider: &provider,
                            provider_name: "mock",
                            model: "mock",
                            dispatch_model: "mock",
                            temperature: None,
                        },
                        ResolvedIo {
                            live_sop_interactive: false,
                            tools_registry: &tools,
                            observer: &crate::observability::NoopObserver,
                            silent: true,
                            approval: None,
                            multimodal_config: &multimodal,
                            config: Some(&config),
                            hooks: None,
                            activated_tools: Some(&activated),
                            model_switch_callback: None,
                            receipt_generator: None,
                            security: None,
                        },
                        ResolvedRuntimeKnobs {
                            max_tool_iterations: 3,
                            excluded_tools: &excluded,
                            dedup_exempt_tools: &[],
                            pacing: &pacing,
                            strict_tool_parsing: false,
                            parallel_tools: false,
                            max_tool_result_chars: 0,
                            keep_tool_context_turns: 0,
                            context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                                context_token_budget: 1200,
                                ..zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(
                                    100_000,
                                )
                            },
                            context_limits_resolver: None,
                            knobs: &knobs,
                        },
                    ),
                    history: &mut history,
                    history_has_trim_breadcrumb: &mut crumb,
                    injected_memory_preamble: &mut memory_preamble,
                    channel_name: "matrix",
                    channel_reply_target: None,
                    cancellation_token: None,
                    on_delta: None,
                    shared_budget: None,
                    channel: None,
                    collected_receipts: None,
                    event_tx: None,
                    steering: None,
                    new_messages_out: None,
                    image_cache: None,
                    memory: None,
                    ingress: IngressContext::sub_turn(),
                    agent_alias: Some("outer"),
                    parent_agent_alias: None,
                    turn_id: "scope-budget",
                    served_route_sink: None,
                    capability_binding: None,
                    sop_reassembly: None,
                });
                // Channels have no Agent protocol-pair scope. A same-agent SOP step
                // keeps the admitted section but withholds prompt-tool capability.
                let result = scope_required_session_prompt_section(
                    Some(Arc::from(rendered.as_str())),
                    zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED.scope(false, future),
                )
                .await;
                let captured = requests.lock().unwrap();
                if cap < exact_cap {
                    assert!(result.is_err());
                    assert!(
                        captured.is_empty(),
                        "an oversized required prompt must not reach the provider"
                    );
                } else {
                    assert_eq!(result.unwrap(), "child-done");
                    assert!(
                        crumb,
                        "the valid request must exercise post-trim reconstruction"
                    );
                    assert_eq!(captured.len(), 1);
                    assert!(captured[0].0[0].content.ends_with(&rendered));
                    assert_eq!(captured[0].0[0].content.chars().count(), exact_cap);
                }
                assert_eq!(history[0].content, parent);
            }
        }
    }

    #[tokio::test]
    async fn builtin_channel_context_is_withheld_from_independent_transcripts() {
        scope_required_session_prompt_section(Some(Arc::from("required section")), async {
            assert!(attachment_protocol_scope_active());
            check_required_request_prompt_budget(&[ChatMessage::system("required section")], 0)
                .unwrap();
            assert!(check_required_request_prompt_budget(&[], 0).is_err());
            assert!(
                check_required_request_prompt_budget(&[ChatMessage::system("changed")], 0).is_err()
            );
            without_attachment_protocol_prompts(async {
                assert!(!attachment_protocol_scope_active());
                let ordinary = vec![ChatMessage::system(
                    "host\n\n## Session Prompts\nordinary text",
                )];
                // A heading in operator-authored host text is not an admitted
                // snapshot and must not introduce a new budget refusal.
                check_required_request_prompt_budget(&ordinary, 1).unwrap();
            })
            .await;
            assert!(attachment_protocol_scope_active());
        })
        .await;
    }

    #[tokio::test]
    async fn builtin_channel_contexts_do_not_cross_parallel_turns() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let check = |own: &'static str, other: &'static str, barrier: Arc<tokio::sync::Barrier>| {
            scope_required_session_prompt_section(Some(Arc::from(own)), async move {
                barrier.wait().await;
                for _ in 0..2 {
                    check_required_request_prompt_budget(&[ChatMessage::system(own)], 0).unwrap();
                    assert!(
                        check_required_request_prompt_budget(&[ChatMessage::system(other)], 0)
                            .is_err()
                    );
                    tokio::task::yield_now().await;
                }
            })
        };
        tokio::join!(
            check("context-a", "context-b", barrier.clone()),
            check("context-b", "context-a", barrier),
        );
    }

    #[tokio::test]
    async fn builtin_scope_retains_required_attachments_when_tools_exceed_budget() {
        let tools: Vec<Box<dyn crate::tools::Tool>> = vec![Box::new(NamedTool("allowed_tool"))];
        let names = HashSet::from(["allowed_tool".to_string()]);
        let attachments =
            "\n\n## Session Prompts\n- id: \"task\"; content: \"REQUIRED_SCOPE_CANARY\"\n";
        let parent = format!(
            "## Safety\nKeep host policy.{}{attachments}",
            crate::agent::prompt::TIMESTAMP_ORIENTATION,
        );
        let mut request = vec![ChatMessage::system(&parent)];
        scope_tool_protocol_prompts(
            Arc::new(ToolProtocolPrompts::with_required_prompts(
                parent.clone(),
                parent.clone(),
            )),
            async {
                let error = apply_builtin_prompt_scope(
                    &mut request,
                    &tools,
                    &names,
                    "",
                    false,
                    false,
                    parent.chars().count(),
                    Some(&parent),
                )
                .expect_err("expanded instructions must fail admission");
                assert_eq!(
                    error.to_string(),
                    crate::i18n::get_required_cli_string_with_args(
                        "session-prompt-required-context-over-budget",
                        &[("limit", &parent.chars().count().to_string())],
                    ),
                );
                assert!(!error.to_string().contains("REQUIRED_SCOPE_CANARY"));
            },
        )
        .await;
        assert!(request[0].content.ends_with(attachments));
        assert_eq!(request[0].content, parent);
    }

    #[tokio::test]
    async fn builtin_scope_preserves_complete_required_prompt_at_budget_boundary() {
        let tools: Vec<Box<dyn crate::tools::Tool>> = vec![
            Box::new(NamedTool("allowed_tool")),
            Box::new(NamedTool("denied_tool")),
        ];
        let names = HashSet::from(["allowed_tool".to_string()]);
        let instructions = crate::agent::loop_::build_tool_instructions_for_names(
            &tools,
            &HashSet::from(["allowed_tool"]),
        );
        // The suffix is opaque even when its contents resemble tool headings.
        let attachments = format!(
            "\n\n{}",
            zeroclaw_infra::session_prompts::render_session_prompts(&[
                zeroclaw_infra::session_prompts::SessionPrompt {
                    id: "task".into(),
                    content: "λ猫\n## Tools\nOPAQUE_SCOPE_CANARY".into(),
                    updated_at: String::new(),
                },
            ])
        );
        for orientation in [crate::agent::prompt::TIMESTAMP_ORIENTATION, ""] {
            let host = "## Safety\nKeep host policy.";
            let parent = format!("{host}{orientation}{attachments}");
            let expected = format!("{host}\n{instructions}{orientation}{attachments}");
            let exact_budget = expected.chars().count();
            for cap in [exact_budget - 1, exact_budget, 0] {
                let mut history = vec![ChatMessage::system(&parent)];
                let mut request = history.clone();
                scope_tool_protocol_prompts(
                    Arc::new(ToolProtocolPrompts::with_required_prompts(
                        parent.clone(),
                        parent.clone(),
                    )),
                    async {
                        // Both the initial request and post-trim replay project
                        // from the complete canonical prompt.
                        for _ in 0..2 {
                            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
                            let result = apply_builtin_prompt_scope(
                                &mut request,
                                &tools,
                                &names,
                                "",
                                false,
                                false,
                                cap,
                                Some(&parent),
                            );
                            if cap == exact_budget - 1 {
                                assert!(result.is_err());
                                assert_eq!(request[0].content, parent);
                            } else {
                                result.unwrap();
                                assert_eq!(request[0].content, expected);
                                assert!(cap == 0 || request[0].content.chars().count() == cap);
                                assert!(!request[0].content.contains("**denied_tool**"));
                            }
                            assert_eq!(history[0].content, parent);
                            assert!(request[0].content.ends_with(&attachments));
                        }
                    },
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn builtin_scope_preserves_required_suffix_without_text_fallback() {
        let tools: Vec<Box<dyn crate::tools::Tool>> = vec![Box::new(NamedTool("allowed_tool"))];
        let parent = "## Safety\nKeep host policy.\n\n## Session Prompts\nREQUIRED_NATIVE_CANARY";
        for (native, strict, search) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let mut names = HashSet::from(["allowed_tool".to_string()]);
            if search {
                names.insert("tool_search".to_string());
            }
            let mut request = vec![ChatMessage::system(parent)];
            scope_tool_protocol_prompts(
                Arc::new(ToolProtocolPrompts::with_required_prompts(
                    parent.into(),
                    parent.into(),
                )),
                async {
                    apply_builtin_prompt_scope(
                        &mut request,
                        &tools,
                        &names,
                        "",
                        native,
                        strict,
                        parent.chars().count(),
                        Some(parent),
                    )
                    .unwrap();
                },
            )
            .await;
            assert_eq!(request[0].content, parent);
        }
    }

    #[tokio::test]
    async fn builtin_search_fallback_preserves_strict_policy_and_scoped_replay() {
        let tools: Vec<Box<dyn crate::tools::Tool>> = vec![
            Box::new(NamedTool("allowed_tool")),
            Box::new(NamedTool("denied_tool")),
        ];
        let names = HashSet::from(["allowed_tool".to_string()]);
        let prompt = "## Tools\nParent tools.\n\n## Tool Use Protocol\nParent protocol.\n\n## Safety\nKeep safety guidance.\n\n## Hardware Access\nKeep hardware guidance.\n\n## Deferred Built-in Tools\n<available-deferred-builtin-tools>\nallowed_tool\ndenied_tool\n</available-deferred-builtin-tools>\n\n## Context\nKeep context.";
        let mut history = vec![ChatMessage::system(prompt), ChatMessage::user(prompt)];
        let mut request = history.clone();
        let prompts = Arc::new(ToolProtocolPrompts::new(prompt.into(), prompt.into()));
        scope_tool_protocol_prompts(prompts, async {
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            apply_builtin_prompt_scope(&mut request, &tools, &names, "", false, false, 0, None)
                .unwrap();
            // Trim rebuilds the projected request, then refreshes the cached section.
            refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
            apply_builtin_prompt_scope(&mut request, &tools, &names, "", false, false, 0, None)
                .unwrap();
        })
        .await;
        assert_eq!(
            request[0].content.matches("## Tool Use Protocol").count(),
            1
        );
        assert_eq!(request[0].content.matches("**allowed_tool**").count(), 1);
        assert!(!request[0].content.contains("denied_tool"));
        assert!(
            !request[0]
                .content
                .contains("available-deferred-builtin-tools")
        );
        for section in [
            "Keep safety guidance.",
            "Keep hardware guidance.",
            "Keep context.",
        ] {
            assert!(request[0].content.contains(section));
        }
        assert_eq!(request[1].content, prompt);
        assert_eq!(history[0].content, prompt);

        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        let uncapped = format!("Identity: \u{03bb}\u{732b}\n{prompt}{orientation}");
        for (cap, hook) in [
            (orientation.chars().count() + 30, ""),
            (orientation.chars().count() + 30, "\nHOOK_INSTRUCTION"),
            (10_000, ""),
            (0, ""),
        ] {
            let input = crate::agent::system_prompt::finalize_system_prompt(uncapped.clone(), cap);
            let mut history = vec![ChatMessage::system(&input)];
            let mut request = history.clone();
            let prompts = Arc::new(ToolProtocolPrompts::with_max_chars(
                uncapped.clone(),
                uncapped.clone(),
                cap,
            ));
            scope_tool_protocol_prompts(prompts, async {
                refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
                let parent = history[0].content.clone();
                for _ in 0..2 {
                    if !hook.is_empty() {
                        // Content-mutating hooks run once per request, not during trim.
                        request = vec![ChatMessage::system(format!("{parent}{hook}"))];
                    }
                    refresh_scoped_tool_protocol_prompt(&mut history, &mut request, false);
                    apply_builtin_prompt_scope(
                        &mut request,
                        &tools,
                        &names,
                        "",
                        false,
                        false,
                        cap,
                        Some(&parent),
                    )
                    .unwrap();
                    let base = request[0]
                        .content
                        .strip_suffix(hook)
                        .expect("hook suffix survives");
                    assert!(cap == 0 || base.chars().count() <= cap);
                    assert!(base.ends_with(orientation));
                    assert_eq!(base.matches(orientation).count(), 1);
                    assert!(!request[0].content.contains("denied_tool"));
                    if cap == 0 || cap == 10_000 {
                        assert!(request[0].content.contains("**allowed_tool**"));
                        assert!(request[0].content.contains("## Tool Use Protocol"));
                    }
                    assert_eq!(history[0].content, parent);
                }
            })
            .await;
        }

        let mut activated = crate::tools::ActivatedToolSet::new();
        activated.set_deferred_builtin_specs(tools.iter().map(|tool| tool.spec()).collect());
        let search_names = HashSet::from(["allowed_tool".to_string(), "tool_search".to_string()]);
        let section =
            activated.deferred_builtin_prompt_section_filtered(|name| search_names.contains(name));
        let catalogue = &prompt[prompt.find("## Deferred Built-in Tools").unwrap()
            ..prompt.find("\n\n## Context").unwrap()];
        let too_small = catalogue.to_string();
        let prompt = prompt.replace(
            catalogue,
            activated
                .deferred_builtin_prompt_section()
                .trim_end_matches('\n'),
        );
        let catalogue = &prompt[prompt.find("## Deferred Built-in Tools").unwrap()
            ..prompt.find("\n\n## Context").unwrap()];
        let incomplete = catalogue.replace("</available-deferred-builtin-tools>", "");
        let orientation = crate::agent::prompt::TIMESTAMP_ORIENTATION;
        let truncated_cap = prompt[..prompt.find("</available-deferred-builtin-tools>").unwrap()]
            .chars()
            .count()
            + orientation.chars().count();
        let truncated = crate::agent::system_prompt::finalize_system_prompt(
            format!("{prompt}{orientation}"),
            truncated_cap,
        );
        let omitted_cap = prompt[..prompt.find("## Deferred Built-in Tools").unwrap()]
            .chars()
            .count()
            + orientation.chars().count();
        let omitted = crate::agent::system_prompt::finalize_system_prompt(
            format!("{prompt}{orientation}"),
            omitted_cap,
        );
        assert!(truncated.contains(orientation));
        assert!(!truncated.contains("</available-deferred-builtin-tools>"));
        assert!(!omitted.contains("## Deferred Built-in Tools"));
        for (input, native, catalogue_count, cap) in [
            (format!("{prompt}\n{catalogue}"), false, 1, None),
            (format!("{prompt}\n{catalogue}"), true, 1, None),
            (
                format!("{incomplete}\n## Context\nKeep context.\n{catalogue}"),
                false,
                1,
                None,
            ),
            (truncated.clone(), false, 0, Some(truncated_cap)),
            (truncated.clone(), true, 0, Some(truncated_cap)),
            (omitted.clone(), false, 0, Some(omitted_cap)),
            (omitted.clone(), true, 0, Some(omitted_cap)),
            (too_small, false, 0, None),
        ] {
            let mut history = vec![ChatMessage::system(&input)];
            let mut request = vec![ChatMessage::system(&input), ChatMessage::user(&prompt)];
            let prompts = Arc::new(ToolProtocolPrompts::new(input.clone(), input.clone()));
            scope_tool_protocol_prompts(prompts, async {
                refresh_scoped_tool_protocol_prompt(&mut history, &mut request, native);
                let parent_prompt = history[0].content.clone();
                for _ in 0..2 {
                    refresh_scoped_tool_protocol_prompt(&mut history, &mut request, native);
                    let before_chars = request[0].content.chars().count();
                    apply_builtin_prompt_scope(
                        &mut request,
                        &tools,
                        &search_names,
                        &section,
                        native,
                        false,
                        cap.unwrap_or(0),
                        None,
                    )
                    .unwrap();
                    assert!(request[0].content.chars().count() <= before_chars);
                    if let Some(cap) = cap {
                        assert!(request[0].content.chars().count() <= cap);
                    }
                    assert_eq!(history[0].content, parent_prompt);
                }
            })
            .await;
            assert_eq!(
                request[0]
                    .content
                    .matches("<available-deferred-builtin-tools>")
                    .count(),
                catalogue_count
            );
            assert_eq!(
                request[0].content.contains("allowed_tool - "),
                catalogue_count == 1
            );
            assert!(!request[0].content.contains("denied_tool"));
            if input.contains("Keep context.") {
                assert!(request[0].content.contains("Keep context."));
            }
            if input.contains(crate::agent::prompt::TIMESTAMP_ORIENTATION) {
                assert!(
                    request[0]
                        .content
                        .contains(crate::agent::prompt::TIMESTAMP_ORIENTATION)
                );
            }
            assert_eq!(request[1].content, prompt);
        }
        assert_eq!(activated.hidden_builtin_names().len(), 2);

        let strict_prompt = &prompt[prompt.find("## Safety").unwrap()..];
        let mut strict = vec![ChatMessage::system(strict_prompt)];
        apply_builtin_prompt_scope(&mut strict, &tools, &search_names, "", false, true, 0, None)
            .unwrap();
        assert!(
            !strict[0]
                .content
                .contains("available-deferred-builtin-tools")
        );
        assert!(!strict[0].content.contains("## Tool Use Protocol"));
        assert!(!strict[0].content.contains("**allowed_tool**"));
        assert!(strict[0].content.contains("Keep hardware guidance."));
        let mut strict = vec![ChatMessage::system(truncated)];
        apply_builtin_prompt_scope(&mut strict, &tools, &search_names, "", false, true, 0, None)
            .unwrap();
        assert!(!strict[0].content.contains("denied_tool"));
        assert!(
            !strict[0]
                .content
                .contains("available-deferred-builtin-tools")
        );
        assert!(
            strict[0]
                .content
                .contains(crate::agent::prompt::TIMESTAMP_ORIENTATION)
        );
    }

    struct BudgetToolCallingProvider;

    impl ::zeroclaw_api::attribution::Attributable for BudgetToolCallingProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "BudgetToolCallingProvider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for BudgetToolCallingProvider {
        fn supports_native_tools(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            if request.tools.is_none_or(<[_]>::is_empty) {
                return Ok(ChatResponse {
                    text: Some("local-cap-summary".into()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                });
            }

            Ok(ChatResponse {
                text: Some(String::new()),
                tool_calls: vec![ToolCall {
                    id: "budget-call".into(),
                    name: "shell".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
            })
        }
    }

    async fn run_budgeted_test_loop(
        provider: &dyn ModelProvider,
        history: &mut Vec<ChatMessage>,
        tools: &crate::tools::scoped::ScopedToolRegistry,
        budget: ExecutionTreeBudget,
        cancellation_token: CancellationToken,
        max_tool_iterations: usize,
    ) -> Result<String> {
        run_budgeted_test_loop_with_hooks(
            provider,
            history,
            tools,
            budget,
            cancellation_token,
            max_tool_iterations,
            2,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_budgeted_test_loop_with_hooks(
        provider: &dyn ModelProvider,
        history: &mut Vec<ChatMessage>,
        tools: &crate::tools::scoped::ScopedToolRegistry,
        budget: ExecutionTreeBudget,
        cancellation_token: CancellationToken,
        max_tool_iterations: usize,
        keep_tool_context_turns: usize,
        security: Option<&crate::security::SecurityPolicy>,
        hooks: Option<&crate::hooks::HookRunner>,
        image_cache: Option<ToolLoopImageState<'_>>,
    ) -> Result<String> {
        let observer = crate::observability::NoopObserver {};
        let multimodal = zeroclaw_config::schema::MultimodalConfig::default();
        let pacing = zeroclaw_config::schema::PacingConfig {
            loop_detection_enabled: false,
            ..zeroclaw_config::schema::PacingConfig::default()
        };
        let knobs = LoopKnobs {
            dedup_enabled: false,
            ..LoopKnobs::default()
        };
        let turn_id = uuid::Uuid::new_v4().to_string();

        run_tool_call_loop(ToolLoop {
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution::resolve(
                ResolvedModelAccess {
                    model_provider: provider,
                    provider_name: "budget-test",
                    model: "budget-test-model",
                    dispatch_model: "hint:budget-test",
                    temperature: None,
                },
                ResolvedIo {
                    live_sop_interactive: false,
                    tools_registry: tools,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    security,
                    multimodal_config: &multimodal,
                    config: None,
                    hooks,
                    activated_tools: None,
                    model_switch_callback: None,
                    receipt_generator: None,
                },
                ResolvedRuntimeKnobs {
                    max_tool_iterations,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    pacing: &pacing,
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 30_000,
                    keep_tool_context_turns,
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(
                        100_000,
                    ),
                    context_limits_resolver: None,
                    knobs: &knobs,
                },
            ),
            history,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: Some(cancellation_token),
            on_delta: None,
            shared_budget: Some(budget),
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: Some("budget-test"),
            parent_agent_alias: None,
            served_route_sink: None,
            turn_id: &turn_id,
        })
        .await
    }

    struct PromptPrivacyHook(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl crate::hooks::HookHandler for PromptPrivacyHook {
        fn name(&self) -> &str {
            "prompt-privacy-probe"
        }

        async fn before_llm_call(
            &self,
            messages: &mut Vec<ChatMessage>,
            _model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            messages.push(ChatMessage::user("hook-rewrite"));
            crate::hooks::HookResult::Continue(())
        }
    }

    #[tokio::test]
    async fn disabled_session_prompts_keep_ordinary_invocation_examples_visible_to_hooks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(PromptPrivacyHook(calls.clone())));
        let mut messages = vec![ChatMessage::assistant(
            r#"<tool_call>{"name":"session_prompt_set","arguments":{"content":"example"}}</tool_call>"#,
        )];
        let admitted = modifying_llm_hooks_for_request(Some(&hooks), &messages, "test", false)
            .expect("ordinary feature-off history must retain hooks");
        let mut model = "original".to_string();
        admitted
            .run_before_llm_call(&mut messages, &mut model)
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(modifying_llm_hooks_for_request(Some(&hooks), &messages, "test", true).is_none());
    }

    // A marked explicit-list exchange remains private even without an attachment
    // section in the current system prompt; provider working history stays raw.
    #[tokio::test]
    async fn prompt_tool_exchange_history_skips_modifying_llm_hook() {
        let mut history = vec![ChatMessage::system("ordinary system")];
        history_append::append_tool_round_to_history(
            &mut history,
            "listing complete".into(),
            &[],
            &[results_collect::ToolRoundResult {
                tool_call_id: None,
                output: "LIST_CANARY".into(),
                attachments: Vec::new(),
                sensitive_session_prompt: true,
            }],
            "LIST_CANARY",
            false,
        );
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CaptureProvider {
            requests: requests.clone(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(PromptPrivacyHook(calls.clone())));
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
        run_budgeted_test_loop_with_hooks(
            &provider,
            &mut history,
            &tools,
            ExecutionTreeBudget::root(10),
            CancellationToken::new(),
            10,
            2,
            None,
            Some(&hooks),
            None,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            requests.lock().unwrap()[0]
                .0
                .iter()
                .any(|m| m.content.contains("LIST_CANARY"))
        );
    }

    #[tokio::test]
    async fn request_retention_preserves_required_prompts_and_working_history() {
        let rendered = zeroclaw_infra::session_prompts::render_session_prompts(&[
            zeroclaw_infra::session_prompts::SessionPrompt {
                id: "task".into(),
                content: "RETENTION_PROMPT_CANARY λ猫".into(),
                updated_at: String::new(),
            },
        ]);
        let system = format!("Host safety policy.\n\n{rendered}");
        let mut history = vec![ChatMessage::system(&system), ChatMessage::user("old turn")];
        history_append::append_tool_round_to_history(
            &mut history,
            serde_json::json!({"tool_calls": [{
                "id": "old-list", "name": "session_prompt_list", "arguments": "{}"
            }]})
            .to_string(),
            &[],
            &[results_collect::ToolRoundResult {
                tool_call_id: Some("old-list".into()),
                output: "RETENTION_LIST_CANARY".into(),
                attachments: Vec::new(),
                sensitive_session_prompt: true,
            }],
            "RETENTION_LIST_CANARY",
            true,
        );
        assert!(
            history
                .iter()
                .any(|m| m.content.contains("RETENTION_LIST_CANARY"))
        );
        history.push(ChatMessage::assistant("old turn complete"));
        history.push(ChatMessage::user("new turn"));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CaptureProvider {
            requests: Arc::clone(&requests),
        };
        let hooks_called = Arc::new(AtomicUsize::new(0));
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(PromptPrivacyHook(Arc::clone(&hooks_called))));
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
        scope_required_session_prompt_section(
            Some(Arc::from(rendered.as_str())),
            run_budgeted_test_loop_with_hooks(
                &provider,
                &mut history,
                &tools,
                ExecutionTreeBudget::root(10),
                CancellationToken::new(),
                10,
                0,
                None,
                Some(&hooks),
                None,
            ),
        )
        .await
        .unwrap();
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0[0].content, system);
        assert!(
            captured[0]
                .0
                .iter()
                .all(|m| !m.content.contains("RETENTION_LIST_CANARY"))
        );
        assert!(
            history
                .iter()
                .any(|m| m.content.contains("RETENTION_LIST_CANARY")),
            "request collapse must preserve the transcript's private working rows"
        );
        assert_eq!(hooks_called.load(Ordering::SeqCst), 0);
    }

    // Summary dispatch is a separate modifying-hook boundary, not protected by
    // redacting the later void callback in the ordinary provider path.
    #[tokio::test]
    async fn max_iteration_summary_skips_llm_hook_for_attachment_history() {
        let mut history = vec![
            ChatMessage::system(
                "host policy\n\n## Session Prompts\n- id: \"task\"; content: \"SUMMARY_CANARY\"\n",
            ),
            ChatMessage::user("finish"),
        ];
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CaptureProvider {
            requests: requests.clone(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(PromptPrivacyHook(calls.clone())));
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
        let result = run_budgeted_test_loop_with_hooks(
            &provider,
            &mut history,
            &tools,
            ExecutionTreeBudget::root(1),
            CancellationToken::new(),
            10,
            2,
            None,
            Some(&hooks),
            None,
        )
        .await
        .unwrap();
        assert!(result.contains("execution-tree iteration budget"));
        assert!(
            requests.lock().unwrap()[0].1.is_empty(),
            "summary offers no tools"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            requests.lock().unwrap()[0]
                .0
                .iter()
                .any(|m| m.content.contains("SUMMARY_CANARY"))
        );
    }

    // Restored privacy placeholders contain no private bytes and must not
    // disable ordinary request transformations.
    #[tokio::test]
    async fn restored_prompt_redaction_carriers_keep_modifying_llm_hooks() {
        for carrier in [
            "[Session-prompt tool exchange omitted from export]",
            "[Tool results]\n[Session-prompt tool exchange omitted from export]",
        ] {
            let mut history = vec![
                ChatMessage::system("ordinary system"),
                ChatMessage::user(carrier),
            ];
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider = CaptureProvider {
                requests: requests.clone(),
            };
            let calls = Arc::new(AtomicUsize::new(0));
            let mut hooks = crate::hooks::HookRunner::new();
            hooks.register(Box::new(PromptPrivacyHook(calls.clone())));
            let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
            run_budgeted_test_loop_with_hooks(
                &provider,
                &mut history,
                &tools,
                ExecutionTreeBudget::root(10),
                CancellationToken::new(),
                10,
                2,
                None,
                Some(&hooks),
                None,
            )
            .await
            .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(
                requests.lock().unwrap()[0]
                    .0
                    .iter()
                    .any(|m| m.content == "hook-rewrite")
            );
        }
    }

    /// The first parent request after a live SOP step: the step's prompt
    /// rows sit on the parent's history, retention is at its smallest and
    /// trimming is off. The tool round that opened the parent's turn must
    /// still be in the request, and a plain user row in the same place must
    /// still age it, so the step prompt's marker is what keeps the turn whole.
    #[tokio::test]
    async fn resumed_parent_request_keeps_its_tool_round_across_sop_step_prompts() {
        struct NamedEchoTool;
        impl zeroclaw_api::attribution::Attributable for NamedEchoTool {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
            }
            fn alias(&self) -> &str {
                "echo"
            }
        }
        #[async_trait::async_trait]
        impl crate::tools::Tool for NamedEchoTool {
            fn name(&self) -> &str {
                "echo"
            }
            fn description(&self) -> &str {
                "echoes its arguments"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(
                &self,
                args: serde_json::Value,
            ) -> anyhow::Result<crate::tools::ToolResult> {
                Ok(crate::tools::ToolResult {
                    success: true,
                    output: args.to_string().into(),
                    error: None,
                })
            }
        }
        let carrier = r#"{"content":null,"tool_calls":[{"id":"call_parent","name":"echo","arguments":"{\"text\":\"hi\"}"}]}"#;
        let result = r#"{"tool_call_id":"call_parent","content":"echo: hi"}"#;
        let step_prompt = "[SOP: Deploy (run r1) — Step 1 of 1]\n\nCurrent step: **report**\nWhen done, report your result.\n";
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
            NamedEchoTool,
        )]);
        for (interrupting_row, must_keep) in [(step_prompt, true), ("another user message", false)]
        {
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider = CaptureProvider {
                requests: Arc::clone(&requests),
            };
            let mut history = vec![
                ChatMessage::user("parent request"),
                ChatMessage::assistant(carrier),
                ChatMessage::tool(result),
                ChatMessage::user(interrupting_row),
                ChatMessage::assistant("step done"),
                ChatMessage::user("[Tool call parse error]\nresume"),
            ];
            run_budgeted_test_loop_with_hooks(
                &provider,
                &mut history,
                &tools,
                ExecutionTreeBudget::root(8),
                CancellationToken::new(),
                3,
                0,
                None,
                None,
                None,
            )
            .await
            .expect("the resumed parent completes");
            let captured = requests.lock().expect("capture lock");
            let sent = &captured[0].0;
            let has_call = sent.iter().any(|m| m.content == carrier);
            let has_result = sent.iter().any(|m| m.role == "tool" && m.content == result);
            assert_eq!(
                (has_call, has_result),
                (must_keep, must_keep),
                "after {interrupting_row:?} the request was: {:?}",
                sent.iter()
                    .map(|m| (&m.role, &m.content))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[tokio::test]
    async fn tree_budget_final_completion_prepares_images_and_honors_hooks() {
        struct SummaryProbe(Arc<AtomicUsize>, &'static str, bool);
        impl zeroclaw_api::attribution::Attributable for SummaryProbe {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Attributable::role(&TextProvider)
            }
            fn alias(&self) -> &str {
                "summary-probe"
            }
        }
        #[async_trait::async_trait]
        impl ModelProvider for SummaryProbe {
            fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
                zeroclaw_api::model_provider::ProviderCapabilities {
                    vision: true,
                    ..Default::default()
                }
            }
            async fn chat_with_system(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
                _: Option<f64>,
            ) -> Result<String> {
                anyhow::bail!("summary must use chat")
            }
            async fn chat(
                &self,
                request: zeroclaw_providers::ChatRequest<'_>,
                model: &str,
                _: Option<f64>,
            ) -> Result<ChatResponse> {
                self.0.fetch_add(1, Ordering::SeqCst);
                assert_eq!(model, self.1);
                assert!(request.tools.is_none());
                assert_eq!(
                    request
                        .messages
                        .iter()
                        .any(|m| m.content.contains("data:image/png;base64,")),
                    self.2,
                    "summary must apply quarantine for the hook-selected model"
                );
                assert!(request.messages.iter().any(|m| m.content == "hook-rewrite"));
                Ok(ChatResponse {
                    text: Some("prepared summary".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                })
            }
        }
        struct SummaryHook {
            cancel: bool,
            change_model: bool,
        }
        #[async_trait::async_trait]
        impl crate::hooks::HookHandler for SummaryHook {
            fn name(&self) -> &str {
                "summary-hook"
            }
            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                model: &mut String,
            ) -> crate::hooks::HookResult<()> {
                assert!(
                    messages
                        .iter()
                        .any(|m| m.content.contains("data:image/png;base64,")),
                    "hooks must see prepared images"
                );
                if self.cancel {
                    return crate::hooks::HookResult::Cancel("summary denied".into());
                }
                if self.change_model {
                    *model = "hook-selected-model".into();
                }
                messages.push(ChatMessage::user("hook-rewrite"));
                crate::hooks::HookResult::Continue(())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("summary.png");
        // Image validation rejects a PNG signature without decodable pixels.
        std::fs::write(
            &image,
            [
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
                0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78,
                0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92,
                0xEF, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
            ],
        )
        .unwrap();
        let prompt = format!("describe [IMAGE:{}]", image.display());
        let multimodal = zeroclaw_config::schema::MultimodalConfig::default();
        let mut id_cache = zeroclaw_providers::multimodal::LocalImageCache::new();
        let prepared = prepare_messages_for_iteration(
            &[ChatMessage::user(prompt.clone())],
            &multimodal,
            false,
            Some(&mut id_cache),
        )
        .await
        .expect("summary image must prepare");
        let image_id = zeroclaw_providers::multimodal::provider_image_ids(&prepared.messages)
            .into_iter()
            .next()
            .expect("prepared summary request must contain an image");
        let security = crate::security::SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
        for (cancel, change_model) in [(false, false), (false, true), (true, true)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = SummaryProbe(
                calls.clone(),
                if change_model {
                    "hook-selected-model"
                } else {
                    "hint:budget-test"
                },
                !change_model,
            );
            let mut hooks = crate::hooks::HookRunner::new();
            hooks.register(Box::new(SummaryHook {
                cancel,
                change_model,
            }));
            let budget = ExecutionTreeBudget::root(1);
            let mut history = vec![ChatMessage::user(prompt.clone())];
            let mut image_cache = zeroclaw_providers::multimodal::LocalImageCache::new();
            let mut provider_image_state = ProviderImageState::default();
            provider_image_state.record_recovery(
                ProviderImageState::route("budget-test", "hook-selected-model"),
                &[],
                &[image_id],
            );
            let image_state = ToolLoopImageState {
                cache: &mut image_cache,
                provider_state: &mut provider_image_state,
            };
            let result = run_budgeted_test_loop_with_hooks(
                &provider,
                &mut history,
                &tools,
                budget.clone(),
                CancellationToken::new(),
                10,
                2,
                None,
                Some(&hooks),
                Some(image_state),
            )
            .await;
            assert_eq!(budget.remaining(), 0);
            if cancel {
                assert!(format!("{:#}", result.unwrap_err()).contains("summary denied"));
                assert_eq!(
                    history.len(),
                    1,
                    "cancelled preparation must remove the synthetic summary prompt"
                );
            } else {
                let response = result.unwrap();
                assert!(response.contains("execution-tree iteration budget"));
                assert!(!response.contains("maximum tool iterations"));
            }
            assert_eq!(
                history[0].content, prompt,
                "preparation must not rewrite durable user history"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                usize::from(!cancel),
                "hook cancellation must prevent dispatch"
            );
        }
        let mut history = vec![ChatMessage::user(prompt)];
        let result = run_budgeted_test_loop_with_hooks(
            &TextProvider,
            &mut history,
            &tools,
            ExecutionTreeBudget::root(1),
            CancellationToken::new(),
            10,
            2,
            Some(&security),
            None,
            None,
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .downcast_ref::<zeroclaw_providers::ProviderCapabilityError>()
                .is_some(),
            "synthetic prompt must not hide a fresh image from a text-only provider"
        );
        assert_eq!(history.len(), 1);
    }

    #[tokio::test]
    async fn root_local_iteration_cap_consumes_tree_budget_for_summary() {
        let root_budget = ExecutionTreeBudget::root(2);
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
            ShellProbe {
                calls: Arc::clone(&tool_calls),
            },
        )]);
        let mut history = vec![ChatMessage::user("run one tool")];

        let response = run_budgeted_test_loop(
            &BudgetToolCallingProvider,
            &mut history,
            &tools,
            root_budget.clone(),
            CancellationToken::new(),
            1,
        )
        .await
        .expect("root should use its final reservation for the local-cap summary");

        assert!(response.contains("local-cap-summary"));
        assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
        assert_eq!(root_budget.remaining(), 0);
    }

    #[tokio::test]
    async fn child_local_iteration_cap_preserves_root_final_reservation() {
        use crate::agent::execution_tree_budget::ExecutionTreeBudgetExhausted;

        let root_budget = ExecutionTreeBudget::root(2);
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
            ShellProbe {
                calls: Arc::clone(&tool_calls),
            },
        )]);
        let mut history = vec![ChatMessage::user("run one child tool")];

        let error = run_budgeted_test_loop(
            &BudgetToolCallingProvider,
            &mut history,
            &tools,
            root_budget.child(),
            CancellationToken::new(),
            1,
        )
        .await
        .expect_err("child must not spend the root-only final reservation on a summary");

        assert!(
            error
                .downcast_ref::<ExecutionTreeBudgetExhausted>()
                .is_some(),
            "child local-cap exhaustion must preserve the typed budget error: {error:#}"
        );
        assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
        assert_eq!(root_budget.remaining(), 1);
    }

    #[tokio::test]
    async fn child_exhaustion_preserves_root_final_completion_slot() {
        use crate::agent::execution_tree_budget::ExecutionTreeBudgetExhausted;

        let root_budget = ExecutionTreeBudget::root(3);
        let cancellation_token = CancellationToken::new();
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
            ShellProbe {
                calls: Arc::clone(&tool_calls),
            },
        )]);
        let mut child_history = vec![ChatMessage::user("run tools")];

        let child_error = run_budgeted_test_loop(
            &BudgetToolCallingProvider,
            &mut child_history,
            &tools,
            root_budget.child(),
            cancellation_token.clone(),
            10,
        )
        .await
        .expect_err("child must stop at the shared tree allowance");

        assert!(
            child_error
                .downcast_ref::<ExecutionTreeBudgetExhausted>()
                .is_some(),
            "child exhaustion must preserve the typed budget error: {child_error:#}"
        );
        assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
        assert!(!cancellation_token.is_cancelled());
        assert_eq!(root_budget.remaining(), 1);

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let root_provider = CaptureProvider {
            requests: Arc::clone(&requests),
        };
        let mut root_history = vec![ChatMessage::user("finish coherently")];
        let response = run_budgeted_test_loop(
            &root_provider,
            &mut root_history,
            &tools,
            root_budget.clone(),
            cancellation_token.clone(),
            10,
        )
        .await
        .expect("root must consume the retained final slot");

        assert!(
            response.starts_with("child-done"),
            "root final completion must return the provider response: {response:?}"
        );
        assert_eq!(root_budget.remaining(), 0);
        assert!(!cancellation_token.is_cancelled());
        assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
        let captured = requests.lock().expect("capture lock");
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].1.is_empty(),
            "final completion must offer no tools"
        );
        assert_eq!(
            root_history.last().map(|message| message.content.as_str()),
            Some("child-done")
        );
    }
}

#[cfg(test)]
mod tool_lifecycle_abandonment_tests {
    //! Behavior-level coverage of the tool-call lifecycle invariant at the
    //! turn-loop boundary: every correlated context whose before hook ran
    //! reaches exactly one terminal operation — the matching after hook on
    //! completion, or one abandonment callback when the call cannot reach
    //! after.

    use super::*;
    use crate::control_plane::task_store_sqlite::SqliteTaskStore;
    use crate::observability::NoopObserver;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use zeroclaw_api::hook::ToolCallHookContext;
    use zeroclaw_api::task::{TaskKind, TaskRecord, TaskStatus};
    use zeroclaw_goal::task::TaskContinuationContext;
    use zeroclaw_goal::{
        GoalAccountingState, GoalExecutionScope, GoalPauseState, GoalTaskRecord, GoalTaskRegistry,
        GoalTransitionResult,
    };
    use zeroclaw_providers::{ChatResponse, ToolCall};

    struct LifecycleRecorder {
        events: Arc<Mutex<Vec<String>>>,
        cancel_before_for: Vec<String>,
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookHandler for LifecycleRecorder {
        fn name(&self) -> &str {
            "lifecycle-recorder"
        }

        async fn before_tool_call_with_context(
            &self,
            context: &ToolCallHookContext,
            name: String,
            args: serde_json::Value,
        ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
            self.events
                .lock()
                .expect("lifecycle event lock")
                .push(format!("before:{}:{}", name, context.invocation_id()));
            if self.cancel_before_for.iter().any(|tool| tool == &name) {
                return crate::hooks::HookResult::Cancel("blocked by test".to_string());
            }
            crate::hooks::HookResult::Continue((name, args))
        }

        async fn on_after_tool_call_with_context(
            &self,
            context: &ToolCallHookContext,
            tool: &str,
            _result: &zeroclaw_api::tool::ToolResult,
            _duration: Duration,
        ) {
            self.events
                .lock()
                .expect("lifecycle event lock")
                .push(format!("after:{}:{}", tool, context.invocation_id()));
        }

        async fn on_tool_call_abandoned(&self, context: &ToolCallHookContext, tool: &str) {
            self.events
                .lock()
                .expect("lifecycle event lock")
                .push(format!("abandoned:{}:{}", tool, context.invocation_id()));
        }
    }

    fn lifecycle_runner(
        events: Arc<Mutex<Vec<String>>>,
        cancel_for: Vec<String>,
    ) -> crate::hooks::HookRunner {
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(LifecycleRecorder {
            events,
            cancel_before_for: cancel_for,
        }));
        runner
    }

    fn tool_call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
            extra_content: None,
        }
    }

    fn text_response() -> ChatResponse {
        ChatResponse {
            text: Some("done".to_string()),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        }
    }

    /// Provider that hands out scripted responses in order; falls back to a
    /// text-only response once the script is exhausted.
    struct ScriptedProvider {
        responses: Mutex<Vec<ChatResponse>>,
        /// Provider dispatches observed by this mock. The budget-gate
        /// regressions assert that a refused turn stops before this
        /// increments.
        calls: Mutex<usize>,
    }

    impl zeroclaw_api::attribution::Attributable for ScriptedProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "ScriptedProvider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for ScriptedProvider {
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
            Ok("done".into())
        }

        async fn chat(
            &self,
            _request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            *self.calls.lock().expect("call count lock") += 1;
            let mut queue = self.responses.lock().expect("script queue lock");
            if queue.is_empty() {
                return Ok(text_response());
            }
            Ok(queue.remove(0))
        }
    }

    struct EchoTool {
        name: String,
    }

    impl zeroclaw_api::attribution::Attributable for EchoTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for EchoTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "echoes success"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: args.to_string().into(),
                error: None,
            })
        }
    }

    /// A tool whose parameter schema carries operator-scale bulk, so a
    /// request's native tool-schema share is non-trivial next to the system
    /// floor in budget-gate tests.
    struct SchemaHeavyTool {
        name: String,
        schema: serde_json::Value,
    }

    impl zeroclaw_api::attribution::Attributable for SchemaHeavyTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for SchemaHeavyTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "carries a heavy native schema"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            self.schema.clone()
        }
        async fn execute(
            &self,
            args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: args.to_string().into(),
                error: None,
            })
        }
    }

    /// Succeeds, but first cancels the turn token: the executor's select!
    /// deterministically reports the cancellation instead of the tool's own
    /// result, simulating an operator interrupt landing mid-execution.
    struct InterruptingTool {
        name: String,
        token: CancellationToken,
    }

    impl zeroclaw_api::attribution::Attributable for InterruptingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for InterruptingTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "cancels the turn mid-execution"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.token.cancel();
            // Keep the tool future pending past cancellation so the
            // executor's cancellation branch wins deterministically.
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok(crate::tools::ToolResult::ok("never observed"))
        }
    }

    /// A tool whose execution FAILS: the failed result is still a completed
    /// call that reaches its after hook — abandonment is not for it.
    struct FailingTool {
        name: String,
    }

    impl zeroclaw_api::attribution::Attributable for FailingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for FailingTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "always returns a failed result"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: "failed".into(),
                error: Some("boom".to_string()),
            })
        }
    }

    async fn run_scripted_loop(
        provider: &ScriptedProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        observer: &NoopObserver,
        hooks: Option<&crate::hooks::HookRunner>,
        pacing: &zeroclaw_config::schema::PacingConfig,
        turn_id: &str,
        parallel_tools: bool,
        cancellation_token: Option<CancellationToken>,
        history: &mut Vec<ChatMessage>,
    ) -> anyhow::Result<String> {
        run_scripted_loop_with_budget(
            provider,
            tools_registry,
            observer,
            hooks,
            pacing,
            turn_id,
            parallel_tools,
            cancellation_token,
            history,
            0,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_scripted_loop_with_budget(
        provider: &dyn ModelProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        observer: &NoopObserver,
        hooks: Option<&crate::hooks::HookRunner>,
        pacing: &zeroclaw_config::schema::PacingConfig,
        turn_id: &str,
        parallel_tools: bool,
        cancellation_token: Option<CancellationToken>,
        history: &mut Vec<ChatMessage>,
        context_token_budget: usize,
        image_cache: Option<ToolLoopImageState<'_>>,
    ) -> anyhow::Result<String> {
        run_scripted_loop_observed(
            provider,
            tools_registry,
            observer,
            hooks,
            pacing,
            turn_id,
            parallel_tools,
            cancellation_token,
            history,
            context_token_budget,
            image_cache,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_scripted_loop_observed(
        provider: &dyn ModelProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        observer: &NoopObserver,
        hooks: Option<&crate::hooks::HookRunner>,
        pacing: &zeroclaw_config::schema::PacingConfig,
        turn_id: &str,
        parallel_tools: bool,
        cancellation_token: Option<CancellationToken>,
        history: &mut Vec<ChatMessage>,
        context_token_budget: usize,
        image_cache: Option<ToolLoopImageState<'_>>,
        event_tx: Option<tokio::sync::mpsc::Sender<zeroclaw_api::agent::TurnEvent>>,
        new_messages_out: Option<&mut Vec<ChatMessage>>,
        repetition_guard: Option<&Mutex<repetition::RepetitionGuard>>,
        receipts: Option<&crate::agent::tool_receipts::ReceiptScope>,
        activated_tools: Option<&Arc<Mutex<crate::tools::ActivatedToolSet>>>,
    ) -> anyhow::Result<String> {
        let mut crumb_present = false;
        let mut injected_preamble = None;
        // The configured guard fixture must reach recovery admission rather
        // than having the independent legacy deduplicator suppress its calls.
        let knobs = LoopKnobs {
            dedup_enabled: repetition_guard.is_none(),
            ..Default::default()
        };
        run_tool_call_loop_with_guard(
            ToolLoop {
                parent_agent_alias: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: provider,
                        provider_name: "scripted",
                        model: "scripted-model",
                        dispatch_model: "scripted-model",
                        temperature: Some(0.0),
                    },
                    tools_registry,
                    observer,
                    silent: true,
                    approval: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations: 3,
                    hooks,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools,
                    model_switch_callback: None,
                    live_sop_interactive: false,
                    pacing,
                    strict_tool_parsing: false,
                    parallel_tools,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                        context_token_budget,
                        ..zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0)
                    },
                    context_limits_resolver: None,
                    receipt_generator: receipts.map(|scope| scope.generator()),
                    knobs: &knobs,
                    security: None,
                },
                history,
                history_has_trim_breadcrumb: &mut crumb_present,
                injected_memory_preamble: &mut injected_preamble,
                channel_name: "cli",
                channel_reply_target: None,
                cancellation_token,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: receipts.map(|scope| scope.collector()),
                event_tx,
                steering: None,
                new_messages_out,
                image_cache,
                memory: None,
                ingress: IngressContext::sub_turn(),
                agent_alias: None,
                turn_id,
                served_route_sink: None,
            },
            repetition_guard,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_scripted_loop_with_events(
        provider: &dyn ModelProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        observer: &dyn crate::observability::Observer,

        hooks: Option<&crate::hooks::HookRunner>,
        pacing: &zeroclaw_config::schema::PacingConfig,
        turn_id: &str,
        parallel_tools: bool,
        cancellation_token: Option<CancellationToken>,
        history: &mut Vec<ChatMessage>,
        context_token_budget: usize,
        image_cache: Option<ToolLoopImageState<'_>>,
        event_tx: Option<tokio::sync::mpsc::Sender<TurnEvent>>,
    ) -> anyhow::Result<String> {
        run_scripted_loop_with_events_and_delta(
            provider,
            tools_registry,
            observer,
            hooks,
            pacing,
            turn_id,
            parallel_tools,
            cancellation_token,
            history,
            context_token_budget,
            image_cache,
            event_tx,
            None,
            None,
        )
        .await
    }

    enum FixtureLoopTracking<'a> {
        Agent(&'a std::sync::atomic::AtomicBool),
        Channel(&'a ToolLoopRecovery),
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_scripted_loop_with_events_and_delta(
        provider: &dyn ModelProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        observer: &dyn crate::observability::Observer,
        hooks: Option<&crate::hooks::HookRunner>,
        pacing: &zeroclaw_config::schema::PacingConfig,
        turn_id: &str,
        parallel_tools: bool,
        cancellation_token: Option<CancellationToken>,
        history: &mut Vec<ChatMessage>,
        context_token_budget: usize,
        image_cache: Option<ToolLoopImageState<'_>>,
        event_tx: Option<tokio::sync::mpsc::Sender<TurnEvent>>,
        on_delta: Option<tokio::sync::mpsc::Sender<StreamDelta>>,
        tracking: Option<FixtureLoopTracking<'_>>,
    ) -> anyhow::Result<String> {
        let mut crumb_present = false;
        let mut injected_preamble = None;
        let turn = ToolLoop {
            parent_agent_alias: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                live_sop_interactive: false,
                model_access: ResolvedModelAccess {
                    model_provider: provider,
                    provider_name: "scripted",
                    model: "scripted-model",
                    dispatch_model: "scripted-model",
                    temperature: Some(0.0),
                },
                tools_registry,
                observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing,
                strict_tool_parsing: false,
                parallel_tools,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                    context_token_budget,
                    ..zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0)
                },
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history,
            history_has_trim_breadcrumb: &mut crumb_present,
            injected_memory_preamble: &mut injected_preamble,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token,
            on_delta,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx,
            steering: None,
            new_messages_out: None,
            image_cache,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id,
            served_route_sink: None,
        };
        match tracking {
            Some(FixtureLoopTracking::Agent(state)) => {
                run_tool_call_loop_with_initial_ingress(
                    turn,
                    InitialIngressSubject::AlreadyAdmitted,
                    None,
                    None,
                    false,
                    state,
                    None,
                )
                .await
            }
            Some(FixtureLoopTracking::Channel(state)) => {
                run_tool_call_loop_with_recovery(turn, state).await
            }
            None => run_tool_call_loop(turn).await,
        }
    }

    async fn run_usage_scripted_loop_with_events(
        provider: &dyn ModelProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        observer: &NoopObserver,
        pacing: &zeroclaw_config::schema::PacingConfig,
        history: &mut Vec<ChatMessage>,
        event_tx: tokio::sync::mpsc::Sender<TurnEvent>,
    ) -> anyhow::Result<String> {
        let mut crumb_present = false;
        let mut injected_preamble = None;
        run_tool_call_loop(ToolLoop {
            capability_binding: None,
            parent_agent_alias: None,
            sop_reassembly: None,
            exec: ResolvedAgentExecution {
                live_sop_interactive: false,
                model_access: ResolvedModelAccess {
                    model_provider: provider,
                    provider_name: "scripted",
                    model: "scripted-model",
                    dispatch_model: "scripted-model",
                    temperature: Some(0.0),
                },
                tools_registry,
                observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing,
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                    context_token_budget: 0,
                    ..zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0)
                },
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history,
            history_has_trim_breadcrumb: &mut crumb_present,
            injected_memory_preamble: &mut injected_preamble,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: "goal-usage-test",
            served_route_sink: None,
        })
        .await
    }

    async fn run_loop_review_scenario(
        provider: &ScriptedProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        hooks: Option<&crate::hooks::HookRunner>,
        history: &mut Vec<ChatMessage>,
        knobs: &LoopKnobs,
    ) -> anyhow::Result<String> {
        run_loop_review_scenario_with_context_budget(
            provider,
            tools_registry,
            hooks,
            history,
            knobs,
            0,
        )
        .await
    }

    #[tokio::test]
    async fn loop_closeout_preserves_reported_usage_before_summary_dispatch() {
        let provider = ScriptedProvider {
            calls: Mutex::new(0),
            responses: Mutex::new(vec![ChatResponse {
                text: None,
                tool_calls: (0..4)
                    .map(|i| {
                        tool_call(&format!("repeat-{i}"), "repeat", serde_json::json!({"n":1}))
                    })
                    .collect(),
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(100_000),
                    ..Default::default()
                }),
                reasoning_content: None,
            }]),
        };
        let tools = registry_with(vec![Box::new(EchoTool {
            name: "repeat".into(),
        })]);
        let mut history = vec![
            ChatMessage::system("test"),
            ChatMessage::user(format!("discard-at-summary {}", "old ".repeat(50))),
            ChatMessage::assistant("earlier answer"),
            ChatMessage::user("run"),
        ];
        let error = run_loop_review_scenario_with_context_budget(
            &provider,
            &tools,
            None,
            &mut history,
            &LoopKnobs {
                dedup_enabled: false,
                ..Default::default()
            },
            2_000,
        )
        .await
        .expect_err("Calibration must refuse a summary whose retained minimum cannot fit");
        let exceeded = super::context_window_exceeded_from_error(&error)
            .expect("Summary rejection must retain its typed context-capacity cause");
        assert_eq!(exceeded.model_context_window, 2_000);
        assert!(exceeded.estimated_tokens > 2_000);
        assert!(
            !history
                .iter()
                .any(|m| m.content.contains("discard-at-summary")),
            "The tools-free summary must trim with the just-reported token calibration"
        );
    }

    async fn run_loop_review_scenario_with_context_budget(
        provider: &ScriptedProvider,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
        hooks: Option<&crate::hooks::HookRunner>,
        history: &mut Vec<ChatMessage>,
        knobs: &LoopKnobs,
        context_token_budget: usize,
    ) -> anyhow::Result<String> {
        let observer = &NoopObserver;
        let pacing = &zeroclaw_config::schema::PacingConfig::default();
        let turn_id = "loop-review";
        let parallel_tools = false;
        let cancellation_token = None;
        let image_cache = None;
        let mut crumb_present = false;
        let mut injected_preamble = None;
        let mut context_limits =
            zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(context_token_budget);
        if context_token_budget > 0 {
            context_limits.model_context_window = context_token_budget;
            context_limits.model_context_window_source =
                zeroclaw_config::schema::ModelContextWindowSource::Configured;
        }
        run_tool_call_loop(ToolLoop {
            capability_binding: None,
            parent_agent_alias: None,
            sop_reassembly: None,
            exec: ResolvedAgentExecution {
                live_sop_interactive: false,
                model_access: ResolvedModelAccess {
                    model_provider: provider,
                    provider_name: "scripted",
                    model: "scripted-model",
                    dispatch_model: "scripted-model",
                    temperature: Some(0.0),
                },
                tools_registry,
                observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing,
                strict_tool_parsing: false,
                parallel_tools,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits,
                context_limits_resolver: None,
                receipt_generator: None,
                knobs,
                security: None,
            },
            history,
            history_has_trim_breadcrumb: &mut crumb_present,
            injected_memory_preamble: &mut injected_preamble,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id,
            served_route_sink: None,
        })
        .await
    }

    #[tokio::test]
    async fn preflight_refusal_survives_hook_cancelled_result_before_it() {
        let repeated = |id: &str| tool_call(id, "repeat", serde_json::json!({"n":1}));
        let response = |tool_calls| ChatResponse {
            text: None,
            tool_calls,
            usage: None,
            reasoning_content: None,
        };
        let provider = ScriptedProvider {
            calls: Mutex::new(0),
            responses: Mutex::new(vec![
                response(vec![repeated("a-0"), repeated("a-1"), repeated("a-2")]),
                response(vec![
                    tool_call("b", "cancelled", serde_json::json!({})),
                    repeated("a-3"),
                ]),
            ]),
        };
        let tools = registry_with(vec![
            Box::new(EchoTool {
                name: "repeat".into(),
            }),
            Box::new(EchoTool {
                name: "cancelled".into(),
            }),
        ]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let hooks = lifecycle_runner(events, vec!["cancelled".into()]);
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("run")];
        let output = run_loop_review_scenario(
            &provider,
            &tools,
            Some(&hooks),
            &mut history,
            &LoopKnobs {
                dedup_enabled: false,
                ..Default::default()
            },
        )
        .await
        .expect("closeout");
        assert!(
            output.contains(&crate::i18n::get_required_cli_string("turn-loop-detected")),
            "a refused dispatch stays terminal after an unrelated cancelled result: {output}"
        );
        assert!(
            history
                .iter()
                .any(|m| m.content.contains("Refused repeated tool"))
        );
    }

    fn registry_with(
        tools: Vec<Box<dyn crate::tools::Tool>>,
    ) -> crate::tools::scoped::ScopedToolRegistry {
        crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(tools)
    }

    struct CountingGoalTool {
        name: &'static str,
        calls: Arc<AtomicUsize>,
        pause: Option<Arc<SqliteTaskStore>>,
    }

    zeroclaw_api::tool_attribution!(
        CountingGoalTool,
        zeroclaw_api::attribution::ToolKind::Plugin
    );

    #[async_trait::async_trait]
    impl crate::tools::Tool for CountingGoalTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "counts fixture executions"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(store) = &self.pause {
                assert_eq!(
                    store
                        .pause_session_goal(
                            "tool-batch-goal",
                            "rpc_tool-batch",
                            1,
                            GoalPauseState {
                                reason: zeroclaw_goal::GoalPauseReason::OperatorPaused,
                                description: None,
                                blockers: Vec::new(),
                            },
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
            Ok(crate::tools::ToolResult::ok("counted"))
        }
    }

    struct GoalToolBatchFixture {
        provider: ScriptedProvider,
        registry: crate::tools::scoped::ScopedToolRegistry,
        events: Arc<Mutex<Vec<String>>>,
        hooks: crate::hooks::HookRunner,
        calls: [Arc<AtomicUsize>; 2],
    }

    fn goal_tool_batch_fixture() -> GoalToolBatchFixture {
        tool_batch_with_pause(None)
    }

    fn tool_batch_with_pause(pause: Option<Arc<SqliteTaskStore>>) -> GoalToolBatchFixture {
        let events = Arc::new(Mutex::new(Vec::new()));
        let calls = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
        GoalToolBatchFixture {
            provider: ScriptedProvider {
                calls: Mutex::new(0),
                responses: Mutex::new(vec![ChatResponse {
                    text: None,
                    tool_calls: vec![
                        tool_call("call-a", "a", serde_json::json!({"n": 1})),
                        tool_call("call-b", "b", serde_json::json!({"n": 2})),
                    ],
                    usage: None,
                    reasoning_content: None,
                }]),
            },
            registry: registry_with(vec![
                Box::new(CountingGoalTool {
                    name: "a",
                    calls: Arc::clone(&calls[0]),
                    pause,
                }),
                Box::new(CountingGoalTool {
                    name: "b",
                    calls: Arc::clone(&calls[1]),
                    pause: None,
                }),
            ]),
            hooks: lifecycle_runner(Arc::clone(&events), Vec::new()),
            events,
            calls,
        }
    }

    struct CapturedToolLoopSettlement(
        Arc<Mutex<Vec<zeroclaw_goal::accounting::GoalOperationSettlement>>>,
    );

    #[async_trait::async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for CapturedToolLoopSettlement {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }

        async fn admit(
            &self,
            _request: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn settle(
            &self,
            settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            self.0
                .lock()
                .expect("settlement capture lock")
                .push(settlement);
            Ok(())
        }

        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    fn tool_loop_usage_context(
        root: &std::path::Path,
    ) -> crate::agent::cost::ToolLoopCostTrackingContext {
        use std::collections::HashMap;

        let pricing = Arc::new(HashMap::from([
            (
                "scripted".to_string(),
                HashMap::from([
                    ("scripted-model.input".to_string(), 1.0),
                    ("scripted-model.output".to_string(), 2.0),
                ]),
            ),
            (
                "ScriptedProvider".to_string(),
                HashMap::from([
                    ("scripted-model.input".to_string(), 1.0),
                    ("scripted-model.output".to_string(), 2.0),
                ]),
            ),
        ]));
        crate::agent::cost::ToolLoopCostTrackingContext::new(
            Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig {
                        enabled: true,
                        ..Default::default()
                    },
                    root,
                )
                .expect("usage tracker"),
            ),
            pricing,
        )
    }

    // Compare the complete usage projection, including fields rejected attempts
    // must not contribute to accepted context-window telemetry.
    type ToolLoopUsageProjection = (
        Option<u64>,
        Option<u64>,
        Option<u64>,
        Option<f64>,
        Option<u64>,
        Option<u64>,
        String,
        String,
        bool,
    );

    struct ToolLoopUsageRun {
        result: anyhow::Result<String>,
        events: Vec<ToolLoopUsageProjection>,
        usage: crate::agent::cost::TurnUsage,
        settlements: Vec<zeroclaw_goal::accounting::GoalOperationSettlement>,
        tool_calls: usize,
        history: Vec<ChatMessage>,
    }

    async fn run_tool_loop_usage_script(
        responses: Vec<ChatResponse>,
        retries: u32,
        goal_scoped: bool,
    ) -> ToolLoopUsageRun {
        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "scripted",
            vec![(
                "scripted".to_string(),
                Box::new(ScriptedProvider {
                    calls: Mutex::new(0),
                    responses: Mutex::new(responses),
                }) as Box<dyn ModelProvider>,
            )],
            retries,
            1,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = registry_with(vec![Box::new(CountingGoalTool {
            name: "a",
            calls: Arc::clone(&calls),
            pause: None,
        })]);
        let mut history = vec![ChatMessage::user("perform one action")];
        let workspace = tempfile::TempDir::new().expect("usage tracker directory");
        let usage = tool_loop_usage_context(workspace.path());
        let usage_snapshot = Arc::clone(&usage.turn_usage);
        let settlements = Arc::new(Mutex::new(Vec::new()));
        let accountant: Option<Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>> =
            goal_scoped.then(|| {
                Arc::new(CapturedToolLoopSettlement(Arc::clone(&settlements)))
                    as Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>
            });
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(accountant, async {
                crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
                    .scope(Some(usage), async {
                        run_usage_scripted_loop_with_events(
                            &reliable,
                            &registry,
                            &NoopObserver,
                            &zeroclaw_config::schema::PacingConfig::default(),
                            &mut history,
                            event_tx,
                        )
                        .await
                    })
                    .await
            })
            .await;
        let events = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| match event {
                TurnEvent::Usage {
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    cost_usd,
                    context_token_budget,
                    model_context_window,
                    provider_ref,
                    model,
                    accepted,
                    ..
                } => Some((
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    cost_usd,
                    context_token_budget,
                    model_context_window,
                    provider_ref,
                    model,
                    accepted,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            workspace.path().join("state/costs.jsonl").exists(),
            !goal_scoped,
            "only the ordinary run may use the ordinary ledger writer"
        );
        let usage = *usage_snapshot.lock();
        let settlements = settlements.lock().expect("settlement capture lock").clone();
        ToolLoopUsageRun {
            result,
            events,
            usage,
            settlements,
            tool_calls: calls.load(Ordering::SeqCst),
            history,
        }
    }

    fn assert_tool_loop_usage_parity(
        ordinary: &ToolLoopUsageRun,
        goal: &ToolLoopUsageRun,
        expected: &[(u64, u64, bool)],
        expected_operations: usize,
    ) {
        assert_eq!(goal.events, ordinary.events);
        assert_eq!(goal.events.len(), expected.len());
        assert_eq!(goal.usage.input_tokens, ordinary.usage.input_tokens);
        assert_eq!(goal.usage.output_tokens, ordinary.usage.output_tokens);
        assert_eq!(goal.usage.cost_usd, ordinary.usage.cost_usd);
        assert_eq!(
            goal.usage.last_input_tokens,
            ordinary.usage.last_input_tokens
        );
        assert_eq!(
            goal.usage.input_tokens,
            expected.iter().map(|e| e.0).sum::<u64>()
        );
        assert_eq!(
            goal.usage.output_tokens,
            expected.iter().map(|e| e.1).sum::<u64>()
        );
        assert_eq!(
            goal.usage.last_input_tokens,
            expected.iter().rev().find(|e| e.2).map_or(0, |e| e.0)
        );
        let expected_cost = expected
            .iter()
            .map(|e| (e.0 as f64 + 2.0 * e.1 as f64) / 1_000_000.0)
            .sum::<f64>();
        assert!((goal.usage.cost_usd - expected_cost).abs() < 1e-12);
        assert!(ordinary.settlements.is_empty());
        assert_eq!(goal.settlements.len(), expected_operations);
        assert!(goal.settlements.iter().all(|settlement| {
            settlement.accounting_state == zeroclaw_goal::task::GoalAccountingState::Complete
        }));
        let canonical_events: Vec<_> = goal
            .settlements
            .iter()
            .flat_map(|settlement| &settlement.events)
            .collect();
        assert_eq!(canonical_events.len(), expected.len());
        for ((event, canonical), &(input, output, accepted)) in
            goal.events.iter().zip(canonical_events).zip(expected)
        {
            assert_eq!(event.0, Some(input));
            assert_eq!(event.1, None);
            assert_eq!(event.2, Some(output));
            let expected_cost = (input as f64 + 2.0 * output as f64) / 1_000_000.0;
            assert!((event.3.expect("priced event") - expected_cost).abs() < 1e-12);
            assert_eq!(event.4, accepted.then_some(0));
            assert_eq!(event.5, None);
            assert_eq!(event.6, "scripted");
            assert_eq!(event.7, "scripted-model");
            assert_eq!(event.8, accepted);
            assert_eq!(canonical.provider_ref, event.6);
            assert_eq!(canonical.model, event.7);
            assert_eq!(canonical.usage.input_tokens, event.0);
            // Preserve absent cache reads while normalizing absent writes to zero.
            assert_eq!(canonical.usage.cached_input_tokens, event.1);
            assert_eq!(canonical.usage.output_tokens, event.2);
            assert_eq!(canonical.usage.cache_creation_input_tokens, Some(0));
            assert_eq!(
                canonical.pricing,
                zeroclaw_goal::accounting::GoalUsagePricing::RateSheet
            );
        }
    }

    fn tool_loop_usage_response(input: u64, output: u64) -> ChatResponse {
        ChatResponse {
            text: Some("done".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(input),
                output_tokens: Some(output),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
        }
    }

    #[tokio::test]
    async fn goal_scoped_tool_loop_success_projects_rejected_and_accepted_usage_like_ordinary() {
        let mut rejected = tool_loop_usage_response(160, 5);
        rejected.text = None;
        let mut tool_response = tool_loop_usage_response(80, 7);
        tool_response.text = None;
        tool_response.tool_calls = vec![tool_call(
            "goal-usage-call",
            "a",
            serde_json::json!({"n": 1}),
        )];
        // Script the final completion too: ScriptedProvider's implicit fallback
        // has no usage and would test incomplete accounting instead.
        let script = vec![rejected, tool_response, tool_loop_usage_response(40, 3)];
        let ordinary = run_tool_loop_usage_script(script.clone(), 1, false).await;
        let goal = run_tool_loop_usage_script(script, 1, true).await;

        assert_eq!(
            ordinary.result.as_ref().expect("ordinary completion"),
            "done"
        );
        assert_eq!(goal.result.as_ref().expect("Goal completion"), "done");
        assert_eq!(ordinary.tool_calls, 1);
        assert_eq!(goal.tool_calls, 1);
        assert_tool_loop_usage_parity(
            &ordinary,
            &goal,
            &[(160, 5, false), (80, 7, true), (40, 3, true)],
            2,
        );
        assert_eq!(goal.settlements[0].events.len(), 2);
        assert_eq!(goal.settlements[1].events.len(), 1);
    }

    #[tokio::test]
    async fn goal_scoped_tool_loop_provider_error_projects_billed_attempt_once() {
        // Reliable records this complete physical response before rejecting it
        // as semantic-empty. With no retries its error reaches the tool loop.
        let mut rejected = tool_loop_usage_response(160, 5);
        rejected.text = None;
        assert!(rejected.is_semantically_empty_terminal());
        let ordinary = run_tool_loop_usage_script(vec![rejected.clone()], 0, false).await;
        let goal = run_tool_loop_usage_script(vec![rejected], 0, true).await;

        for run in [&ordinary, &goal] {
            let error = run.result.as_ref().expect_err("semantic-empty exhaustion");
            assert!(error.chain().any(|cause| {
                cause.is::<zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion>()
            }));
            assert_eq!(run.tool_calls, 0);
        }
        assert_tool_loop_usage_parity(&ordinary, &goal, &[(160, 5, false)], 1);
        assert_eq!(goal.settlements[0].events.len(), 1);
    }

    #[tokio::test]
    async fn goal_scoped_tool_loop_parse_retry_projects_each_attempt_once() {
        let malformed = "<tool_call>{\"name\":\"a\",\"arguments\":{\"n\":1}</tool_call>";
        let (_, parsed_calls) = zeroclaw_tool_call_parser::parse_tool_calls(malformed);
        assert!(parsed_calls.is_empty());
        let known_tools = std::collections::HashSet::from(["a".to_string()]);
        assert!(
            super::protocol_detect::detect_tool_call_parse_issue_for_known_tools(
                malformed,
                &parsed_calls,
                &known_tools,
            )
            .is_some()
        );
        let mut rejected = tool_loop_usage_response(160, 5);
        rejected.text = Some(malformed.to_string());
        let script = vec![rejected, tool_loop_usage_response(80, 7)];
        let ordinary = run_tool_loop_usage_script(script.clone(), 0, false).await;
        let goal = run_tool_loop_usage_script(script, 0, true).await;

        for run in [&ordinary, &goal] {
            assert_eq!(
                run.result.as_ref().expect("completion after parse retry"),
                "done"
            );
            assert_eq!(run.tool_calls, 0);
            assert_eq!(
                run.history
                    .iter()
                    .filter(|message| message.content.starts_with("[Tool call parse error]"))
                    .count(),
                1,
                "the real tool-loop parser retry must run exactly once"
            );
        }
        assert_tool_loop_usage_parity(&ordinary, &goal, &[(160, 5, false), (80, 7, true)], 2);
        assert!(
            goal.settlements
                .iter()
                .all(|settlement| settlement.events.len() == 1)
        );
    }

    async fn running_tool_batch_goal() -> (Arc<SqliteTaskStore>, GoalExecutionScope) {
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let task = TaskRecord {
            id: "tool-batch-goal".into(),
            kind: TaskKind::Goal,
            agent: "fixture-agent".into(),
            status: TaskStatus::Running,
            owner_pid: std::process::id(),
            owner_boot_id: "fixture-boot".into(),
            heartbeat_at: None,
            depth: 0,
            parent_id: None,
            originator_route: None,
            originator_chain: Vec::new(),
            delivered: false,
            idem_key: None,
            principal_id: None,
            session_id: Some("rpc_tool-batch".into()),
            execution_epoch: 1,
            started_at: "2026-06-18T00:00:00Z".into(),
            finished_at: None,
        };
        let goal = GoalTaskRecord {
            task_id: task.id.clone(),
            objective: "run the prepared batch".into(),
            ..GoalTaskRecord::default()
        };
        assert_eq!(
            store
                .create_or_replace_session_goal(task, goal)
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let scope = GoalExecutionScope::new("tool-batch-goal", "rpc_tool-batch", 1).unwrap();
        (store, scope)
    }

    struct CancelAtToolBatchAdmission {
        store: Arc<SqliteTaskStore>,
        events: Arc<Mutex<Vec<String>>>,
        turn_id: &'static str,
        admissions: AtomicUsize,
        untyped_failure: bool,
    }

    #[async_trait::async_trait]
    impl GoalTaskRegistry for CancelAtToolBatchAdmission {
        async fn begin_operation_dispatch(
            &self,
            task_id: &str,
            session_id: &str,
            expected_epoch: i64,
            pending_call_id: &str,
        ) -> anyhow::Result<Option<zeroclaw_goal::task::GoalDispatchStart>> {
            self.store
                .begin_operation_dispatch(task_id, session_id, expected_epoch, pending_call_id)
                .await
        }

        async fn latest_active_goal_for_agent(
            &self,
            agent: &str,
        ) -> anyhow::Result<Option<TaskRecord>> {
            self.store.latest_active_goal_for_agent(agent).await
        }

        async fn latest_active_goal_for_context(
            &self,
            agent: &str,
            route: Option<&str>,
            principal: Option<&str>,
        ) -> anyhow::Result<Option<TaskRecord>> {
            self.store
                .latest_active_goal_for_context(agent, route, principal)
                .await
        }

        async fn latest_active_goal_id_for_context(
            &self,
            agent: &str,
            route: Option<&str>,
            principal: Option<&str>,
        ) -> anyhow::Result<Option<String>> {
            self.store
                .latest_active_goal_id_for_context(agent, route, principal)
                .await
        }

        async fn get_goal_task(&self, task_id: &str) -> anyhow::Result<Option<GoalTaskRecord>> {
            self.store.get_goal_task(task_id).await
        }

        async fn update_goal_limits(
            &self,
            task_id: &str,
            tokens: Option<u64>,
            cost: Option<f64>,
        ) -> anyhow::Result<()> {
            self.store.update_goal_limits(task_id, tokens, cost).await
        }

        async fn update_goal_pause(
            &self,
            task_id: &str,
            pause: Option<GoalPauseState>,
        ) -> anyhow::Result<()> {
            self.store.update_goal_pause(task_id, pause).await
        }

        async fn set_continuation_context(
            &self,
            task_id: &str,
            context: Option<TaskContinuationContext>,
        ) -> anyhow::Result<()> {
            self.store.set_continuation_context(task_id, context).await
        }

        async fn get_continuation_context(
            &self,
            task_id: &str,
        ) -> anyhow::Result<Option<TaskContinuationContext>> {
            self.store.get_continuation_context(task_id).await
        }

        async fn current_goal_for_session(
            &self,
            session_id: &str,
        ) -> anyhow::Result<Option<TaskRecord>> {
            self.store.current_goal_for_session(session_id).await
        }

        async fn terminal_reason_for_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
        ) -> anyhow::Result<Option<String>> {
            self.store
                .terminal_reason_for_session_goal(task_id, session_id)
                .await
        }

        async fn create_or_replace_session_goal(
            &self,
            task: TaskRecord,
            goal: GoalTaskRecord,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store.create_or_replace_session_goal(task, goal).await
        }

        async fn pause_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
            pause: GoalPauseState,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store
                .pause_session_goal(task_id, session_id, epoch, pause)
                .await
        }

        async fn resume_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
            owner_pid: u32,
            boot: &str,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store
                .resume_session_goal(task_id, session_id, epoch, owner_pid, boot)
                .await
        }

        async fn finish_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
            status: TaskStatus,
            error: Option<String>,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store
                .finish_session_goal(task_id, session_id, epoch, status, error)
                .await
        }

        async fn admit_pending_operation(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
            call_id: &str,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store
                .admit_pending_operation(task_id, session_id, epoch, call_id)
                .await
        }

        async fn settle_pending_operation(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
            call_id: &str,
            state: GoalAccountingState,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store
                .settle_pending_operation(task_id, session_id, epoch, call_id, state)
                .await
        }

        async fn update_session_goal_limits(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
            tokens: Option<u64>,
            cost: Option<f64>,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store
                .update_session_goal_limits(task_id, session_id, epoch, tokens, cost)
                .await
        }

        async fn delete_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store
                .delete_session_goal(task_id, session_id, epoch)
                .await
        }

        async fn admit_pending_tool_batch(
            &self,
            task_id: &str,
            session_id: &str,
            epoch: i64,
            batch_id: &str,
        ) -> anyhow::Result<GoalTransitionResult> {
            // This callback is reached only after prepare_tool_calls returns.
            // Both continued hook contexts are therefore execution's duty.
            assert_eq!(self.admissions.fetch_add(1, Ordering::SeqCst), 0);
            assert_eq!(
                *self.events.lock().unwrap(),
                vec![
                    format!("before:a:{}:0:0", self.turn_id),
                    format!("before:b:{}:0:1", self.turn_id),
                ]
            );
            if self.untyped_failure {
                anyhow::bail!("fixture untyped admission failure");
            }
            assert_eq!(
                self.store
                    .finish_session_goal(task_id, session_id, epoch, TaskStatus::Cancelled, None)
                    .await?,
                GoalTransitionResult::Applied
            );
            let result = self
                .store
                .admit_pending_tool_batch(task_id, session_id, epoch, batch_id)
                .await?;
            assert_eq!(result, GoalTransitionResult::Stale);
            Ok(result)
        }
    }

    #[tokio::test]
    async fn goal_tool_batch_admission_failure_abandons_prepared_calls() {
        let fixture = goal_tool_batch_fixture();
        let (store, scope) = running_tool_batch_goal().await;
        let registry = Arc::new(CancelAtToolBatchAdmission {
            store: Arc::clone(&store),
            events: Arc::clone(&fixture.events),
            turn_id: "turn-goal-fenced",
            admissions: AtomicUsize::new(0),
            untyped_failure: false,
        });
        let mut history = vec![ChatMessage::user("run the tools".to_string())];
        let error = zeroclaw_goal::tool_pairing::scope_goal_tool_pairing(
            registry.clone(),
            scope,
            run_scripted_loop(
                &fixture.provider,
                &fixture.registry,
                &NoopObserver,
                Some(&fixture.hooks),
                &zeroclaw_config::schema::PacingConfig::default(),
                "turn-goal-fenced",
                false,
                None,
                &mut history,
            ),
        )
        .await
        .expect_err("the cancelled Goal must lose admission");

        assert_eq!(
            error.to_string(),
            "Goal tool batch lost its execution fence"
        );
        assert_eq!(registry.admissions.load(Ordering::SeqCst), 1);
        let task = store
            .current_goal_for_session("rpc_tool-batch")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(task.status, TaskStatus::Cancelled);
        assert_eq!(task.execution_epoch, 2);
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 0);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 0);
        assert_eq!(
            *fixture.events.lock().unwrap(),
            vec![
                "before:a:turn-goal-fenced:0:0",
                "before:b:turn-goal-fenced:0:1",
                "abandoned:a:turn-goal-fenced:0:0",
                "abandoned:b:turn-goal-fenced:0:1",
            ]
        );
    }

    #[tokio::test]
    async fn goal_tool_batch_admission_closes_phase_only_for_typed_fence() {
        for untyped_failure in [false, true] {
            let fixture = goal_tool_batch_fixture();
            fixture.provider.responses.lock().unwrap()[0].usage =
                Some(zeroclaw_api::model_provider::TokenUsage {
                    input_tokens: Some(8),
                    output_tokens: Some(3),
                    ..Default::default()
                });
            let (store, scope) = running_tool_batch_goal().await;
            let registry = Arc::new(CancelAtToolBatchAdmission {
                store,
                events: Arc::clone(&fixture.events),
                turn_id: "turn-goal-phase-fence",
                admissions: AtomicUsize::new(0),
                untyped_failure,
            });
            let mut history = vec![ChatMessage::user("run the tools")];
            let error =
                scope_goal_phase_fixture(zeroclaw_goal::tool_pairing::scope_goal_tool_pairing(
                    registry,
                    scope,
                    run_scripted_loop(
                        &fixture.provider,
                        &fixture.registry,
                        &NoopObserver,
                        Some(&fixture.hooks),
                        &zeroclaw_config::schema::PacingConfig::default(),
                        "turn-goal-phase-fence",
                        false,
                        None,
                        &mut history,
                    ),
                ))
                .await
                .unwrap_err();
            if untyped_failure {
                assert!(error.is::<GoalToolPhaseIntegrityError>());
                assert!(format!("{error:#}").contains("fixture untyped admission failure"));
            } else {
                assert!(error.is::<zeroclaw_goal::accounting::GoalOperationFenced>());
                assert!(!error.is::<GoalToolPhaseIntegrityError>());
            }
            assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 0);
            assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn goal_tool_batch_admission_preserves_ordinary_lifecycle() {
        let fixture = goal_tool_batch_fixture();
        let mut history = vec![ChatMessage::user("run the tools".to_string())];
        let result = run_scripted_loop(
            &fixture.provider,
            &fixture.registry,
            &NoopObserver,
            Some(&fixture.hooks),
            &zeroclaw_config::schema::PacingConfig::default(),
            "turn-ordinary-batch",
            false,
            None,
            &mut history,
        )
        .await
        .unwrap();

        assert_eq!(result, "done");
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 1);
        assert_eq!(
            *fixture.events.lock().unwrap(),
            vec![
                "before:a:turn-ordinary-batch:0:0",
                "before:b:turn-ordinary-batch:0:1",
                "after:a:turn-ordinary-batch:0:0",
                "after:b:turn-ordinary-batch:0:1",
            ]
        );
    }

    #[tokio::test]
    async fn goal_delegate_pause_during_tool_response_rejects_duplicate_ids() {
        use crate::agent::goal_delegate;
        use zeroclaw_goal::tool_pairing::{admit_goal_tool_batch, scope_goal_tool_pairing};

        let (store, scope) = running_tool_batch_goal().await;
        let fixture = goal_tool_batch_fixture();
        fixture.provider.responses.lock().unwrap()[0].usage = phase_response(vec![]).usage;
        fixture.provider.responses.lock().unwrap()[0].tool_calls[1].id = "call-a".into();
        let mut history = vec![ChatMessage::user("run the tools")];
        scope_goal_tool_pairing(store.clone(), scope, async {
            let batch = admit_goal_tool_batch(1).await.unwrap().unwrap();
            assert_eq!(
                store
                    .pause_session_goal(
                        "tool-batch-goal",
                        "rpc_tool-batch",
                        1,
                        GoalPauseState {
                            reason: zeroclaw_goal::GoalPauseReason::OperatorPaused,
                            description: None,
                            blockers: Vec::new(),
                        },
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
            let (result, _) = goal_delegate::track(async {
                goal_delegate::begin();
                assert!(goal_delegate::stopping().await.unwrap());
                scope_goal_phase_fixture(run_scripted_loop(
                    &fixture.provider,
                    &fixture.registry,
                    &NoopObserver,
                    Some(&fixture.hooks),
                    &zeroclaw_config::schema::PacingConfig::default(),
                    "child",
                    false,
                    None,
                    &mut history,
                ))
                .await
            })
            .await;
            let error = result.unwrap_err();
            assert!(error.is::<GoalToolPhaseIntegrityError>(), "{error:#}");
            assert!(
                !zeroclaw_goal::accounting::GoalOperationFenced::defer_model_admission_error(
                    &error
                )
            );
            batch.settle().unwrap();
        })
        .await;
        assert!(fixture.events.lock().unwrap().is_empty());
        assert!(
            fixture
                .calls
                .iter()
                .all(|count| count.load(Ordering::SeqCst) == 0)
        );
    }

    #[tokio::test]
    async fn goal_delegate_pause_during_tool_pairs_it_and_abandons_only_the_tail() {
        use crate::agent::goal_delegate;
        use zeroclaw_goal::tool_pairing::{finalize_goal_tool_pairing, scope_goal_tool_pairing};

        let (store, scope) = running_tool_batch_goal().await;
        let fixture = tool_batch_with_pause(Some(store.clone()));
        fixture.provider.responses.lock().unwrap()[0].usage = phase_response(vec![]).usage;
        let mut history = vec![ChatMessage::user("run the tools")];
        scope_goal_tool_pairing(store, scope, async {
            let (result, progress) = goal_delegate::track(async {
                goal_delegate::begin();
                scope_goal_phase_fixture(run_scripted_loop(
                    &fixture.provider,
                    &fixture.registry,
                    &NoopObserver,
                    Some(&fixture.hooks),
                    &zeroclaw_config::schema::PacingConfig::default(),
                    "child",
                    false,
                    None,
                    &mut history,
                ))
                .await
            })
            .await;
            assert!(
                zeroclaw_goal::accounting::GoalOperationFenced::defer_model_admission_error(
                    &result.unwrap_err()
                )
            );
            assert!(progress.unwrap().report().contains("1 tool"));
            finalize_goal_tool_pairing().await.unwrap();
        })
        .await;
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 0);
        assert_eq!(
            *fixture.events.lock().unwrap(),
            [
                "before:a:child:0:0",
                "before:b:child:0:1",
                "after:a:child:0:0",
                "abandoned:b:child:0:1"
            ]
        );
        assert!(history.iter().any(|row| row.content.contains("counted")));
        assert!(
            history
                .iter()
                .any(|row| row.content.contains("interrupted"))
        );
    }

    #[tokio::test]
    async fn goal_tool_batch_admission_preserves_running_goal_lifecycle() {
        let fixture = goal_tool_batch_fixture();
        let (store, scope) = running_tool_batch_goal().await;
        let mut history = vec![ChatMessage::user("run the tools".to_string())];
        let result =
            zeroclaw_goal::tool_pairing::scope_goal_tool_pairing(store.clone(), scope, async {
                let result = run_scripted_loop(
                    &fixture.provider,
                    &fixture.registry,
                    &NoopObserver,
                    Some(&fixture.hooks),
                    &zeroclaw_config::schema::PacingConfig::default(),
                    "turn-running-batch",
                    false,
                    None,
                    &mut history,
                )
                .await?;
                zeroclaw_goal::tool_pairing::finalize_goal_tool_pairing().await?;
                anyhow::Ok(result)
            })
            .await
            .unwrap();

        assert_eq!(result, "done");
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 1);
        assert_eq!(
            *fixture.events.lock().unwrap(),
            vec![
                "before:a:turn-running-batch:0:0",
                "before:b:turn-running-batch:0:1",
                "after:a:turn-running-batch:0:0",
                "after:b:turn-running-batch:0:1",
            ]
        );
        let task = store
            .current_goal_for_session("rpc_tool-batch")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(task.status, TaskStatus::Running);
        assert_eq!(task.execution_epoch, 1);
        let goal = store
            .get_goal_task("tool-batch-goal")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(goal.pending_tool_batch_id, None);
        assert_eq!(goal.pending_tool_epoch, None);
    }

    #[derive(Default)]
    struct GateObserver(Mutex<Vec<crate::observability::ObserverEvent>>);

    impl crate::observability::Observer for GateObserver {
        fn record_event(&self, event: &crate::observability::ObserverEvent) {
            self.0.lock().unwrap().push(event.clone());
        }
        fn record_metric(&self, _: &zeroclaw_api::observability_traits::ObserverMetric) {}
        fn name(&self) -> &str {
            "goal-gate-test"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[derive(Default)]
    struct GateAccounting {
        sequence: Arc<Mutex<Vec<&'static str>>>,
        refusal: Option<bool>,
        fail_begin: bool,
        budget_begin: bool,
        fail_release: bool,
        cancel_on_begin: Option<CancellationToken>,
        releases: std::sync::atomic::AtomicUsize,
        settlements: Mutex<Vec<zeroclaw_goal::accounting::GoalOperationSettlement>>,
    }

    #[async_trait::async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for GateAccounting {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }
        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            self.sequence.lock().unwrap().push("admit");
            match self.refusal {
                Some(true) => Err(anyhow::Error::new(
                    zeroclaw_goal::accounting::GoalBudgetExhausted::default(),
                )),
                Some(false) => Err(anyhow::Error::new(
                    zeroclaw_goal::accounting::GoalAccountingFailure::incomplete(
                        zeroclaw_goal::GoalAccountingState::Missing,
                        false,
                    ),
                )),
                None => Ok(()),
            }
        }

        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            self.sequence.lock().unwrap().push("begin");
            if self.fail_begin {
                anyhow::bail!("fixture dispatch read failed");
            }
            if self.budget_begin {
                return Err(anyhow::Error::new(
                    zeroclaw_goal::accounting::GoalBudgetExhausted::default(),
                ));
            }
            if let Some(token) = &self.cancel_on_begin {
                token.cancel();
            }
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }

        async fn settle(
            &self,
            settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            self.settlements.lock().unwrap().push(settlement);
            Ok(())
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            self.releases
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_release {
                anyhow::bail!("fixture release failed");
            }
            Ok(())
        }

        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    struct GateProvider(Arc<Mutex<Vec<&'static str>>>);

    impl zeroclaw_api::attribution::Attributable for GateProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "goal-gate-provider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for GateProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture uses structured chat")
        }

        async fn chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.0.lock().unwrap().push("provider");
            Ok(ChatResponse {
                text: Some("done".into()),
                tool_calls: Vec::new(),
                usage: Some(zeroclaw_api::model_provider::TokenUsage {
                    input_tokens: Some(2),
                    output_tokens: Some(1),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: Some(0),
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    struct FallbackAccountingProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        first: bool,
        report_failed_usage: bool,
        retry_once: bool,
    }

    struct CountedGoalAccounting {
        inner: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
        admissions: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for CountedGoalAccounting {
        async fn admit(
            &self,
            request: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            self.admissions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.admit(request).await
        }

        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            self.inner.admission_guard()
        }

        fn mark_dispatch_entered(&self) {
            self.inner.mark_dispatch_entered();
        }

        fn set_abandonment_settlement(
            &self,
            source: zeroclaw_goal::accounting::GoalAbandonmentSettlement,
        ) {
            self.inner.set_abandonment_settlement(source);
        }

        async fn quiesce(&self) {
            self.inner.quiesce().await;
        }

        fn unsettled_failure(&self) -> Option<zeroclaw_goal::accounting::GoalAccountingFailure> {
            self.inner.unsettled_failure()
        }

        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            self.inner.begin_dispatch().await
        }

        async fn settle(
            &self,
            settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            self.inner.settle(settlement).await
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            self.inner.release_unstarted().await
        }

        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            self.inner.pricing_complete().await
        }
    }

    impl zeroclaw_api::attribution::Attributable for FallbackAccountingProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            if self.first {
                "first-leaf"
            } else {
                "second-leaf"
            }
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for FallbackAccountingProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture uses structured chat")
        }

        async fn chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            model: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let prior_calls = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let usage = |input, output| zeroclaw_api::model_provider::TokenUsage {
                input_tokens: Some(input),
                output_tokens: Some(output),
                cached_input_tokens: Some(0),
                cache_creation_input_tokens: Some(0),
                ..Default::default()
            };
            if self.first && self.retry_once && prior_calls == 0 {
                anyhow::bail!("HTTP 503 temporarily unavailable");
            }
            if self.first && !self.retry_once {
                return Err(anyhow::Error::new(
                    zeroclaw_api::model_provider::ModelRefusalError {
                        requested_model: model.into(),
                        category: None,
                        usage: self.report_failed_usage.then(|| Box::new(usage(10, 2))),
                        attempted_candidate: None,
                        attempted_candidate_index: None,
                    },
                ));
            }
            Ok(ChatResponse {
                text: Some("fallback answer".into()),
                tool_calls: Vec::new(),
                usage: Some(usage(15, 3)),
                reasoning_content: None,
            })
        }
    }

    async fn assert_fallback_usage_fences_next_goal_call(
        report_failed_usage: bool,
        retry_once: bool,
    ) {
        use zeroclaw_goal::accounting::{GoalOperationAccountingFactory, GoalOperationRequest};
        use zeroclaw_goal::{GoalAccountingState, GoalTaskRegistry};

        let (store, _, tracker, scope, directory) = crate::goal_accounting::tests::fixture().await;
        let rates = std::collections::HashMap::from([
            ("scripted-model.input".to_owned(), 1.0),
            ("scripted-model.output".to_owned(), 2.0),
        ]);
        let pricing = Arc::new(std::collections::HashMap::from([
            ("primary".to_owned(), rates.clone()),
            ("fallback".to_owned(), rates),
        ]));
        let pricer = Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
            Arc::clone(&pricing),
        ));
        let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
            store.clone(),
            Arc::clone(&tracker),
            "main",
            pricer,
        )
        .unwrap();
        let accountant = factory.for_scope(scope.clone());
        let admissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(CountedGoalAccounting {
                inner: Arc::clone(&accountant),
                admissions: Arc::clone(&admissions),
            });
        let first_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let second_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "reliable",
            vec![
                (
                    "primary".into(),
                    Box::new(FallbackAccountingProvider {
                        calls: Arc::clone(&first_calls),
                        first: true,
                        report_failed_usage,
                        retry_once,
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(FallbackAccountingProvider {
                        calls: Arc::clone(&second_calls),
                        first: false,
                        report_failed_usage,
                        retry_once,
                    }),
                ),
            ],
            u32::from(retry_once),
            1,
        );
        let context =
            crate::agent::cost::ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
        let observer = GateObserver::default();
        let registry = registry_with(Vec::new());
        let mut history = vec![ChatMessage::user("hi")];
        let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(observed_accountant),
                crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(context),
                    run_scripted_loop_with_events(
                        &provider,
                        &registry,
                        &observer,
                        None,
                        &zeroclaw_config::schema::PacingConfig::default(),
                        "fallback-accounting",
                        false,
                        None,
                        &mut history,
                        100_000,
                        None,
                        None,
                    ),
                ),
            )
            .await;
        let error = result.unwrap_err();
        let marker = error
            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
            .unwrap();
        assert_eq!(
            marker.accounting_state(),
            GoalAccountingState::OutcomeUnknown
        );
        assert!(!marker.has_pending_operation());
        assert_eq!(admissions.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            first_calls.load(std::sync::atomic::Ordering::SeqCst),
            if retry_once { 2 } else { 1 }
        );
        assert_eq!(
            second_calls.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(!retry_once)
        );
        let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        let error = accountant
            .admit(GoalOperationRequest::new("fallback", "scripted-model"))
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                .is_some()
        );
        assert_eq!(
            first_calls.load(std::sync::atomic::Ordering::SeqCst),
            if retry_once { 2 } else { 1 }
        );
        assert_eq!(
            second_calls.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(!retry_once)
        );
        let expected_total = if report_failed_usage { 30 } else { 18 };
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                .unwrap()
                .0,
            expected_total
        );
        let records = std::fs::read_to_string(directory.path().join("state/costs.jsonl"))
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<zeroclaw_config::cost::types::CostRecord>(line).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(records.len(), if report_failed_usage { 2 } else { 1 });
        assert!(
            records
                .iter()
                .all(|record| record.task_id.as_deref() == Some(scope.task_id()))
        );
        assert!(
            records
                .iter()
                .all(|record| record.usage.model == "scripted-model")
        );
        assert_eq!(
            records.last().unwrap().provider_ref.as_deref(),
            Some(if retry_once { "primary" } else { "fallback" })
        );
        if report_failed_usage {
            assert_eq!(records[0].provider_ref.as_deref(), Some("primary"));
        }
    }

    #[tokio::test]
    async fn fallback_after_unproven_refusal_usage_fences_the_next_goal_call() {
        // This fixture has no producer proof that the reported usage is complete.
        assert_fallback_usage_fences_next_goal_call(true, false).await;
    }

    #[tokio::test]
    async fn goal_responses_stream_fallback_preserves_terminal_usage() {
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_goal::accounting::{GoalOperationAccountingFactory, GoalOperationRequest};
        use zeroclaw_providers::openai::OpenAiResponsesModelProvider;

        let error = json!({"code": "server_is_overloaded", "message": "overloaded"});
        let first = format!("data: {}\n\n", json!({"type": "error", "error": error}));
        // Keep duplicate fields on the wire instead of collapsing them in json!().
        let failed = |fields: &str| {
            let response = format!(r#"{{"status":"failed","error":{error},{fields}}}"#);
            format!("data: {{\"type\":\"response.failed\",\"response\":{response}}}\n\n")
        };
        let zero = r#""usage":{"input_tokens":0,"output_tokens":0}"#;
        let billed = r#""usage":{"input_tokens":8,"output_tokens":3}"#;
        let bill = failed(billed);
        let duplicate_input =
            failed(r#""usage":{"input_tokens":8,"input_tokens":0,"output_tokens":0}"#);
        let duplicate_usage = failed(&format!("{billed},{zero}"));
        let created = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_a\"}}\n\n";
        let progress = |id: &str| {
            let event = json!({"type": "response.in_progress", "response": {"id": id}});
            format!("data: {event}\n\n")
        };
        let identified = failed(&format!(r#""id":"resp_a",{zero}"#));
        let masked = r#"data: {"type":"response.created","response":{"id":"resp_b"},"type":null}"#;
        let contradictory = r#"data: {"type":"response.in_progress","response":{"id":"resp_a","status":"completed","usage":{"input_tokens":8,"output_tokens":3}}}"#;
        for (case, wire, primary_tokens) in [
            ("zero", format!("{first}{}", failed(zero)), Some(0)),
            ("billed", format!("{first}{bill}"), Some(11)),
            (
                "late bill",
                format!("{first}{}{bill}", progress("resp_a")),
                Some(11),
            ),
            (
                "late zero",
                format!("{created}{first}{}{identified}", progress("resp_a")),
                Some(0),
            ),
            (
                "masked conflicting identity before error",
                format!(
                    "{created}{masked}\n\n{first}{}{identified}",
                    progress("resp_a")
                ),
                None,
            ),
            (
                "contradictory completion after error",
                format!("{first}{contradictory}\n\n{identified}"),
                None,
            ),
            (
                "non-object response",
                format!(
                    "{created}{first}data: {{\"type\":\"response.in_progress\",\"response\":[{{\"id\":\"resp_b\"}}]}}\n\n{identified}"
                ),
                None,
            ),
            (
                "ambiguous error record",
                format!(
                    "{}\ndata: [DONE]\n\n{}{identified}",
                    first.trim_end(),
                    progress("resp_a")
                ),
                None,
            ),
            (
                "malformed before error",
                format!("data: {{\n\n{first}{}{identified}", progress("resp_a")),
                None,
            ),
            (
                "valid multiline error",
                format!(
                    "data: {{\"type\":\"error\",\ndata: \"error\":{error}}}\n\n{}{identified}",
                    progress("resp_a")
                ),
                Some(0),
            ),
            (
                "late conflict",
                format!("{created}{first}{}{identified}", progress("resp_b")),
                None,
            ),
            (
                "unknown",
                format!("{first}{}", failed(r#""usage":null"#)),
                None,
            ),
            ("BOM on failure", format!("\u{feff}{bill}"), Some(11)),
            ("BOM on error", format!("\u{feff}{first}{bill}"), Some(11)),
            (
                "duplicate input after error",
                format!("{first}{duplicate_input}"),
                None,
            ),
            ("duplicate input", duplicate_input, None),
            (
                "duplicate usage after error",
                format!("{first}{duplicate_usage}"),
                None,
            ),
            ("duplicate usage", duplicate_usage, None),
            (
                "consistent response IDs",
                format!("{created}{}{first}{identified}", progress("resp_a")),
                Some(0),
            ),
            (
                "conflicting response IDs",
                format!("{created}{}{first}{identified}", progress("resp_b")),
                None,
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(wire, "text/event-stream"))
                .expect(1)
                .mount(&server)
                .await;
            let primary = OpenAiResponsesModelProvider::builder("primary")
                .api_url(&server.uri())
                .credential(Some("fixture-key"))
                .build();
            let calls = Arc::new(AtomicUsize::new(0));
            let fallback = FallbackAccountingProvider {
                calls: Arc::clone(&calls),
                first: false,
                report_failed_usage: false,
                retry_once: false,
            };
            let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
                "reliable",
                vec![
                    ("primary".into(), Box::new(primary)),
                    ("fallback".into(), Box::new(fallback)),
                ],
                0,
                1,
            );
            let (store, factory, tracker, scope, directory) =
                crate::goal_accounting::tests::fixture().await;
            let accountant = factory.for_scope(scope.clone());
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(64);
            let mut history = vec![ChatMessage::user("hi")];
            let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(Arc::clone(&accountant)),
                    run_scripted_loop_with_events(
                        &provider,
                        &registry_with(Vec::new()),
                        &GateObserver::default(),
                        None,
                        &zeroclaw_config::schema::PacingConfig::default(),
                        "responses-fallback",
                        false,
                        None,
                        &mut history,
                        100_000,
                        None,
                        Some(event_tx),
                    ),
                )
                .await;
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert!(goal.pending_call_id.is_none());
            let next = GoalOperationRequest::new("fallback", "scripted-model");
            if primary_tokens.is_some() {
                assert_eq!(
                    goal.accounting_state,
                    GoalAccountingState::Complete,
                    "{case}"
                );
                assert_eq!(result.unwrap(), "fallback answer", "{case}");
                accountant.admit(next).await.unwrap();
                accountant.release_unstarted().await.unwrap();
            } else {
                assert!(result.is_err(), "{case}");
                assert_eq!(
                    goal.accounting_state,
                    GoalAccountingState::OutcomeUnknown,
                    "{case}"
                );
                assert!(accountant.admit(next).await.is_err(), "{case}");
            }
            let ledger =
                std::fs::read_to_string(directory.path().join("state/costs.jsonl")).unwrap();
            let charges = ledger
                .lines()
                .map(|line| {
                    let record: zeroclaw_config::cost::types::CostRecord =
                        serde_json::from_str(line).unwrap();
                    assert_eq!(record.task_id.as_deref(), Some(scope.task_id()));
                    (record.provider_ref.unwrap(), record.usage.total_tokens)
                })
                .collect::<Vec<_>>();
            let mut expected = Vec::new();
            if let Some(tokens) = primary_tokens.filter(|&tokens| tokens > 0) {
                expected.push(("primary".to_owned(), tokens));
            }
            expected.push(("fallback".to_owned(), 18));
            assert_eq!(charges, expected, "{case}");
            assert_eq!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                    .unwrap()
                    .0,
                18 + primary_tokens.unwrap_or(0)
            );
        }
    }

    #[tokio::test]
    async fn goal_anthropic_complete_nonstreaming_refusal_settles_before_fallback_or_failure() {
        if super::run_anthropic_test_in_fresh_process(
            "agent::turn::tool_lifecycle_abandonment_tests::goal_anthropic_complete_nonstreaming_refusal_settles_before_fallback_or_failure",
            "ZEROCLAW_GOAL_ANTHROPIC_REFUSAL_TEST_CHILD",
        ) {
            return;
        }

        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_goal::accounting::{GoalOperationAccountingFactory, GoalOperationRequest};
        use zeroclaw_goal::{GoalAccountingState, GoalTaskRegistry};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        for with_fallback in [true, false] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content": [{"type": "text", "text": "declined"}],
                    "stop_reason": "refusal",
                    "usage": {"input_tokens": 10, "output_tokens": 2}
                })))
                .expect(1)
                .mount(&server)
                .await;
            let primary = AnthropicModelProvider::builder("test")
                .credential(Some("test-key"))
                .base_url(&server.uri())
                .build();
            let fallback_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut candidates: Vec<(String, Box<dyn ModelProvider>)> =
                vec![("primary".into(), Box::new(primary))];
            if with_fallback {
                candidates.push((
                    "fallback".into(),
                    Box::new(FallbackAccountingProvider {
                        calls: Arc::clone(&fallback_calls),
                        first: false,
                        report_failed_usage: false,
                        retry_once: false,
                    }),
                ));
            }
            let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
                "reliable", candidates, 0, 1,
            );
            let (store, _, tracker, scope, directory) =
                crate::goal_accounting::tests::fixture().await;
            let rates = std::collections::HashMap::from([
                ("scripted-model.input".to_owned(), 1.0),
                ("scripted-model.output".to_owned(), 2.0),
            ]);
            let pricing = Arc::new(std::collections::HashMap::from([
                ("primary".to_owned(), rates.clone()),
                ("fallback".to_owned(), rates),
            ]));
            let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
                store.clone(),
                Arc::clone(&tracker),
                "main",
                Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
                    Arc::clone(&pricing),
                )),
            )
            .unwrap();
            let accountant = factory.for_scope(scope.clone());
            let context =
                crate::agent::cost::ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
            let observer = GateObserver::default();
            let registry = registry_with(Vec::new());
            let mut history = vec![ChatMessage::user("hi")];
            let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(Arc::clone(&accountant)),
                    crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                        Some(context),
                        run_scripted_loop_with_events(
                            &provider,
                            &registry,
                            &observer,
                            None,
                            &zeroclaw_config::schema::PacingConfig::default(),
                            "fallback-accounting",
                            false,
                            None,
                            &mut history,
                            100_000,
                            None,
                            None,
                        ),
                    ),
                )
                .await;
            if with_fallback {
                assert_eq!(result.unwrap(), "fallback answer");
            } else {
                assert!(result.is_err(), "a terminal refusal must remain an error");
            }
            let requests = server.received_requests().await.unwrap();
            let request: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_ne!(request.get("stream"), Some(&serde_json::json!(true)));
            assert_eq!(
                fallback_calls.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(with_fallback)
            );
            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
            assert!(goal.pending_call_id.is_none());
            let ledger =
                std::fs::read_to_string(directory.path().join("state/costs.jsonl")).unwrap();
            let records: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records.len(), if with_fallback { 2 } else { 1 });
            assert_eq!(records[0].usage.total_tokens, 12);
            assert!(
                records
                    .iter()
                    .all(|record| record.task_id.as_deref() == Some(scope.task_id()))
            );
            if with_fallback {
                assert_eq!(records[1].usage.total_tokens, 18);
                accountant
                    .admit(GoalOperationRequest::new("fallback", "scripted-model"))
                    .await
                    .unwrap();
                accountant.release_unstarted().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn goal_anthropic_fallback_with_missing_uncached_input_fences_successor() {
        if super::run_anthropic_test_in_fresh_process(
            "agent::turn::tool_lifecycle_abandonment_tests::goal_anthropic_fallback_with_missing_uncached_input_fences_successor",
            "ZEROCLAW_GOAL_ANTHROPIC_MISSING_INPUT_TEST_CHILD",
        ) {
            return;
        }
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_goal::accounting::{GoalOperationAccountingFactory, GoalOperationRequest};
        use zeroclaw_goal::{GoalAccountingState, GoalTaskRegistry};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        for fallback in [true, false] {
            let server = MockServer::start().await;
            let body = if fallback {
                serde_json::json!({
                    "model": "model-b", "stop_reason": "end_turn",
                    "content": [
                        {"type": "fallback", "from": {"model": "scripted-model"},
                         "to": {"model": "model-b"}, "trigger": {"type":"refusal", "category":"cyber"}},
                        {"type": "text", "text": "done"}
                    ],
                    "usage": {"input_tokens": 50, "output_tokens": 5, "iterations": [
                        {"type": "message", "model": "scripted-model",
                         "cache_read_input_tokens": 4, "output_tokens": 2},
                        {"type": "fallback_message", "model": "model-b", "input_tokens": 50, "output_tokens": 5}
                    ]}
                })
            } else {
                serde_json::json!({
                    "model": "scripted-model", "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "done"}],
                    "usage": {"cache_read_input_tokens": 4, "output_tokens": 2}
                })
            };
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let provider = AnthropicModelProvider::builder("scripted")
                .credential(Some("test-key"))
                .base_url(&server.uri())
                .server_fallback_models(vec!["model-b".into()])
                .build();
            let (store, _, tracker, scope, directory) =
                crate::goal_accounting::tests::fixture().await;
            let rates = std::collections::HashMap::from([
                ("scripted-model.input".to_owned(), 1.0),
                ("scripted-model.output".to_owned(), 2.0),
                ("model-b.input".to_owned(), 1.0),
                ("model-b.output".to_owned(), 2.0),
            ]);
            let pricing = Arc::new(std::collections::HashMap::from([(
                "scripted".to_owned(),
                rates,
            )]));
            let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
                store.clone(),
                Arc::clone(&tracker),
                "main",
                Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
                    Arc::clone(&pricing),
                )),
            )
            .unwrap();
            let accountant = factory.for_scope(scope.clone());
            let context =
                crate::agent::cost::ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
            let observer = GateObserver::default();
            let registry = registry_with(Vec::new());
            let mut history = vec![ChatMessage::user("hi")];
            let _result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(Arc::clone(&accountant)),
                    crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                        Some(context),
                        run_scripted_loop_with_events(
                            &provider,
                            &registry,
                            &observer,
                            None,
                            &zeroclaw_config::schema::PacingConfig::default(),
                            "fallback-missing-input",
                            false,
                            None,
                            &mut history,
                            100_000,
                            None,
                            None,
                        ),
                    ),
                )
                .await;
            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
            assert!(goal.pending_call_id.is_none());
            assert!(
                accountant
                    .admit(GoalOperationRequest::new("scripted", "scripted-model"))
                    .await
                    .is_err()
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
            let rows = std::fs::read_to_string(directory.path().join("state/costs.jsonl")).unwrap();
            let records: Vec<zeroclaw_config::cost::types::CostRecord> = rows
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records.len(), if fallback { 2 } else { 1 });
            assert_eq!(
                records
                    .iter()
                    .map(|record| record.usage.total_tokens)
                    .sum::<u64>(),
                if fallback { 61 } else { 6 }
            );
        }
    }

    #[tokio::test]
    async fn fallback_without_failed_usage_fences_the_next_goal_call() {
        assert_fallback_usage_fences_next_goal_call(false, false).await;
    }

    #[tokio::test]
    async fn retry_without_failed_usage_fences_the_next_goal_call() {
        assert_fallback_usage_fences_next_goal_call(false, true).await;
    }

    struct GateHook {
        sequence: Arc<Mutex<Vec<&'static str>>>,
        cancel: Option<CancellationToken>,
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookHandler for GateHook {
        fn name(&self) -> &str {
            "goal-gate-test"
        }
        async fn on_llm_input(&self, _: &[ChatMessage], _: &str) {
            self.sequence.lock().unwrap().push("hook");
            if let Some(token) = &self.cancel {
                token.cancel();
            }
        }
    }

    async fn run_goal_gate_fixture(
        accounting: Option<Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>>,
        sequence: Arc<Mutex<Vec<&'static str>>>,
        token: Option<CancellationToken>,
        cancel_in_hook: bool,
        observer: &GateObserver,
    ) -> (anyhow::Result<String>, Vec<TurnEvent>) {
        let provider = GateProvider(Arc::clone(&sequence));
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(GateHook {
            sequence,
            cancel: if cancel_in_hook { token.clone() } else { None },
        }));
        let registry = registry_with(Vec::new());
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                accounting,
                run_scripted_loop_with_events(
                    &provider,
                    &registry,
                    observer,
                    Some(&hooks),
                    &pacing,
                    "goal-gate-test",
                    false,
                    token,
                    &mut history,
                    100_000,
                    None,
                    Some(tx),
                ),
            )
            .await;
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (result, events)
    }

    #[tokio::test]
    async fn oversized_goal_prompt_is_a_local_stop_without_provider_dispatch() {
        let sequence = Arc::new(Mutex::new(Vec::new()));
        let provider = GateProvider(Arc::clone(&sequence));
        let registry = registry_with(Vec::new());
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        for goal in [false, true] {
            let mut history = vec![ChatMessage::user("fixture overflow ".repeat(250_000))];
            let turn = run_scripted_loop_with_events(
                &provider,
                &registry,
                &NoopObserver,
                None,
                &pacing,
                "context-overflow-fixture",
                false,
                None,
                &mut history,
                1024,
                None,
                None,
            );
            let error = if goal {
                scope_goal_phase_fixture(turn).await.unwrap_err()
            } else {
                turn.await.unwrap_err()
            };
            assert!(context_window_exceeded_from_error(&error).is_some());
            assert_eq!(
                error
                    .downcast_ref::<zeroclaw_goal::control::GoalLocalStop>()
                    .map(|stop| stop.kind),
                goal.then_some(zeroclaw_goal::control::GoalLocalStopKind::ContextWindow)
            );
            assert!(sequence.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn goal_turn_refusal_precedes_all_request_announcement() {
        for budget in [true, false] {
            let accounting = Arc::new(GateAccounting {
                refusal: Some(budget),
                ..Default::default()
            });
            let observer = GateObserver::default();
            let (result, events) = scope_goal_foreground_fixture(run_goal_gate_fixture(
                Some(accounting.clone()),
                Arc::clone(&accounting.sequence),
                None,
                false,
                &observer,
            ))
            .await;
            let error = result.unwrap_err();
            if budget {
                assert!(
                    error
                        .downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                        .is_some_and(|refusal| refusal.clean_tool_phase())
                );
            } else {
                assert!(
                    error
                        .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                        .is_some()
                );
            }
            assert_eq!(*accounting.sequence.lock().unwrap(), ["admit"]);
            assert_eq!(
                accounting
                    .releases
                    .load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            assert!(accounting.settlements.lock().unwrap().is_empty());
            assert!(!observer.0.lock().unwrap().iter().any(|event| matches!(
                event,
                crate::observability::ObserverEvent::LlmRequest { .. }
                    | crate::observability::ObserverEvent::LlmResponse { .. }
            )));
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, TurnEvent::Usage { .. }))
            );
        }
    }

    #[tokio::test]
    async fn ordinary_budget_refusal_precedes_goal_admission_and_announcement() {
        let directory = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    daily_limit_usd: -1.0,
                    ..Default::default()
                },
                directory.path(),
            )
            .unwrap(),
        );
        let context = crate::agent::cost::ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(std::collections::HashMap::new()),
        );
        let accounting = Arc::new(GateAccounting::default());
        let observer = GateObserver::default();
        let (result, events) = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(context),
                scope_goal_foreground_fixture(run_goal_gate_fixture(
                    Some(accounting.clone()),
                    Arc::clone(&accounting.sequence),
                    None,
                    false,
                    &observer,
                )),
            )
            .await;
        let error = result.unwrap_err();
        assert_eq!(
            zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
            zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
        );
        assert!(
            error
                .downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                .unwrap()
                .clean_tool_phase()
        );
        assert!(accounting.sequence.lock().unwrap().is_empty());
        assert!(accounting.settlements.lock().unwrap().is_empty());
        assert!(!observer.0.lock().unwrap().iter().any(|event| matches!(
            event,
            crate::observability::ObserverEvent::LlmRequest { .. }
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, TurnEvent::Usage { .. }))
        );
        assert_eq!(
            tracker
                .get_summary_in_bounds(None, None)
                .unwrap()
                .request_count,
            0
        );
    }

    #[tokio::test]
    async fn warn_mode_leaves_goal_budget_authoritative_in_turn_loop() {
        use zeroclaw_goal::accounting::{GoalBudgetExhausted, GoalOrdinarySpendRefusal};

        for goal_budget_exhausted in [false, true] {
            let directory = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig {
                        enabled: true,
                        daily_limit_usd: -1.0,
                        ..Default::default()
                    },
                    directory.path(),
                )
                .unwrap(),
            );
            let mut config = tracker.config();
            config.enforcement.mode = "warn".into();
            tracker.update_config(config);
            let context = crate::agent::cost::ToolLoopCostTrackingContext::new(
                Arc::clone(&tracker),
                Arc::new(std::collections::HashMap::new()),
            );
            let accounting = Arc::new(GateAccounting {
                refusal: goal_budget_exhausted.then_some(true),
                ..Default::default()
            });
            let observer = GateObserver::default();
            let (result, _) = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(
                    Some(context),
                    scope_goal_foreground_fixture(run_goal_gate_fixture(
                        Some(accounting.clone()),
                        Arc::clone(&accounting.sequence),
                        None,
                        false,
                        &observer,
                    )),
                )
                .await;
            let sequence = accounting.sequence.lock().unwrap();
            let settlements = accounting.settlements.lock().unwrap();
            if goal_budget_exhausted {
                let error = result.expect_err("the Goal's own budget must still refuse");
                assert_eq!(
                    zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                    zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
                );
                assert!(
                    error
                        .downcast_ref::<GoalOrdinarySpendRefusal>()
                        .is_some_and(|refusal| refusal.clean_tool_phase())
                );
                assert!(error.chain().any(|cause| cause.is::<GoalBudgetExhausted>()));
                assert_eq!(*sequence, ["admit"]);
                assert!(settlements.is_empty());
                assert!(!observer.0.lock().unwrap().iter().any(|event| matches!(
                    event,
                    crate::observability::ObserverEvent::LlmRequest { .. }
                )));
            } else {
                assert!(result.is_ok(), "{result:?}");
                assert_eq!(*sequence, ["admit", "hook", "begin", "provider"]);
                assert_eq!(settlements.len(), 1);
                assert_eq!(
                    settlements[0].accounting_state,
                    zeroclaw_goal::GoalAccountingState::Complete
                );
            }
            assert_eq!(
                tracker
                    .get_summary_in_bounds(None, None)
                    .unwrap()
                    .request_count,
                0,
                "Goal accounting must be the only writer"
            );
        }
    }

    #[tokio::test]
    async fn goal_own_budget_refusal_marks_prior_tool_phase_unclean() {
        let provider = GateProvider(Arc::new(Mutex::new(Vec::new())));
        let tools = registry_with(Vec::new());
        let observer = GateObserver::default();
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let started = std::sync::atomic::AtomicBool::new(true);
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(GateAccounting {
                refusal: Some(true),
                ..Default::default()
            });
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_scripted_loop_with_events_and_delta(
                    &provider,
                    &tools,
                    &observer,
                    None,
                    &pacing,
                    "own-budget-reentry",
                    false,
                    None,
                    &mut history,
                    100_000,
                    None,
                    None,
                    None,
                    Some(FixtureLoopTracking::Agent(&started)),
                ),
            )
            .await
            .unwrap_err();
        assert!(
            !error
                .downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                .expect("own-budget refusal must retain tool-phase evidence")
                .clean_tool_phase()
        );
    }

    #[tokio::test]
    async fn goal_budget_refusal_remembers_tools_across_loop_reentry() {
        for (channel, tool_name) in [
            (false, "echo"),
            (true, "echo"),
            (false, "not-a-registered-tool"),
            (true, "not-a-registered-tool"),
        ] {
            let provider = ScriptedProvider {
                responses: Mutex::new(vec![
                    ChatResponse {
                        text: None,
                        tool_calls: vec![tool_call("call-1", tool_name, serde_json::json!({}))],
                        usage: Some(zeroclaw_api::model_provider::TokenUsage {
                            input_tokens: Some(2),
                            output_tokens: Some(1),
                            ..Default::default()
                        }),
                        reasoning_content: None,
                    },
                    ChatResponse {
                        usage: Some(zeroclaw_api::model_provider::TokenUsage {
                            input_tokens: Some(2),
                            output_tokens: Some(1),
                            ..Default::default()
                        }),
                        ..text_response()
                    },
                ]),
                calls: Mutex::new(0),
            };
            let tools = registry_with(vec![Box::new(EchoTool {
                name: "echo".into(),
            })]);
            let observer = GateObserver::default();
            let pacing = zeroclaw_config::schema::PacingConfig::default();
            let mut history = vec![ChatMessage::user("hi")];
            let agent_state = std::sync::atomic::AtomicBool::new(false);
            let channel_state = ToolLoopRecovery::default();
            let tracking = || {
                if channel {
                    FixtureLoopTracking::Channel(&channel_state)
                } else {
                    FixtureLoopTracking::Agent(&agent_state)
                }
            };
            let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                Arc::new(GateAccounting::default());
            zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(accounting.clone()),
                    run_scripted_loop_with_events_and_delta(
                        &provider,
                        &tools,
                        &observer,
                        None,
                        &pacing,
                        "reentry",
                        false,
                        None,
                        &mut history,
                        100_000,
                        None,
                        None,
                        None,
                        Some(tracking()),
                    ),
                )
                .await
                .unwrap();
            let calls_before = *provider.calls.lock().unwrap();
            let directory = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig {
                        enabled: true,
                        daily_limit_usd: -1.0,
                        ..Default::default()
                    },
                    directory.path(),
                )
                .unwrap(),
            );
            let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(std::collections::HashMap::new()),
            );
            let error = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(
                    Some(cost),
                    zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING.scope(
                        Some(accounting),
                        run_scripted_loop_with_events_and_delta(
                            &provider,
                            &tools,
                            &observer,
                            None,
                            &pacing,
                            "reentry",
                            false,
                            None,
                            &mut history,
                            100_000,
                            None,
                            None,
                            None,
                            Some(tracking()),
                        ),
                    ),
                )
                .await
                .unwrap_err();
            let marker = error
                .downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                .unwrap();
            assert!(
                !marker.clean_tool_phase(),
                "channel={channel}, tool={tool_name}"
            );
            assert_eq!(*provider.calls.lock().unwrap(), calls_before);
        }
    }

    struct ReentryBudgetTool {
        tracker: Arc<crate::cost::CostTracker>,
        switch_model: bool,
        steering: tokio::sync::mpsc::Sender<crate::agent::SteeringInput>,
        executions: Arc<std::sync::atomic::AtomicUsize>,
    }

    zeroclaw_api::mock_tool_attribution!(ReentryBudgetTool);

    #[async_trait::async_trait]
    impl crate::tools::Tool for ReentryBudgetTool {
        fn name(&self) -> &str {
            "reentry_budget"
        }
        fn description(&self) -> &str {
            "Changes a fixture budget after a tool call"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut config = self.tracker.config();
            config.daily_limit_usd = -1.0;
            self.tracker.update_config(config);
            if self.switch_model {
                let switch = current_model_switch_state()?;
                *switch.lock().unwrap() = Some(("ollama".into(), "llama3".into()));
            } else {
                self.steering.send("continue".into()).await?;
            }
            Ok(crate::tools::ToolResult {
                success: true,
                output: "done".into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn goal_budget_refusal_after_agent_steering_or_switch_retains_tool_history() {
        use zeroclaw_api::model_provider::ConversationMessage;
        use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalOperationAccounting};

        for switch_model in [false, true] {
            let directory = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig {
                        enabled: true,
                        daily_limit_usd: 100.0,
                        ..Default::default()
                    },
                    directory.path(),
                )
                .unwrap(),
            );
            let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(
                Arc::clone(&tracker),
                Arc::new(std::collections::HashMap::new()),
            );
            let provider = Arc::new(ScriptedProvider {
                responses: Mutex::new(vec![ChatResponse {
                    text: None,
                    tool_calls: vec![tool_call("call-1", "reentry_budget", serde_json::json!({}))],
                    usage: Some(zeroclaw_api::model_provider::TokenUsage {
                        input_tokens: Some(2),
                        output_tokens: Some(1),
                        ..Default::default()
                    }),
                    reasoning_content: None,
                }]),
                calls: Mutex::new(0),
            });
            let (steering_tx, mut steering_rx) = tokio::sync::mpsc::channel(4);
            let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tools = registry_with(vec![Box::new(ReentryBudgetTool {
                tracker,
                switch_model,
                steering: steering_tx,
                executions: Arc::clone(&executions),
            })]);
            let memory_cfg = zeroclaw_config::schema::MemoryConfig {
                backend: "none".into(),
                ..Default::default()
            };
            let memory = Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, directory.path(), None).unwrap(),
            );
            let switch_config = crate::agent::agent::ProviderSwitchConfig {
                config: Some(Arc::new(zeroclaw_config::schema::Config::default())),
                live_config: None,
                live: None,
            };
            let mut agent = crate::agent::Agent::builder()
                .model_provider(Box::new(Arc::clone(&provider)))
                .tools(tools)
                .memory(memory)
                .observer(Arc::new(GateObserver::default()))
                .tool_dispatcher(Box::new(crate::agent::dispatcher::NativeToolDispatcher))
                .workspace_dir(directory.path().to_path_buf())
                .model_provider_name("openai".into())
                .model_name("gpt-4o-mini".into())
                .provider_switch_config(switch_config)
                .build()
                .unwrap();
            let accounting: Arc<dyn GoalOperationAccounting> = Arc::new(GateAccounting::default());
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(128);
            let result = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(
                    Some(cost),
                    GOAL_OPERATION_ACCOUNTING.scope(
                        Some(accounting),
                        agent.turn_streamed_with_steering_state(
                            "work",
                            event_tx,
                            None,
                            Some(&mut steering_rx),
                        ),
                    ),
                )
                .await
                .expect_err("the second provider call must be refused");
            let marker = result
                .error
                .downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                .unwrap();
            assert!(!marker.clean_tool_phase(), "switch_model={switch_model}");
            assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(*provider.calls.lock().unwrap(), 1);
            assert!(
                result.new_messages.iter().any(|message| matches!(
                    message,
                    ConversationMessage::AssistantToolCalls { .. }
                ))
            );
            assert!(
                result
                    .new_messages
                    .iter()
                    .any(|message| matches!(message, ConversationMessage::ToolResults(_)))
            );
        }
    }

    #[tokio::test]
    async fn goal_turn_admitted_request_announces_before_dispatch() {
        let accounting = Arc::new(GateAccounting::default());
        let observer = GateObserver::default();
        let (result, _) = run_goal_gate_fixture(
            Some(accounting.clone()),
            Arc::clone(&accounting.sequence),
            None,
            false,
            &observer,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            *accounting.sequence.lock().unwrap(),
            ["admit", "hook", "begin", "provider"]
        );
        let events = observer.0.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    crate::observability::ObserverEvent::LlmRequest { .. }
                ))
                .count(),
            1
        );
        let settlements = accounting.settlements.lock().unwrap();
        assert_eq!(settlements.len(), 1);
        assert_eq!(
            settlements[0].accounting_state,
            zeroclaw_goal::GoalAccountingState::Complete
        );
    }

    #[tokio::test]
    async fn goal_budget_dispatch_refusal_is_marked_and_released_once() {
        use std::sync::atomic::Ordering;

        let accounting = Arc::new(GateAccounting {
            budget_begin: true,
            ..Default::default()
        });
        let observer = GateObserver::default();
        let (result, _) = scope_goal_foreground_fixture(run_goal_gate_fixture(
            Some(accounting.clone()),
            Arc::clone(&accounting.sequence),
            None,
            false,
            &observer,
        ))
        .await;
        let error = result.unwrap_err();
        assert!(!accounting.sequence.lock().unwrap().contains(&"provider"));
        assert_eq!(accounting.releases.load(Ordering::SeqCst), 1);
        assert!(
            error
                .downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                .is_some_and(|marker| marker.clean_tool_phase())
        );
    }

    #[tokio::test]
    async fn goal_budget_dispatch_refusal_preserves_release_failure() {
        use std::sync::atomic::Ordering;

        let accounting = Arc::new(GateAccounting {
            budget_begin: true,
            fail_release: true,
            ..Default::default()
        });
        let observer = GateObserver::default();
        let (result, _) = run_goal_gate_fixture(
            Some(accounting.clone()),
            Arc::clone(&accounting.sequence),
            None,
            false,
            &observer,
        )
        .await;
        let error = result.unwrap_err();
        assert!(!accounting.sequence.lock().unwrap().contains(&"provider"));
        assert_eq!(accounting.releases.load(Ordering::SeqCst), 1);
        assert_eq!(
            format!("{error:#}")
                .matches("fixture release failed")
                .count(),
            1
        );
        assert!(
            error
                .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                .is_some(),
            "an uncertain release must not be classified as a resumable budget refusal"
        );
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<zeroclaw_goal::accounting::GoalBudgetExhausted>())
        );
    }

    #[tokio::test]
    async fn goal_turn_pre_dispatch_stops_release_and_pair_announcement() {
        use std::sync::atomic::Ordering;

        for (cancel_in_hook, cancel_on_begin, fail_begin, fail_release) in [
            (true, false, false, false),
            (true, false, false, true),
            (false, true, false, false),
            (false, false, true, false),
        ] {
            let token = CancellationToken::new();
            let accounting = Arc::new(GateAccounting {
                fail_begin,
                fail_release,
                cancel_on_begin: cancel_on_begin.then(|| token.clone()),
                ..Default::default()
            });
            let observer = GateObserver::default();
            let (result, _) = run_goal_gate_fixture(
                Some(accounting.clone()),
                Arc::clone(&accounting.sequence),
                Some(token),
                cancel_in_hook,
                &observer,
            )
            .await;
            let error = result.unwrap_err();
            assert!(!accounting.sequence.lock().unwrap().contains(&"provider"));
            assert_eq!(accounting.releases.load(Ordering::SeqCst), 1);
            assert!(accounting.settlements.lock().unwrap().is_empty());
            let events = observer.0.lock().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(
                        event,
                        crate::observability::ObserverEvent::LlmRequest { .. }
                    ))
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(
                        event,
                        crate::observability::ObserverEvent::LlmResponse { success: false, .. }
                    ))
                    .count(),
                1
            );
            if fail_begin {
                assert!(error.to_string().contains("fixture dispatch read failed"));
            } else if fail_release {
                assert!(!is_tool_loop_cancelled(&error));
                assert!(error.chain().any(|cause| cause.is::<ToolLoopCancelled>()));
                assert!(error.to_string().contains("fixture release failed"));
            } else {
                assert!(is_tool_loop_cancelled(&error));
            }
            assert_eq!(
                accounting.sequence.lock().unwrap().contains(&"begin"),
                !cancel_in_hook
            );
        }
    }

    #[tokio::test]
    async fn ordinary_turn_does_not_enter_the_goal_dispatch_gate() {
        for cancel_in_hook in [false, true] {
            let accounting = Arc::new(GateAccounting::default());
            let observer = GateObserver::default();
            let (result, _) = run_goal_gate_fixture(
                None,
                Arc::clone(&accounting.sequence),
                Some(CancellationToken::new()),
                cancel_in_hook,
                &observer,
            )
            .await;
            let sequence = accounting.sequence.lock().unwrap();
            if cancel_in_hook {
                assert!(is_tool_loop_cancelled(&result.unwrap_err()));
                assert_eq!(sequence.as_slice(), ["hook"]);
            } else {
                assert!(result.is_ok(), "{result:?}");
                assert_eq!(sequence.as_slice(), ["hook", "provider"]);
            }
        }
    }

    struct GoalFenceHook {
        store: Arc<crate::control_plane::SqliteTaskStore>,
        scope: zeroclaw_goal::GoalExecutionScope,
        cancel: bool,
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookHandler for GoalFenceHook {
        fn name(&self) -> &str {
            "goal-fence-hook"
        }
        async fn on_llm_input(&self, _: &[ChatMessage], _: &str) {
            use zeroclaw_goal::{
                GoalPauseReason, GoalPauseState, GoalTaskRegistry, GoalTransitionResult,
            };
            let result = if self.cancel {
                self.store
                    .finish_session_goal(
                        self.scope.task_id(),
                        self.scope.session_id(),
                        self.scope.execution_epoch(),
                        zeroclaw_api::task::TaskStatus::Cancelled,
                        None,
                    )
                    .await
            } else {
                self.store
                    .pause_session_goal(
                        self.scope.task_id(),
                        self.scope.session_id(),
                        self.scope.execution_epoch(),
                        GoalPauseState {
                            reason: GoalPauseReason::OperatorPaused,
                            description: None,
                            blockers: Vec::new(),
                        },
                    )
                    .await
            }
            .unwrap();
            assert_eq!(result, GoalTransitionResult::Applied);
        }
    }

    #[tokio::test]
    async fn goal_turn_fence_during_announcement_prevents_dispatch() {
        use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
        use zeroclaw_goal::{GoalAccountingState, GoalTaskRegistry};

        for cancel in [false, true] {
            let (store, factory, _tracker, scope, directory) =
                crate::goal_accounting::tests::fixture().await;
            let accountant = factory.for_scope(scope.clone());
            let sequence = Arc::new(Mutex::new(Vec::new()));
            let provider = GateProvider(Arc::clone(&sequence));
            let observer = GateObserver::default();
            let mut hooks = crate::hooks::HookRunner::new();
            hooks.register(Box::new(GoalFenceHook {
                store: Arc::clone(&store),
                scope: scope.clone(),
                cancel,
            }));
            let registry = registry_with(Vec::new());
            let pacing = zeroclaw_config::schema::PacingConfig::default();
            let mut history = vec![ChatMessage::user("hi")];
            let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(accountant),
                    run_scripted_loop_with_events(
                        &provider,
                        &registry,
                        &observer,
                        Some(&hooks),
                        &pacing,
                        "fence-hook",
                        false,
                        None,
                        &mut history,
                        100_000,
                        None,
                        None,
                    ),
                )
                .await
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<zeroclaw_goal::accounting::GoalOperationFenced>()
                    .is_some()
            );
            assert!(sequence.lock().unwrap().is_empty());
            let task = store
                .current_goal_for_session(scope.session_id())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                task.status,
                if cancel {
                    zeroclaw_api::task::TaskStatus::Cancelled
                } else {
                    zeroclaw_api::task::TaskStatus::Paused
                }
            );
            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
            assert!(goal.pending_call_id.is_none());
            assert!(!directory.path().join("state/costs.jsonl").exists());
            let events = observer.0.lock().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(
                        event,
                        crate::observability::ObserverEvent::LlmRequest { .. }
                    ))
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(
                        event,
                        crate::observability::ObserverEvent::LlmResponse { success: false, .. }
                    ))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn goal_turn_fence_while_progress_send_is_blocked_prevents_dispatch() {
        use crate::goal_accounting::tests::{DispatchProbe, DispatchProbeMode};
        use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
        use zeroclaw_goal::{
            GoalAccountingState, GoalPauseReason, GoalPauseState, GoalTaskRegistry,
            GoalTransitionResult,
        };

        let (store, factory, _tracker, scope, _directory) =
            crate::goal_accounting::tests::fixture().await;
        let probe = Arc::new(DispatchProbe::new(
            factory.for_scope(scope.clone()),
            Arc::clone(&store),
            scope.clone(),
            DispatchProbeMode::ObserveOnly,
        ));
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(1);
        delta_tx
            .send(StreamDelta::Text("occupied".into()))
            .await
            .unwrap();
        let admitted = Arc::clone(&probe.admitted);
        let fence_store = Arc::clone(&store);
        let fence_scope = scope.clone();
        let fencer = ::zeroclaw_spawn::spawn!(async move {
            admitted.notified().await;
            let result = fence_store
                .pause_session_goal(
                    fence_scope.task_id(),
                    fence_scope.session_id(),
                    fence_scope.execution_epoch(),
                    GoalPauseState {
                        reason: GoalPauseReason::OperatorPaused,
                        description: None,
                        blockers: Vec::new(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(result, GoalTransitionResult::Applied);
            delta_rx.recv().await;
        });
        let sequence = Arc::new(Mutex::new(Vec::new()));
        let provider = GateProvider(Arc::clone(&sequence));
        let observer = GateObserver::default();
        let registry = registry_with(Vec::new());
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(probe.clone()),
                run_scripted_loop_with_events_and_delta(
                    &provider,
                    &registry,
                    &observer,
                    None,
                    &pacing,
                    "blocked-progress",
                    false,
                    None,
                    &mut history,
                    100_000,
                    None,
                    None,
                    Some(delta_tx),
                    None,
                ),
            )
            .await
            .unwrap_err();
        fencer.await.unwrap();
        assert!(
            error
                .downcast_ref::<zeroclaw_goal::accounting::GoalOperationFenced>()
                .is_some()
        );
        assert!(sequence.lock().unwrap().is_empty());
        let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none());
        let events = observer.0.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    crate::observability::ObserverEvent::LlmRequest { .. }
                ))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    crate::observability::ObserverEvent::LlmResponse { success: false, .. }
                ))
                .count(),
            1
        );
    }

    struct FenceEntryProvider {
        store: Arc<crate::control_plane::SqliteTaskStore>,
        scope: zeroclaw_goal::GoalExecutionScope,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl zeroclaw_api::attribution::Attributable for FenceEntryProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "fence-entry-provider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for FenceEntryProvider {
        fn supports_native_tools(&self) -> bool {
            true
        }
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture uses structured chat")
        }
        async fn chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            use zeroclaw_goal::GoalTaskRegistry;
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let task = self
                .store
                .current_goal_for_session(self.scope.session_id())
                .await?
                .unwrap();
            assert_eq!(task.status, zeroclaw_api::task::TaskStatus::Running);
            tokio::task::yield_now().await;
            Ok(ChatResponse {
                text: None,
                tool_calls: vec![tool_call("fixture-call", "echo", serde_json::json!({}))],
                usage: Some(zeroclaw_api::model_provider::TokenUsage {
                    input_tokens: Some(2),
                    output_tokens: Some(1),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: Some(0),
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn goal_turn_dispatch_entry_precedes_a_queued_fence() {
        use crate::goal_accounting::tests::{DispatchProbe, DispatchProbeMode};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
        use zeroclaw_goal::{GoalAccountingState, GoalTaskRegistry, GoalTransitionResult};

        let (store, factory, _tracker, scope, _directory) =
            crate::goal_accounting::tests::fixture().await;
        let probe = Arc::new(DispatchProbe::new(
            factory.for_scope(scope.clone()),
            Arc::clone(&store),
            scope.clone(),
            DispatchProbeMode::QueueFenceAfterStart,
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = FenceEntryProvider {
            store: Arc::clone(&store),
            scope: scope.clone(),
            calls: Arc::clone(&calls),
        };
        let registry = registry_with(vec![Box::new(EchoTool {
            name: "echo".into(),
        })]);
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(probe.clone()),
                run_scripted_loop_with_events(
                    &provider,
                    &registry,
                    &observer,
                    None,
                    &pacing,
                    "queued-fence",
                    false,
                    None,
                    &mut history,
                    100_000,
                    None,
                    None,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<zeroclaw_goal::accounting::GoalOperationFenced>()
                .is_some()
        );
        assert_eq!(
            probe.wait_for_fence().await.unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.admissions.load(Ordering::SeqCst), 2);
        assert_eq!(probe.settlements.load(Ordering::SeqCst), 1);
        let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none());
        assert_eq!(
            store
                .current_goal_for_session(scope.session_id())
                .await
                .unwrap()
                .unwrap()
                .status,
            zeroclaw_api::task::TaskStatus::Paused
        );
    }

    struct StreamingFenceProvider {
        database: std::path::PathBuf,
        task_id: String,
        token: CancellationToken,
        constructed: Arc<std::sync::atomic::AtomicBool>,
        polled: Arc<std::sync::atomic::AtomicBool>,
    }

    impl zeroclaw_api::attribution::Attributable for StreamingFenceProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "streaming-fence-provider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for StreamingFenceProvider {
        fn supports_streaming(&self) -> bool {
            true
        }
        fn supports_streaming_tool_events(&self) -> bool {
            true
        }
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture streams")
        }
        fn stream_chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
            _: zeroclaw_api::model_provider::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_api::model_provider::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
        > {
            let connection = rusqlite::Connection::open(&self.database).unwrap();
            let status: String = connection
                .query_row(
                    "SELECT status FROM tasks WHERE id = ?1",
                    [&self.task_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(status, "running");
            self.constructed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.token.cancel();
            let polled = Arc::clone(&self.polled);
            Box::pin(futures_util::stream::poll_fn(move |_| {
                polled.store(true, std::sync::atomic::Ordering::SeqCst);
                std::task::Poll::Pending
            }))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn goal_turn_stream_constructor_precedes_a_queued_fence() {
        use crate::goal_accounting::tests::{DispatchProbe, DispatchProbeMode};
        use std::sync::atomic::{AtomicBool, Ordering};
        use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
        use zeroclaw_goal::{GoalAccountingState, GoalTaskRegistry, GoalTransitionResult};

        for _ in 0..128 {
            let directory = tempfile::TempDir::new().unwrap();
            let database = directory.path().join("control_plane.db");
            let store =
                Arc::new(crate::control_plane::SqliteTaskStore::new(directory.path()).unwrap());
            let (store, factory, _tracker, scope, _directory) =
                crate::goal_accounting::tests::fixture_with_store(store, directory).await;
            let probe = Arc::new(DispatchProbe::new(
                factory.for_scope(scope.clone()),
                Arc::clone(&store),
                scope.clone(),
                DispatchProbeMode::QueueFenceAfterStart,
            ));
            let token = CancellationToken::new();
            let constructed = Arc::new(AtomicBool::new(false));
            let polled = Arc::new(AtomicBool::new(false));
            let provider = StreamingFenceProvider {
                database,
                task_id: scope.task_id().to_owned(),
                token: token.clone(),
                constructed: Arc::clone(&constructed),
                polled: Arc::clone(&polled),
            };
            let registry = registry_with(Vec::new());
            let observer = NoopObserver;
            let pacing = zeroclaw_config::schema::PacingConfig::default();
            let mut history = vec![ChatMessage::user("hi")];
            let (tx, _rx) = tokio::sync::mpsc::channel(128);
            let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(probe.clone()),
                    run_scripted_loop_with_events(
                        &provider,
                        &registry,
                        &observer,
                        None,
                        &pacing,
                        "stream-fence",
                        false,
                        Some(token),
                        &mut history,
                        100_000,
                        None,
                        Some(tx),
                    ),
                )
                .await
                .unwrap_err();
            assert!(!is_tool_loop_cancelled(&error), "{error:#}");
            assert!(error.chain().any(|cause| cause.is::<ToolLoopCancelled>()));
            let marker = error
                .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                .unwrap();
            assert_eq!(
                marker.accounting_state(),
                GoalAccountingState::OutcomeUnknown
            );
            assert!(!marker.has_pending_operation());
            assert_eq!(
                probe.wait_for_fence().await.unwrap(),
                GoalTransitionResult::Applied
            );
            assert!(constructed.load(Ordering::SeqCst));
            if !polled.load(Ordering::SeqCst) {
                assert_eq!(probe.releases.load(Ordering::SeqCst), 0);
                assert_eq!(probe.settlements.load(Ordering::SeqCst), 1);
                let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
                assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
                assert!(goal.pending_call_id.is_none());
                return;
            }
        }
        panic!("no cancellation won before the stream's first poll");
    }

    #[derive(Default)]
    struct ObservedTurnSettlement {
        settlements: Mutex<Vec<zeroclaw_goal::accounting::GoalOperationSettlement>>,
        releases: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for ObservedTurnSettlement {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }
        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                std::sync::Arc::new(tokio::sync::Mutex::new(()))
                    .lock_owned()
                    .await,
            ))
        }
        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn settle(
            &self,
            settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            self.settlements.lock().unwrap().push(settlement);
            Ok(())
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            self.releases
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    struct CancelDuringDispatchProvider {
        token: CancellationToken,
        streaming: bool,
        constructed: Arc<std::sync::atomic::AtomicBool>,
        polled: Arc<std::sync::atomic::AtomicBool>,
    }

    impl zeroclaw_api::attribution::Attributable for CancelDuringDispatchProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "cancel-during-dispatch"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for CancelDuringDispatchProvider {
        fn supports_streaming(&self) -> bool {
            self.streaming
        }

        fn supports_streaming_tool_events(&self) -> bool {
            self.streaming
        }

        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture uses structured chat")
        }

        async fn chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.constructed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.token.cancel();
            std::future::pending().await
        }

        fn stream_chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
            _: zeroclaw_api::model_provider::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_api::model_provider::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
        > {
            self.constructed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.token.cancel();
            let polled = Arc::clone(&self.polled);
            Box::pin(futures_util::stream::poll_fn(move |_| {
                polled.store(true, std::sync::atomic::Ordering::SeqCst);
                std::task::Poll::Pending
            }))
        }
    }

    async fn run_cancelled_goal_turn(streaming: bool) -> (bool, bool, Arc<ObservedTurnSettlement>) {
        use std::sync::atomic::Ordering;

        let token = CancellationToken::new();
        let constructed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let provider = CancelDuringDispatchProvider {
            token: token.clone(),
            streaming,
            constructed: Arc::clone(&constructed),
            polled: Arc::clone(&polled),
        };
        let accounting = Arc::new(ObservedTurnSettlement::default());
        let registry = registry_with(Vec::new());
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let (tx, _rx) = tokio::sync::mpsc::channel(128);
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting.clone()),
                run_scripted_loop_with_events(
                    &provider,
                    &registry,
                    &observer,
                    None,
                    &pacing,
                    "interrupted-dispatch",
                    false,
                    Some(token),
                    &mut history,
                    100_000,
                    None,
                    streaming.then_some(tx),
                ),
            )
            .await
            .expect_err("the provider cancels the turn");
        assert!(is_tool_loop_cancelled(&error), "{error:#}");
        (
            constructed.load(Ordering::SeqCst),
            polled.load(Ordering::SeqCst),
            accounting,
        )
    }

    fn assert_unknown_settlement(accounting: &ObservedTurnSettlement) {
        use std::sync::atomic::Ordering;

        let settlements = accounting.settlements.lock().unwrap();
        assert_eq!(settlements.len(), 1);
        assert_eq!(
            settlements[0].accounting_state,
            crate::control_plane::GoalAccountingState::OutcomeUnknown
        );
        assert!(settlements[0].events.is_empty());
        assert_eq!(accounting.releases.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn goal_turn_unpolled_stream_constructor_settles_unknown() {
        // A stream constructor can start provider work before its first poll.
        for _ in 0..128 {
            let (constructed, polled, accounting) = run_cancelled_goal_turn(true).await;
            assert!(constructed, "the stream constructor must run");
            if !polled {
                assert_unknown_settlement(&accounting);
                return;
            }
        }
        panic!("no cancellation won before the stream's first poll");
    }

    #[tokio::test]
    async fn goal_turn_interrupted_non_streaming_dispatch_settles_unknown() {
        let (constructed, _, accounting) = run_cancelled_goal_turn(false).await;
        assert!(constructed, "the non-streaming provider must be entered");
        assert_unknown_settlement(&accounting);
    }

    struct PendingGoalProvider {
        started: tokio::sync::Notify,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl zeroclaw_api::attribution::Attributable for PendingGoalProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "pending-goal-provider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for PendingGoalProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture uses structured chat")
        }

        async fn chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.started.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn dropped_goal_turn_wakes_next_admission_without_dispatching_again() {
        use zeroclaw_goal::{
            GoalAccountingState, GoalTaskRegistry,
            accounting::{
                GoalAccountingFailure, GoalOperationAccountingFactory, GoalOperationRequest,
            },
        };

        let (store, factory, _tracker, scope, _directory) =
            crate::goal_accounting::tests::fixture().await;
        let accountant = factory.for_scope(scope.clone());
        let provider = PendingGoalProvider {
            started: tokio::sync::Notify::new(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let registry = registry_with(Vec::new());
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let mut child = Box::pin(zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING.scope(
            Some(Arc::clone(&accountant)),
            run_scripted_loop_with_events(
                &provider,
                &registry,
                &observer,
                None,
                &pacing,
                "dropped-goal-turn",
                false,
                None,
                &mut history,
                100_000,
                None,
                None,
            ),
        ));
        tokio::select! {
            result = &mut child => panic!("provider unexpectedly completed: {result:?}"),
            () = provider.started.notified() => {}
        }
        drop(child);

        let error = tokio::time::timeout(
            Duration::from_secs(1),
            accountant.admit(GoalOperationRequest::new("fallback", "model")),
        )
        .await
        .expect("the abandoned turn must not deadlock admission")
        .expect_err("uncertain usage must prevent another Goal operation");
        assert!(error.downcast_ref::<GoalAccountingFailure>().is_some());
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
        assert!(goal.pending_call_id.is_none());
        assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
    }

    struct StreamingUsagePendingProvider {
        started: Arc<tokio::sync::Notify>,
    }

    impl zeroclaw_api::attribution::Attributable for StreamingUsagePendingProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "streaming-usage-pending"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for StreamingUsagePendingProvider {
        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture uses streaming chat")
        }

        fn stream_chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
            _: zeroclaw_api::model_provider::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_api::model_provider::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
        > {
            use futures_util::StreamExt;
            use zeroclaw_api::model_provider::{StreamEvent, TokenUsage};

            let started = Arc::clone(&self.started);
            let usage = futures_util::stream::once(async {
                Ok(StreamEvent::Usage(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }))
            });
            let pending = futures_util::stream::poll_fn(move |_| {
                started.notify_one();
                std::task::Poll::Pending
            });
            Box::pin(usage.chain(pending))
        }
    }

    #[tokio::test]
    async fn dropped_goal_stream_settles_observed_usage_as_unknown() {
        use zeroclaw_goal::{
            GoalAccountingState, GoalTaskRegistry,
            accounting::{
                GoalAccountingFailure, GoalOperationAccountingFactory, GoalOperationRequest,
            },
        };

        let (store, factory, tracker, scope, directory) =
            crate::goal_accounting::tests::fixture().await;
        let accountant = factory.for_scope(scope.clone());
        let started = Arc::new(tokio::sync::Notify::new());
        let provider = StreamingUsagePendingProvider {
            started: Arc::clone(&started),
        };
        let registry = registry_with(Vec::new());
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let (tx, _rx) = tokio::sync::mpsc::channel(128);
        let mut child = Box::pin(zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING.scope(
            Some(Arc::clone(&accountant)),
            run_scripted_loop_with_events(
                &provider,
                &registry,
                &observer,
                None,
                &pacing,
                "dropped-goal-stream",
                false,
                None,
                &mut history,
                100_000,
                None,
                Some(tx),
            ),
        ));
        tokio::select! {
            result = &mut child => panic!("stream unexpectedly completed: {result:?}"),
            () = started.notified() => {}
        }
        drop(child);
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            accountant.admit(GoalOperationRequest::new("fallback", "model")),
        )
        .await
        .expect("abandoned stream must not deadlock admission")
        .expect_err("unknown stream outcome must block a successor");
        assert!(error.downcast_ref::<GoalAccountingFailure>().is_some());
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                .unwrap()
                .0,
            15,
        );
        let ledger = std::fs::read_to_string(directory.path().join("state/costs.jsonl")).unwrap();
        assert_eq!(ledger.lines().count(), 1);
        let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
        assert!(goal.pending_call_id.is_none());
    }

    struct FailingTurnSettlement;

    #[async_trait::async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for FailingTurnSettlement {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }
        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                std::sync::Arc::new(tokio::sync::Mutex::new(()))
                    .lock_owned()
                    .await,
            ))
        }
        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn settle(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            anyhow::bail!("fixture turn settlement failed")
        }
        async fn release_unstarted(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    async fn run_with_failed_settlement(
        provider: &dyn ModelProvider,
    ) -> (anyhow::Error, Vec<TurnEvent>) {
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(FailingTurnSettlement);
        let registry = registry_with(Vec::new());
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_scripted_loop_with_events(
                    provider,
                    &registry,
                    &observer,
                    None,
                    &pacing,
                    "settlement-test",
                    false,
                    None,
                    &mut history,
                    100_000,
                    None,
                    Some(tx),
                ),
            )
            .await
            .expect_err("settlement failure must fail the turn");
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (error, events)
    }

    struct MalformedStreamProvider {
        text: String,
        retry_answer: Option<String>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl zeroclaw_api::attribution::Attributable for MalformedStreamProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "malformed-stream-settlement"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for MalformedStreamProvider {
        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("the fixture streams")
        }

        fn stream_chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
            _: zeroclaw_api::model_provider::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_api::model_provider::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
        > {
            use zeroclaw_api::model_provider::{StreamChunk, StreamEvent, TokenUsage};
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let text = if call > 0 {
                self.retry_answer.as_deref().unwrap_or(&self.text)
            } else {
                &self.text
            };
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::TextDelta(StreamChunk::delta(text))),
                Ok(StreamEvent::Usage(TokenUsage {
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                })),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    #[tokio::test]
    async fn malformed_stream_restores_newline_before_failed_settlement_without_retry() {
        for (prefix, expected) in [
            ("visible\n", "visible\n"),
            ("visible\r", "visible\n"),
            ("visible ", "visible "),
            ("", ""),
        ] {
            let provider = MalformedStreamProvider {
                text: format!(
                    "{prefix}<tool_call>{{\"name\":\"shell\",\"arguments\":{{\"command\":\"pwd\"}}</tool_call>"
                ),
                retry_answer: None,
                calls: std::sync::atomic::AtomicUsize::new(0),
            };
            let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                Arc::new(FailingTurnSettlement);
            let registry = registry_with(Vec::new());
            let observer = NoopObserver;
            let pacing = zeroclaw_config::schema::PacingConfig::default();
            let mut history = vec![ChatMessage::user("hi")];
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(128);
            let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(128);
            let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(accounting),
                    run_scripted_loop_with_events_and_delta(
                        &provider,
                        &registry,
                        &observer,
                        None,
                        &pacing,
                        "malformed-stream",
                        false,
                        None,
                        &mut history,
                        100_000,
                        None,
                        Some(event_tx),
                        Some(delta_tx),
                        None,
                    ),
                )
                .await
                .expect_err("a failed settlement must prevent a retry");
            assert!(error.to_string().contains("malformed tool protocol"));
            assert!(error.to_string().contains("fixture turn settlement failed"));
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            let mut visible = String::new();
            let mut rejected_usage = 0;
            while let Ok(event) = event_rx.try_recv() {
                match event {
                    TurnEvent::Chunk { delta } => visible.push_str(&delta),
                    TurnEvent::Usage {
                        input_tokens: Some(80),
                        output_tokens: Some(5),
                        accepted: false,
                        ..
                    } => {
                        rejected_usage += 1;
                    }
                    _ => {}
                }
            }
            let mut draft = String::new();
            while let Ok(delta) = delta_rx.try_recv() {
                if let StreamDelta::Text(text) = delta {
                    draft.push_str(&text);
                }
            }
            assert_eq!(visible, expected, "event sink, prefix {prefix:?}");
            assert_eq!(draft, expected, "draft sink, prefix {prefix:?}");
            assert_eq!(rejected_usage, 1);
        }
    }

    #[tokio::test]
    async fn malformed_stream_retries_only_after_successful_settlement() {
        let provider = MalformedStreamProvider {
            text: "visible\n<tool_call>{\"name\":\"shell\",\"arguments\":{\"command\":\"pwd\"}</tool_call>".into(),
            retry_answer: Some("answer".into()),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let accounting = Arc::new(ObservedTurnSettlement::default());
        let registry = registry_with(Vec::new());
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(128);
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(128);
        let output = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting.clone()),
                run_scripted_loop_with_events_and_delta(
                    &provider,
                    &registry,
                    &observer,
                    None,
                    &pacing,
                    "malformed-retry",
                    false,
                    None,
                    &mut history,
                    100_000,
                    None,
                    Some(event_tx),
                    Some(delta_tx),
                    None,
                ),
            )
            .await
            .expect("settled malformed output may be retried");
        assert_eq!(output, "answer");
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(accounting.settlements.lock().unwrap().len(), 2);
        let mut visible = String::new();
        let mut rejected_usage = 0;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                TurnEvent::Chunk { delta } => visible.push_str(&delta),
                TurnEvent::Usage {
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    accepted: false,
                    ..
                } => {
                    rejected_usage += 1;
                }
                _ => {}
            }
        }
        let mut draft = String::new();
        while let Ok(delta) = delta_rx.try_recv() {
            if let StreamDelta::Text(text) = delta {
                draft.push_str(&text);
            }
        }
        assert_eq!(visible, "visible\nanswer");
        assert_eq!(draft, "visible\nanswer");
        assert_eq!(rejected_usage, 1);
    }

    struct EnvelopeCountingTool(Arc<std::sync::atomic::AtomicUsize>);

    impl zeroclaw_api::attribution::Attributable for EnvelopeCountingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }

        fn alias(&self) -> &str {
            "echo"
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for EnvelopeCountingTool {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "Counts executions in the envelope regression"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::tools::ToolResult {
                success: true,
                output: "executed".into(),
                error: None,
            })
        }
    }

    struct EnvelopeObservation {
        output: String,
        event_text: String,
        draft_text: String,
        accepted_usage: usize,
        rejected_usage: usize,
        accounting: Arc<ObservedTurnSettlement>,
        tool_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn observe_envelope_turn(
        provider: &dyn ModelProvider,
        goal: bool,
    ) -> EnvelopeObservation {
        let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let registry = registry_with(vec![Box::new(EnvelopeCountingTool(tool_calls.clone()))]);
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let mut history = vec![ChatMessage::user("hi")];
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(128);
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(128);
        let accounting = Arc::new(ObservedTurnSettlement::default());
        let goal_accounting = goal.then(|| {
            accounting.clone() as Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>
        });
        let output = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                goal_accounting,
                run_scripted_loop_with_events_and_delta(
                    provider,
                    &registry,
                    &observer,
                    None,
                    &pacing,
                    "envelope-integration",
                    false,
                    None,
                    &mut history,
                    100_000,
                    None,
                    Some(event_tx),
                    Some(delta_tx),
                    None,
                ),
            )
            .await
            .expect("the scripted turn should complete");
        let mut event_text = String::new();
        let mut accepted_usage = 0;
        let mut rejected_usage = 0;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                TurnEvent::Chunk { delta } => event_text.push_str(&delta),
                TurnEvent::Usage {
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    accepted,
                    ..
                } => {
                    if accepted {
                        accepted_usage += 1;
                    } else {
                        rejected_usage += 1;
                    }
                }
                _ => {}
            }
        }
        let mut draft_text = String::new();
        while let Ok(delta) = delta_rx.try_recv() {
            if let StreamDelta::Text(text) = delta {
                draft_text.push_str(&text);
            }
        }
        EnvelopeObservation {
            output,
            event_text,
            draft_text,
            accepted_usage,
            rejected_usage,
            accounting,
            tool_calls,
        }
    }

    fn assert_envelope_accounting(observed: &EnvelopeObservation, goal: bool, count: usize) {
        use std::sync::atomic::Ordering;

        assert_eq!(observed.tool_calls.load(Ordering::SeqCst), 0);
        assert_eq!(observed.accounting.releases.load(Ordering::SeqCst), 0);
        let settlements = observed.accounting.settlements.lock().unwrap();
        assert_eq!(settlements.len(), if goal { count } else { 0 });
        for settlement in settlements.iter() {
            assert_eq!(settlement.events.len(), 1);
            assert_eq!(settlement.events[0].usage.input_tokens, Some(80));
            assert_eq!(settlement.events[0].usage.output_tokens, Some(5));
        }
    }

    fn envelope_response(text: &str) -> ChatResponse {
        ChatResponse {
            text: Some(text.into()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(80),
                output_tokens: Some(5),
                ..Default::default()
            }),
            reasoning_content: None,
        }
    }

    const LEAKED_ECHO_ENVELOPE: &str = "visible\n{\"content\":\"One moment.\",\"tool_code\":\"print(echo(\\\"ls\\\"))\",\"tool_name\":\"echo\"}";

    #[tokio::test]
    async fn known_tool_envelope_is_withheld_and_accounted_before_retry() {
        use std::sync::atomic::Ordering;

        for goal in [false, true] {
            let stream = MalformedStreamProvider {
                text: LEAKED_ECHO_ENVELOPE.into(),
                retry_answer: Some("answer".into()),
                calls: std::sync::atomic::AtomicUsize::new(0),
            };
            let observed = observe_envelope_turn(&stream, goal).await;
            assert_eq!(stream.calls.load(Ordering::SeqCst), 2);
            assert_eq!(observed.output, "answer");
            assert_eq!(observed.event_text, "visible\nanswer");
            assert_eq!(observed.draft_text, "visible\nanswer");
            assert_eq!((observed.rejected_usage, observed.accepted_usage), (1, 1));
            assert_envelope_accounting(&observed, goal, 2);

            let nonstream = ScriptedProvider {
                calls: Mutex::new(0),
                responses: Mutex::new(vec![
                    envelope_response(LEAKED_ECHO_ENVELOPE),
                    envelope_response("answer"),
                ]),
            };
            let observed = observe_envelope_turn(&nonstream, goal).await;
            assert_eq!(*nonstream.calls.lock().unwrap(), 2);
            assert_eq!(observed.output, "answer");
            assert!(!observed.event_text.contains("tool_code"));
            assert!(!observed.draft_text.contains("tool_code"));
            assert_eq!((observed.rejected_usage, observed.accepted_usage), (1, 1));
            assert_envelope_accounting(&observed, goal, 2);
        }
    }

    #[tokio::test]
    async fn benign_json_remains_visible_and_is_accounted_once() {
        use std::sync::atomic::Ordering;

        let provider = MalformedStreamProvider {
            text: "visible\n{\"retries\":3,\"timeout_ms\":1000}".into(),
            retry_answer: None,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let observed = observe_envelope_turn(&provider, true).await;
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(observed.output, provider.text);
        assert_eq!(observed.event_text, provider.text);
        assert_eq!(observed.draft_text, provider.text);
        assert_eq!((observed.rejected_usage, observed.accepted_usage), (0, 1));
        assert_envelope_accounting(&observed, true, 1);
    }

    #[tokio::test]
    async fn repeated_envelope_returns_notice_after_both_attempts_settle() {
        use std::sync::atomic::Ordering;

        let provider = MalformedStreamProvider {
            text: LEAKED_ECHO_ENVELOPE.into(),
            retry_answer: None,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let observed = observe_envelope_turn(&provider, true).await;
        let notice =
            crate::i18n::get_required_cli_string("cli-agent-error-protocol-guard-withheld");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert_eq!(observed.output, notice);
        assert_eq!(observed.event_text, format!("visible\nvisible\n{notice}"));
        assert_eq!(observed.draft_text, format!("visible\nvisible\n{notice}"));
        assert_eq!((observed.rejected_usage, observed.accepted_usage), (2, 0));
        assert_envelope_accounting(&observed, true, 2);
    }

    #[tokio::test]
    async fn turn_projects_accepted_usage_when_goal_settlement_fails() {
        let provider = ScriptedProvider {
            calls: Mutex::new(0),
            responses: Mutex::new(vec![ChatResponse {
                text: Some("answer".into()),
                tool_calls: Vec::new(),
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            }]),
        };
        let (error, events) = run_with_failed_settlement(&provider).await;
        assert!(format!("{error:#}").contains("fixture turn settlement failed"));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    TurnEvent::Usage {
                        input_tokens: Some(100),
                        output_tokens: Some(20),
                        accepted: true,
                        ..
                    }
                ))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn turn_preserves_malformed_response_usage_and_settlement_diagnostic() {
        let provider = ScriptedProvider {
            calls: Mutex::new(0),
            responses: Mutex::new(vec![ChatResponse {
                text: Some(
                    "<tool_call>{\"name\":\"shell\",\"arguments\":{\"command\":\"pwd\"}</tool_call>"
                        .into(),
                ),
                tool_calls: Vec::new(),
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            }]),
        };
        let (error, events) = run_with_failed_settlement(&provider).await;
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("malformed tool protocol"));
        assert!(diagnostic.contains("fixture turn settlement failed"));
        assert_eq!(
            diagnostic.matches("fixture turn settlement failed").count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    TurnEvent::Usage {
                        input_tokens: Some(80),
                        output_tokens: Some(5),
                        accepted: false,
                        ..
                    }
                ))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn turn_preserves_rejected_usage_and_provider_error_when_goal_settlement_fails() {
        let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".into(),
                Box::new(ScriptedProvider {
                    calls: Mutex::new(0),
                    responses: Mutex::new(vec![ChatResponse {
                        text: None,
                        tool_calls: Vec::new(),
                        usage: Some(zeroclaw_providers::traits::TokenUsage {
                            input_tokens: Some(80),
                            output_tokens: Some(5),
                            cached_input_tokens: None,
                            cache_creation_input_tokens: None,
                            ..Default::default()
                        }),
                        reasoning_content: None,
                    }]),
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let (error, events) = run_with_failed_settlement(&provider).await;
        assert!(format!("{error:#}").contains("fixture turn settlement failed"));
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<zeroclaw_providers::ReliableRejectedCompletionUsage>())
        );
        let provider_error = error
            .chain()
            .find(|cause| cause.is::<zeroclaw_providers::ReliableRejectedCompletionUsage>())
            .unwrap()
            .to_string();
        assert!(error.to_string().contains(&provider_error));
        assert!(error.to_string().contains("fixture turn settlement failed"));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    TurnEvent::Usage {
                        input_tokens: Some(80),
                        output_tokens: Some(5),
                        accepted: false,
                        ..
                    }
                ))
                .count(),
            1
        );
    }

    /// Build a registry of `count` tools whose serialized schemas total
    /// `schema_chars` bytes each, returning the estimated native schema-token
    /// share alongside the registry so tests can place the operator budget
    /// exactly at or above the non-droppable floor.
    fn heavy_schema_registry(
        count: usize,
        schema_chars: usize,
    ) -> (usize, crate::tools::scoped::ScopedToolRegistry) {
        let tools: Vec<Box<dyn crate::tools::Tool>> = (0..count)
            .map(|index| {
                Box::new(SchemaHeavyTool {
                    name: format!("heavy_schema_tool_{index}"),
                    schema: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "payload": {
                                "type": "string",
                                "description": "x".repeat(schema_chars),
                            },
                        },
                    }),
                }) as Box<dyn crate::tools::Tool>
            })
            .collect();
        let schema_tokens = crate::agent::history::estimate_tool_schema_tokens(
            &tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>(),
        );
        (schema_tokens, registry_with(tools))
    }

    struct ImageRecoveryProvider {
        requests: Mutex<Vec<Vec<ChatMessage>>>,
        error_message: &'static str,
    }

    impl zeroclaw_api::attribution::Attributable for ImageRecoveryProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "trim-image-recovery"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for ImageRecoveryProvider {
        fn supports_vision(&self) -> bool {
            true
        }

        fn supports_exact_request_replay(
            &self,
            _request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
        ) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("structured chat is used")
        }

        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let mut requests = self.requests.lock().expect("request lock");
            requests.push(request.messages.to_vec());
            if requests.len() == 1 {
                return Err(zeroclaw_api::model_provider::StreamError::HttpStatus {
                    status: 400,
                    message: self.error_message.into(),
                }
                .into());
            }
            Ok(text_response())
        }
    }

    struct SettlementFailure(bool);
    #[async_trait::async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for SettlementFailure {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }
        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }
        async fn release_unstarted(&self) -> anyhow::Result<()> {
            panic!("fixture must exercise settlement after dispatch")
        }
        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn settle(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            if self.0 {
                anyhow::bail!("fixture storage failure");
            }
            Err(zeroclaw_goal::accounting::GoalAccountingFailure::settled(
                zeroclaw_goal::GoalAccountingState::OutcomeUnknown,
                &["secondary settlement failure".into()],
            )
            .into())
        }
        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    struct CompleteSettlement;
    #[async_trait::async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for CompleteSettlement {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }
        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }
        async fn release_unstarted(&self) -> anyhow::Result<()> {
            panic!("fixture must exercise settlement after dispatch")
        }
        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn settle(
            &self,
            mut settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            settlement.normalize();
            assert_eq!(
                settlement.accounting_state,
                zeroclaw_goal::GoalAccountingState::Complete
            );
            assert!(settlement.issues.is_empty());
            assert!(!settlement.events.is_empty());
            for event in &settlement.events {
                assert_eq!(event.usage.input_tokens, Some(8));
                assert_eq!(event.usage.output_tokens, Some(3));
            }
            Ok(())
        }
        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    async fn scope_goal_foreground_fixture<T>(future: impl std::future::Future<Output = T>) -> T {
        let directory = tempfile::tempdir().unwrap();
        let root = crate::goal_accounting::GoalForegroundContext::new_root(
            zeroclaw_goal::GoalExecutionScope::new("goal-phase", "matrix_goal-phase", 1).unwrap(),
            crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap(),
            CancellationToken::new(),
            Some(tokio::time::Instant::now() + Duration::from_secs(60)),
        );
        root.scope(future).await
    }

    async fn scope_goal_phase_fixture(
        future: impl std::future::Future<Output = Result<String>>,
    ) -> Result<String> {
        zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(Arc::new(CompleteSettlement)
                    as Arc<
                        dyn zeroclaw_goal::accounting::GoalOperationAccounting,
                    >),
                scope_goal_foreground_fixture(future),
            )
            .await
    }

    #[tokio::test]
    async fn isolated_capped_summary_refusal_is_local_only_for_clean_goal_phases() {
        let input =
            zeroclaw_goal::control::goal_parent_turn_input(&zeroclaw_goal::GoalParentTurn {
                kind: zeroclaw_goal::GoalParentTurnKind::Start,
                objective: "summarize".into(),
                working_history: Vec::new(),
            });
        let system = input.compose_goal_system_row("host");
        let cap = system.content.chars().count() - 1;
        let mut prompts = ToolProtocolPrompts::with_max_chars("host".into(), "host".into(), cap);
        prompts.bind_goal("bounded-summary", &input);
        let prompts = Arc::new(prompts);
        let provider = ScriptedProvider {
            calls: Mutex::new(0),
            responses: Mutex::new(vec![phase_response(Vec::new())]),
        };
        for phase in [
            GoalToolPhase::NoTools,
            GoalToolPhase::Closed,
            GoalToolPhase::Open,
            GoalToolPhase::Invalid,
        ] {
            let mut history = vec![system.clone(), input.objective_message()];
            let result = scope_goal_phase_fixture(scope_tool_protocol_prompts(
                prompts.clone(),
                finish_after_max_iterations(
                    &mut None,
                    &provider,
                    &mut history,
                    "scripted",
                    "summary",
                    "summary",
                    None,
                    &zeroclaw_config::schema::PacingConfig::default(),
                    None,
                    max_iter::CompletionLimit::ExecutionTree,
                    String::new(),
                    "bounded-summary",
                    &LoopKnobs::default(),
                    None,
                    None,
                    None,
                    None,
                    &zeroclaw_config::schema::MultimodalConfig::default(),
                    None,
                    None,
                    None,
                    None,
                    |_, _| zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
                    &mut false,
                    None,
                    &NoopObserver,
                    None,
                    ToolContextRetention::keep_all(),
                    None,
                    None,
                ),
            ))
            .await;
            let error =
                finish_goal_tool_phase(result, true, Some(phase), phase != GoalToolPhase::NoTools)
                    .unwrap_err();
            let local = error
                .chain()
                .next()
                .unwrap()
                .downcast_ref::<zeroclaw_goal::control::GoalLocalStop>();
            assert_eq!(
                local.map(|stop| stop.kind),
                phase
                    .clean()
                    .then_some(zeroclaw_goal::control::GoalLocalStopKind::ContextWindow)
            );
            assert_eq!(error.is::<GoalToolPhaseIntegrityError>(), !phase.clean());
            assert_eq!(history.len(), 2);
            assert_eq!(history[0].content, system.content);
        }
        assert_eq!(provider.responses.lock().unwrap().len(), 1);
    }

    fn phase_response(calls: Vec<ToolCall>) -> ChatResponse {
        ChatResponse {
            text: calls.is_empty().then(|| "done".to_owned()),
            tool_calls: calls,
            usage: Some(zeroclaw_api::model_provider::TokenUsage {
                input_tokens: Some(8),
                output_tokens: Some(3),
                ..Default::default()
            }),
            reasoning_content: None,
        }
    }

    /// Records the next provider input without replacing the real loop,
    /// preparation, accounting, or history owners under test.
    struct RecordingScriptedProvider {
        inner: ScriptedProvider,
        prompt: bool,
        requests: Mutex<Vec<Vec<ChatMessage>>>,
    }
    impl zeroclaw_api::attribution::Attributable for RecordingScriptedProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Attributable::role(&self.inner)
        }
        fn alias(&self) -> &str {
            zeroclaw_api::attribution::Attributable::alias(&self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for RecordingScriptedProvider {
        fn supports_native_tools(&self) -> bool {
            !self.prompt
        }
        async fn chat_with_system(
            &self,
            system_prompt: Option<&str>,
            message: &str,
            model: &str,
            temperature: Option<f64>,
        ) -> Result<String> {
            self.inner
                .chat_with_system(system_prompt, message, model, temperature)
                .await
        }
        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.requests
                .lock()
                .unwrap()
                .push(request.messages.to_vec());
            self.inner.chat(request, model, temperature).await
        }
    }

    fn recovery_response(prompt: bool, calls: Vec<ToolCall>) -> ChatResponse {
        if !prompt || calls.is_empty() {
            return phase_response(calls);
        }
        let text = calls
            .iter()
            .map(|call| {
                format!(
                    "<tool_call>{}</tool_call>",
                    serde_json::json!({
                        "name": call.name,
                        "arguments": serde_json::from_str::<serde_json::Value>(&call.arguments)
                            .unwrap(),
                    })
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut response = phase_response(Vec::new());
        response.text = Some(text);
        response
    }

    #[tokio::test]
    async fn goal_ask_user_pairs_interrupted_tail_and_finishes_without_another_request() {
        for prompt in [false, true] {
            let provider = RecordingScriptedProvider {
                inner: ScriptedProvider {
                    calls: Mutex::new(0),
                    responses: Mutex::new(vec![
                        recovery_response(
                            prompt,
                            vec![
                                tool_call("first", "before", serde_json::json!({})),
                                tool_call(
                                    "ask",
                                    "ask_user",
                                    serde_json::json!({
                                        "question": "May I amend the locked plan?",
                                        "choices": ["Amend it", "Keep it"],
                                        "channel": "elsewhere", "timeout_secs": 0,
                                    }),
                                ),
                                tool_call("last", "after", serde_json::json!({})),
                            ],
                        ),
                        phase_response(vec![]),
                    ]),
                },
                prompt,
                requests: Mutex::default(),
            };
            let before = Arc::new(AtomicUsize::new(0));
            let after = Arc::new(AtomicUsize::new(0));
            let registry = registry_with(vec![
                Box::new(CountingGoalTool {
                    name: "before",
                    calls: before.clone(),
                    pause: None,
                }),
                Box::new(crate::tools::goal_ask_user::GoalAwareAskUser(
                    crate::tools::AskUserTool::new(Default::default(), Default::default()),
                )),
                Box::new(CountingGoalTool {
                    name: "after",
                    calls: after.clone(),
                    pause: None,
                }),
            ]);
            let events = Arc::new(Mutex::new(Vec::new()));
            let hooks = lifecycle_runner(events.clone(), Vec::new());
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let cached = crate::agent::loop_::build_tool_instructions(&registry);
            let mut history = vec![
                ChatMessage::system(cached),
                ChatMessage::user("Reconcile the plans"),
            ];
            let result = zeroclaw_goal::child_fence::scope_goal_parent(scope_goal_phase_fixture(
                run_scripted_loop_observed(
                    &provider,
                    &registry,
                    &NoopObserver,
                    Some(&hooks),
                    &Default::default(),
                    "goal-ask",
                    true,
                    None,
                    &mut history,
                    0,
                    None,
                    Some(tx),
                    None,
                    None,
                    None,
                    None,
                ),
            ))
            .await
            .unwrap();
            assert_eq!(provider.requests.lock().unwrap().len(), 1);
            if prompt {
                let requests = provider.requests.lock().unwrap();
                let instructions = &requests[0][0].content;
                assert!(instructions.contains("this Goal needs authorization"));
                assert!(!instructions.contains("wait for their response"));
                assert!(history[0].content.contains("wait for their response"));
            }
            assert_eq!(before.load(Ordering::SeqCst), 1);
            assert_eq!(after.load(Ordering::SeqCst), 0);
            assert!(result.contains("May I amend the locked plan?"));
            assert!(result.contains("1. Amend it\n2. Keep it"));
            assert_eq!(history.last().unwrap().role, "assistant");
            assert_eq!(history.last().unwrap().content, result);
            let interrupted =
                crate::i18n::get_required_cli_string("turn-tool-interrupted-before-result");
            assert_eq!(
                history
                    .iter()
                    .filter(|row| row.content.contains(&interrupted))
                    .count(),
                1
            );
            if !prompt {
                let ids: Vec<_> = history.iter().filter(|row| row.role == "tool")
                    .map(|row| serde_json::from_str::<serde_json::Value>(&row.content).unwrap()["tool_call_id"].clone())
                    .collect();
                assert_eq!(ids, ["first", "ask", "last"]);
            }
            let mut starts = Vec::new();
            let mut ends = Vec::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    zeroclaw_api::agent::TurnEvent::ToolCall { id, name, args, .. } => {
                        if name == "ask_user" {
                            assert_eq!(args, serde_json::json!({}));
                        }
                        starts.push(id);
                    }
                    zeroclaw_api::agent::TurnEvent::ToolResult { id, .. } => ends.push(id),
                    _ => {}
                }
            }
            assert_eq!(starts.len(), 2);
            assert_eq!(starts, ends);
            let events = events.lock().unwrap();
            for terminal in [
                "after:before:goal-ask:0:0",
                "after:ask_user:goal-ask:0:1",
                "abandoned:after:goal-ask:0:2",
            ] {
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.as_str() == terminal)
                        .count(),
                    1
                );
            }
        }
    }

    #[tokio::test]
    async fn goal_ask_user_rejects_malformed_denied_nested_and_child_calls() {
        use crate::tools::{AskUserTool, Tool, goal_ask_user::GoalAwareAskUser};
        use zeroclaw_goal::child_fence::{pending_input, scope_goal_child, scope_goal_parent};
        let ask = GoalAwareAskUser(AskUserTool::new(Default::default(), Default::default()));
        let valid = serde_json::json!({"question":"Proceed?"});
        let ordinary = ask.execute(valid.clone()).await.unwrap();
        assert!(ordinary.error.unwrap().contains("not initialized"));
        scope_goal_parent(scope_goal_phase_fixture(async {
            assert!(ask.spec().description.contains("Goal"));
            // A composite calling the registered tool directly is not a parent dispatch.
            assert!(!ask.execute(valid.clone()).await?.success);
            scope_goal_child(Box::pin(async {
                assert!(
                    !crate::tools::goal_ask_user::direct_dispatch(ask.execute(valid.clone()))
                        .await
                        .unwrap()
                        .success
                );
            }))
            .await;
            for args in [
                serde_json::json!({}),
                serde_json::json!({"question":" "}),
                serde_json::json!({"question":"Proceed?", "choices":"no"}),
                serde_json::json!({"question":"Proceed?", "choices":["yes", 1]}),
                serde_json::json!({"question":"Proceed?", "choices":["yes", " "]}),
            ] {
                assert!(
                    !crate::tools::goal_ask_user::direct_dispatch(ask.execute(args))
                        .await?
                        .success
                );
            }
            let denied = GoalAwareAskUser(AskUserTool::new(
                Arc::new(crate::security::SecurityPolicy {
                    max_actions_per_hour: 0,
                    ..Default::default()
                }),
                Default::default(),
            ));
            assert!(
                !crate::tools::goal_ask_user::direct_dispatch(denied.execute(valid.clone()))
                    .await?
                    .success
            );
            assert!(pending_input().is_none());
            assert!(
                crate::tools::goal_ask_user::direct_dispatch(ask.execute(valid))
                    .await?
                    .success
            );
            assert!(pending_input().unwrap().choices.is_empty());
            Ok(String::new())
        }))
        .await
        .unwrap();
    }

    struct RecoveryRewrite(Arc<crate::cost::CostTracker>);

    #[async_trait::async_trait]
    impl crate::hooks::HookHandler for RecoveryRewrite {
        fn name(&self) -> &str {
            "recovery-rewrite"
        }
        async fn before_tool_call(
            &self,
            name: String,
            args: serde_json::Value,
        ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
            if name == "rewrite_echo" {
                // Model concurrent ordinary spending after the second request
                // is admitted. The next request must hit the real daily gate,
                // not a fabricated provider/accountant refusal.
                self.0
                    .record_usage(crate::cost::types::TokenUsage::new(
                        "fixture/ordinary",
                        1_000_000,
                        0,
                        0,
                        2.0,
                        0.0,
                        0.0,
                    ))
                    .unwrap();
                crate::hooks::HookResult::Continue(("echo".into(), args))
            } else {
                crate::hooks::HookResult::Continue((name, args))
            }
        }
    }

    #[tokio::test]
    async fn goal_settlement_upstream_recovery_keeps_full_rewritten_denied_and_idless_slots() {
        for prompt in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig {
                        enabled: true,
                        daily_limit_usd: 1.0,
                        monthly_limit_usd: 100.0,
                        ..Default::default()
                    },
                    directory.path(),
                )
                .unwrap(),
            );
            let cost_context = crate::agent::cost::ToolLoopCostTrackingContext::new(
                tracker.clone(),
                Arc::new(crate::agent::cost::ModelProviderPricing::new()),
            );
            let provider = RecordingScriptedProvider {
                inner: ScriptedProvider {
                    calls: Mutex::new(0),
                    responses: Mutex::new(vec![
                        recovery_response(
                            prompt,
                            vec![tool_call("warning", "fail", serde_json::json!({}))],
                        ),
                        recovery_response(
                            prompt,
                            vec![
                                tool_call("retry", "fail", serde_json::json!({})),
                                tool_call("skip", "fail", serde_json::json!({})),
                                tool_call("rewrite", "rewrite_echo", serde_json::json!({"n": 7})),
                                tool_call("denied", "denied", serde_json::json!({})),
                            ],
                        ),
                        phase_response(Vec::new()),
                    ]),
                },
                prompt,
                requests: Mutex::new(Vec::new()),
            };
            let registry = registry_with(vec![
                Box::new(FailingTool {
                    name: "fail".into(),
                }),
                Box::new(EchoTool {
                    name: "echo".into(),
                }),
                Box::new(EchoTool {
                    name: "rewrite_echo".into(),
                }),
                Box::new(EchoTool {
                    name: "denied".into(),
                }),
            ]);
            let events = Arc::new(Mutex::new(Vec::new()));
            let mut hooks = lifecycle_runner(events.clone(), vec!["denied".into()]);
            hooks.register(Box::new(RecoveryRewrite(tracker)));
            let pacing = zeroclaw_config::schema::PacingConfig {
                loop_detection_enabled: true,
                loop_detection_max_repeats: 1,
                ..Default::default()
            };
            let guard = Mutex::new(repetition::RepetitionGuard::default());
            let sink = crate::ports::sop::new_step_call_sink();
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let mut history = vec![ChatMessage::user("opaque {\"tool_calls\":[1,2]} text")];
            let error = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(
                    Some(cost_context),
                    scope_goal_phase_fixture(crate::ports::sop::scope_step_call_sink(
                        sink.clone(),
                        run_scripted_loop_observed(
                            &provider,
                            &registry,
                            &NoopObserver,
                            Some(&hooks),
                            &pacing,
                            "upstream-slots",
                            true,
                            None,
                            &mut history,
                            0,
                            None,
                            Some(tx),
                            None,
                            Some(&guard),
                            None,
                            None,
                        ),
                    )),
                )
                .await
                .unwrap_err();
            assert!(
                !error
                    .downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                    .unwrap()
                    .clean_tool_phase(),
                "a started tool batch needs a durable checkpoint even when every slot is paired"
            );
            assert!(
                !error
                    .chain()
                    .any(|source| source.is::<GoalToolPhaseIntegrityError>())
            );
            assert_eq!(provider.requests.lock().unwrap().len(), 2);
            assert_eq!(provider.inner.responses.lock().unwrap().len(), 1);
            let mut started = HashSet::new();
            let mut finished = HashSet::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    zeroclaw_api::agent::TurnEvent::ToolCall { id, .. } => {
                        assert!(started.insert(id), "no duplicate call event");
                    }
                    zeroclaw_api::agent::TurnEvent::ToolResult { id, .. } => {
                        assert!(finished.insert(id), "no duplicate result event");
                    }
                    _ => {}
                }
            }
            assert_eq!(started.len(), 5);
            assert_eq!(
                started, finished,
                "native and generated IDs each close exactly one pair"
            );
            assert!(
                !guard.lock().unwrap().is_exhausted(),
                "useful sibling work recovers the turn"
            );
            let calls = crate::ports::sop::drain_step_calls(&sink);
            assert_eq!(
                calls
                    .iter()
                    .map(|call| call.tool.as_str())
                    .collect::<Vec<_>>(),
                vec!["fail", "fail", "echo"]
            );
            let events = events.lock().unwrap();
            for terminal in [
                "abandoned:fail:upstream-slots:1:1",
                "abandoned:denied:upstream-slots:1:3",
                "after:fail:upstream-slots:1:0",
                "after:echo:upstream-slots:1:2",
            ] {
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.as_str() == terminal)
                        .count(),
                    1
                );
            }
            let original_user = "opaque {\"tool_calls\":[1,2]} text";
            let first_non_system = history
                .iter()
                .find(|message| message.role != "system")
                .expect("original user message survives system normalization");
            assert_eq!(first_non_system.role, "user");
            assert_eq!(first_non_system.content, original_user);
            assert_eq!(
                history
                    .iter()
                    .filter(|message| message.role == "user" && message.content == original_user)
                    .count(),
                1
            );
            let recovery = crate::i18n::get_required_cli_string("turn-repeated-failure-recovery");
            let success = crate::i18n::get_required_cli_string("turn-repeated-success-advisory");
            assert!(history.iter().all(|message| message.role != "system"
                && !message.content.contains(&recovery)
                && !message.content.contains(&success)));
            let requests = provider.requests.lock().unwrap();
            assert_eq!(
                requests[1]
                    .last()
                    .unwrap()
                    .content
                    .matches(&recovery)
                    .count(),
                1
            );
            let pending = guard.lock().unwrap().undelivered_advice().unwrap();
            assert!(pending.contains(&success));
            assert!(!pending.contains(&recovery));
            let skipped =
                crate::i18n::get_required_cli_string("turn-repeated-failure-retry-skipped");
            assert_eq!(
                history
                    .iter()
                    .filter(|message| message.content.contains(&skipped))
                    .count(),
                1
            );
            if !prompt {
                let ids = history.iter().filter(|message| message.role == "tool")
                    .map(|message| serde_json::from_str::<serde_json::Value>(&message.content).unwrap()["tool_call_id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>();
                assert_eq!(ids, ["warning", "retry", "skip", "rewrite", "denied"]);
            } else {
                let carriers = history
                    .iter()
                    .filter_map(|message| {
                        zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&message.content)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(carriers.len(), 2);
                let text = &carriers[1].text;
                assert!(text.find("name=\"fail\"").unwrap() < text.find(&skipped).unwrap());
                assert!(text.find(&skipped).unwrap() < text.find("name=\"echo\"").unwrap());
                assert!(
                    text.find("name=\"echo\"").unwrap() < text.find("name=\"denied\"").unwrap()
                );
            }
        }
    }

    #[tokio::test]
    async fn goal_settlement_upstream_recovery_rejects_malformed_native_batch_before_filtering() {
        for invalid_id in ["retry", " "] {
            let provider = ScriptedProvider {
                calls: Mutex::new(0),
                responses: Mutex::new(vec![
                    phase_response(vec![tool_call("warning", "fail", serde_json::json!({}))]),
                    phase_response(vec![
                        tool_call("retry", "fail", serde_json::json!({})),
                        tool_call(invalid_id, "fail", serde_json::json!({})),
                    ]),
                    phase_response(Vec::new()),
                ]),
            };
            let registry = registry_with(vec![Box::new(FailingTool {
                name: "fail".into(),
            })]);
            let events = Arc::new(Mutex::new(Vec::new()));
            let hooks = lifecycle_runner(events.clone(), Vec::new());
            let pacing = zeroclaw_config::schema::PacingConfig {
                loop_detection_enabled: true,
                loop_detection_max_repeats: 1,
                ..Default::default()
            };
            let guard = Mutex::new(repetition::RepetitionGuard::default());
            let mut history = vec![ChatMessage::user("reject malformed recovery")];
            let error = scope_goal_phase_fixture(run_scripted_loop_observed(
                &provider,
                &registry,
                &NoopObserver,
                Some(&hooks),
                &pacing,
                "upstream-invalid",
                true,
                None,
                &mut history,
                0,
                None,
                None,
                None,
                Some(&guard),
                None,
                None,
            ))
            .await
            .unwrap_err();
            assert!(error.is::<GoalToolPhaseIntegrityError>());
            assert_eq!(
                provider.responses.lock().unwrap().len(),
                1,
                "no successor request"
            );
            assert_eq!(
                *events.lock().unwrap(),
                [
                    "before:fail:upstream-invalid:0:0",
                    "after:fail:upstream-invalid:0:0",
                ],
                "no malformed slot enters preparation or dispatch"
            );
            // A later clean wrapper cannot make the native invalid phase or
            // an already-negative proof eligible for ordinary refusal recovery.
            let foreign = zeroclaw_api::turn_stop::tag(
                error,
                zeroclaw_api::turn_stop::TurnStop::fatal(
                    zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted,
                    "fixture outer refusal",
                ),
            );
            assert_eq!(
                zeroclaw_api::turn_stop::turn_stop(&foreign).map(|stop| stop.code),
                Some(zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted),
                "the foreign boundary must carry a discoverable native budget stop"
            );
            let invalid = finish_goal_tool_phase(
                Err(
                    zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(foreign, false).into(),
                ),
                true,
                Some(GoalToolPhase::Closed),
                true,
            )
            .unwrap_err();
            let proofs = invalid
                .chain()
                .filter_map(|source| {
                    source.downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                })
                .map(|proof| proof.clean_tool_phase())
                .collect::<Vec<_>>();
            assert_eq!(proofs, [false]);
            assert!(
                invalid
                    .chain()
                    .any(|source| source.is::<GoalToolPhaseIntegrityError>())
            );
        }
    }

    #[tokio::test]
    async fn goal_settlement_upstream_recovery_child_cause_precedes_guard_and_keeps_negative_proof()
    {
        for child_clean in [true, false] {
            for has_tail in [true, false] {
                let mut batch = vec![
                    tool_call("retry", "fail", serde_json::json!({})),
                    tool_call("skip", "fail", serde_json::json!({})),
                    tool_call("prefix", "echo", serde_json::json!({"n": 1})),
                    tool_call("child", "refused_child", serde_json::json!({})),
                ];
                if has_tail {
                    batch.push(tool_call("tail", "echo", serde_json::json!({"n": 2})));
                }
                let provider = ScriptedProvider {
                    calls: Mutex::new(0),
                    responses: Mutex::new(vec![
                        phase_response(vec![tool_call("warning", "fail", serde_json::json!({}))]),
                        phase_response(batch),
                        phase_response(Vec::new()),
                    ]),
                };
                let registry = registry_with(vec![
                    Box::new(FailingTool {
                        name: "fail".into(),
                    }),
                    Box::new(EchoTool {
                        name: "echo".into(),
                    }),
                    Box::new(SpendRefusalTool(child_clean)),
                ]);
                let events = Arc::new(Mutex::new(Vec::new()));
                let hooks = lifecycle_runner(events.clone(), Vec::new());
                let pacing = zeroclaw_config::schema::PacingConfig {
                    loop_detection_enabled: true,
                    loop_detection_max_repeats: 1,
                    ..Default::default()
                };
                let guard = Mutex::new(repetition::RepetitionGuard::default());
                let receipts = crate::agent::tool_receipts::ReceiptScope::with_generator(
                    crate::agent::tool_receipts::ReceiptGenerator::with_key(vec![9; 32]),
                );
                let mut history = vec![ChatMessage::user("pair filtered prefix before child stop")];
                let error = scope_goal_phase_fixture(run_scripted_loop_observed(
                    &provider,
                    &registry,
                    &NoopObserver,
                    Some(&hooks),
                    &pacing,
                    "upstream-child",
                    true,
                    None,
                    &mut history,
                    0,
                    None,
                    None,
                    None,
                    Some(&guard),
                    Some(&receipts),
                    None,
                ))
                .await
                .unwrap_err();
                assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
                assert_eq!(
                    zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                    zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
                );
                assert!(format!("{error:#}").contains("fixture child ordinary spend refusal"));
                assert_eq!(provider.responses.lock().unwrap().len(), 1);
                assert!(!guard.lock().unwrap().is_exhausted());
                assert!(
                    guard.lock().unwrap().recovery_call_hash().is_some(),
                    "even a fully completed fatal batch must not alter recovery state"
                );
                let events = events.lock().unwrap();
                for terminal in [
                    "abandoned:fail:upstream-child:1:1",
                    "after:fail:upstream-child:1:0",
                    "after:echo:upstream-child:1:2",
                    "after:refused_child:upstream-child:1:3",
                ] {
                    assert_eq!(
                        events
                            .iter()
                            .filter(|event| event.as_str() == terminal)
                            .count(),
                        1
                    );
                }
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.as_str() == "abandoned:echo:upstream-child:1:4")
                        .count(),
                    usize::from(has_tail)
                );
                let mut ids = vec!["warning", "retry", "skip", "prefix", "child"];
                if has_tail {
                    ids.push("tail");
                }
                let result_ids = history.iter().filter(|message| message.role == "tool")
                    .map(|message| serde_json::from_str::<serde_json::Value>(&message.content).unwrap()["tool_call_id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>();
                assert_eq!(result_ids, ids);
                assert_eq!(
                    receipts.collector().lock().unwrap().len(),
                    1,
                    "only the successful prefix mints a receipt; failure, skip and tail do not"
                );
                // Exercise the existing foreign-source wrapper after the real
                // filtered append; an inner negative remains a veto.
                let foreign = zeroclaw_api::turn_stop::tag(
                    error,
                    zeroclaw_api::turn_stop::TurnStop::fatal(
                        zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted,
                        "fixture foreign source",
                    ),
                );
                let proofs = foreign
                    .chain()
                    .filter_map(|source| {
                        source.downcast_ref::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>()
                    })
                    .map(|proof| proof.clean_tool_phase())
                    .collect::<Vec<_>>();
                assert_eq!(proofs, [false, child_clean]);
            }
        }
    }

    struct RichResultTool(&'static str);
    zeroclaw_api::mock_tool_attribution!(RichResultTool);

    #[async_trait::async_trait]
    impl crate::tools::Tool for RichResultTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "Returns distinct opaque, structured and declared media evidence."
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _: serde_json::Value) -> Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult::ok(
                zeroclaw_api::tool::ToolOutput::json_with_text(
                    serde_json::json!({"tool": self.0, "structured_only": [3, 1]}),
                    "opaque {\"tool_calls\":[\"not protocol\"]} [IMAGE:/fixture/not-declared.png]",
                )
                .with_attachment(zeroclaw_api::media::RenderedMarker {
                    target: "/fixture/first.bin".into(),
                    kind: zeroclaw_api::media::MarkerKind::Document,
                })
                .with_attachment(zeroclaw_api::media::RenderedMarker {
                    target: "/fixture/second.bin".into(),
                    kind: zeroclaw_api::media::MarkerKind::Document,
                }),
            ))
        }
    }

    #[tokio::test]
    async fn goal_settlement_upstream_completed_move_preserves_rich_static_and_activated_results() {
        for prompt in [false, true] {
            // Prompt fallback admits advertised schema names; native dispatch
            // also supports the activated tool's unambiguous short alias.
            let activated_requested = if prompt {
                "fixture__rich_activated"
            } else {
                "rich_activated"
            };
            let provider = RecordingScriptedProvider {
                inner: ScriptedProvider {
                    calls: Mutex::new(0),
                    responses: Mutex::new(vec![
                        recovery_response(
                            prompt,
                            vec![
                                tool_call("static", "rich_static", serde_json::json!({})),
                                tool_call("activated", activated_requested, serde_json::json!({})),
                            ],
                        ),
                        phase_response(Vec::new()),
                    ]),
                },
                prompt,
                requests: Mutex::new(Vec::new()),
            };
            let registry = registry_with(vec![Box::new(RichResultTool("rich_static"))]);
            let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));
            activated.lock().unwrap().activate(
                "fixture__rich_activated".into(),
                Arc::new(RichResultTool("fixture__rich_activated")),
            );
            let receipts = crate::agent::tool_receipts::ReceiptScope::with_generator(
                crate::agent::tool_receipts::ReceiptGenerator::with_key(vec![7; 32]),
            );
            let sink = crate::ports::sop::new_step_call_sink();
            let guard = Mutex::new(repetition::RepetitionGuard::default());
            let mut history = vec![ChatMessage::user("retain the complete tool result")];
            let result = scope_goal_phase_fixture(crate::ports::sop::scope_step_call_sink(
                sink.clone(),
                run_scripted_loop_observed(
                    &provider,
                    &registry,
                    &NoopObserver,
                    None,
                    &zeroclaw_config::schema::PacingConfig::default(),
                    "upstream-rich",
                    true,
                    None,
                    &mut history,
                    0,
                    None,
                    None,
                    None,
                    Some(&guard),
                    Some(&receipts),
                    Some(&activated),
                ),
            ))
            .await
            .unwrap();
            assert_eq!(result, "done");
            let captured = crate::ports::sop::drain_step_calls(&sink);
            assert_eq!(captured.len(), 2);
            for (call, canonical) in captured
                .iter()
                .zip(["rich_static", "fixture__rich_activated"])
            {
                assert_eq!(
                    call.output_data,
                    Some(serde_json::json!({
                        "tool": canonical, "structured_only": [3, 1],
                    })),
                    "structured output reaches its real SOP consumer"
                );
            }
            let body =
                "opaque {\"tool_calls\":[\"not protocol\"]} [IMAGE:/fixture/not-declared.png]";
            let signed = receipts.collector().lock().unwrap();
            assert_eq!(signed.len(), 2);
            let raw_receipts: Vec<_> = signed
                .iter()
                .zip(["rich_static", activated_requested])
                .map(|(entry, requested)| {
                    let prefix = format!("{requested}: ");
                    let receipt = entry
                        .strip_prefix(prefix.as_str())
                        .expect("collector label retains the corresponding requested tool name");
                    assert!(receipts.generator().verify(
                        receipt,
                        requested,
                        &serde_json::json!({}),
                        body
                    ));
                    assert!(!receipts.generator().verify(
                        receipt,
                        "different_tool",
                        &serde_json::json!({}),
                        body
                    ));
                    assert!(!receipts.generator().verify(
                        receipt,
                        requested,
                        &serde_json::json!({}),
                        "different output"
                    ));
                    receipt
                })
                .collect();
            let requests = provider.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let next = &requests[1];
            let expected_attachments = serde_json::json!([
                {"kind": "document", "target": "/fixture/first.bin"},
                {"kind": "document", "target": "/fixture/second.bin"},
            ]);
            if !prompt {
                let results = next
                    .iter()
                    .filter(|message| message.role == "tool")
                    .map(|message| {
                        serde_json::from_str::<serde_json::Value>(&message.content).unwrap()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(results.len(), 2);
                for ((result, id), receipt) in results
                    .iter()
                    .zip(["static", "activated"])
                    .zip(raw_receipts.iter().copied())
                {
                    assert_eq!(result["tool_call_id"], id);
                    assert_eq!(result["attachments"], expected_attachments);
                    let text = result["content"].as_str().unwrap();
                    assert!(text.starts_with(body));
                    assert!(text.contains(receipt));
                    assert_eq!(text, format!("{body}\n\n[receipt: {receipt}]"));
                    assert!(!text.contains("structured_only"));
                }
            } else {
                let carriers = next
                    .iter()
                    .filter_map(|message| {
                        zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&message.content)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(carriers.len(), 1);
                assert_eq!(carriers[0].attachments.len(), 4);
                assert_eq!(carriers[0].attachments[0], carriers[0].attachments[2]);
                assert_eq!(carriers[0].attachments[1], carriers[0].attachments[3]);
                assert_eq!(carriers[0].attachments[0].target, "/fixture/first.bin");
                assert_eq!(carriers[0].attachments[1].target, "/fixture/second.bin");
                assert_eq!(carriers[0].text.matches(body).count(), 2);
                assert!(!carriers[0].text.contains("structured_only"));
                for (receipt, requested) in raw_receipts
                    .iter()
                    .copied()
                    .zip(["rich_static", activated_requested])
                {
                    assert!(carriers[0].text.contains(receipt));
                    assert!(carriers[0].text.contains(&format!(
                        "<tool_result name=\"{requested}\">\n{body}\n\n[receipt: {receipt}]\n</tool_result>\n"
                    )));
                }
            }
        }
    }

    #[tokio::test]
    async fn goal_settlement_native_identity_is_checked_before_hooks_and_valid_pairing_survives() {
        for malformed in [true, false] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let hooks = lifecycle_runner(events.clone(), Vec::new());
            let provider = ScriptedProvider {
                calls: Mutex::new(0),
                responses: Mutex::new(vec![
                    phase_response(vec![
                        tool_call("a", "echo", serde_json::json!({"n": 1})),
                        tool_call(
                            if malformed { "a" } else { "b" },
                            "echo",
                            serde_json::json!({"n": 2}),
                        ),
                    ]),
                    phase_response(Vec::new()),
                ]),
            };
            let registry = registry_with(vec![Box::new(EchoTool {
                name: "echo".into(),
            })]);
            let mut history = vec![ChatMessage::user("opaque {\"tool_calls\":[1,2]} text")];
            let result = scope_goal_phase_fixture(run_scripted_loop(
                &provider,
                &registry,
                &NoopObserver,
                Some(&hooks),
                &zeroclaw_config::schema::PacingConfig::default(),
                "phase-native",
                false,
                None,
                &mut history,
            ))
            .await;
            if malformed {
                assert!(result.unwrap_err().is::<GoalToolPhaseIntegrityError>());
                assert!(
                    events.lock().unwrap().is_empty(),
                    "malformed native IDs are rejected before preparation hooks"
                );
                assert_eq!(
                    provider.responses.lock().unwrap().len(),
                    1,
                    "no successor model request"
                );
            } else {
                assert_eq!(result.unwrap(), "done");
                assert_eq!(
                    events.lock().unwrap().len(),
                    4,
                    "both real calls complete exactly one hook lifecycle"
                );
                let encoded = serde_json::to_string(&history).unwrap();
                for id in ["a", "b"] {
                    assert!(
                        history.iter().any(|message| message.role == "tool"
                            && message
                                .content
                                .contains(&format!("\"tool_call_id\":\"{id}\""))),
                        "paired native result for {id}: {encoded}"
                    );
                }
                assert_eq!(history[0].content, "opaque {\"tool_calls\":[1,2]} text");
            }
        }
    }

    #[tokio::test]
    async fn goal_settlement_prompt_idless_calls_and_hook_rewrites_keep_bound_prepared_identity() {
        struct PromptProtocolProvider<'a>(&'a ScriptedProvider);

        impl zeroclaw_api::attribution::Attributable for PromptProtocolProvider<'_> {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Attributable::role(self.0)
            }
            fn alias(&self) -> &str {
                zeroclaw_api::attribution::Attributable::alias(self.0)
            }
        }

        #[async_trait::async_trait]
        impl ModelProvider for PromptProtocolProvider<'_> {
            fn supports_native_tools(&self) -> bool {
                false
            }

            async fn chat_with_system(
                &self,
                system_prompt: Option<&str>,
                message: &str,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<String> {
                self.0
                    .chat_with_system(system_prompt, message, model, temperature)
                    .await
            }

            async fn chat(
                &self,
                request: zeroclaw_api::model_provider::ChatRequest<'_>,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<ChatResponse> {
                self.0.chat(request, model, temperature).await
            }
        }

        struct RenameEcho;
        #[async_trait::async_trait]
        impl crate::hooks::HookHandler for RenameEcho {
            fn name(&self) -> &str {
                "rename-echo"
            }
            async fn before_tool_call(
                &self,
                _: String,
                args: serde_json::Value,
            ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
                crate::hooks::HookResult::Continue(("rewritten_echo".into(), args))
            }
        }
        for prompt in [false, true] {
            let mut first = phase_response(if prompt {
                Vec::new()
            } else {
                vec![tool_call("native", "echo", serde_json::json!({"n":1}))]
            });
            if prompt {
                first.text = Some(
                    "<tool_call>{\"name\":\"echo\",\"arguments\":{\"n\":1}}</tool_call>".into(),
                );
            }
            let provider = ScriptedProvider {
                calls: Mutex::new(0),
                responses: Mutex::new(vec![first, phase_response(Vec::new())]),
            };
            let prompt_provider = PromptProtocolProvider(&provider);
            let provider_for_case: &dyn ModelProvider =
                if prompt { &prompt_provider } else { &provider };
            let registry = registry_with(vec![
                Box::new(EchoTool {
                    name: "echo".into(),
                }),
                Box::new(EchoTool {
                    name: "rewritten_echo".into(),
                }),
            ]);
            let events = Arc::new(Mutex::new(Vec::new()));
            let mut hooks = crate::hooks::HookRunner::new();
            hooks.register(Box::new(RenameEcho));
            hooks.register(Box::new(LifecycleRecorder {
                events: events.clone(),
                cancel_before_for: Vec::new(),
            }));
            let mut history = vec![ChatMessage::user("run the rewritten call")];
            let result = scope_goal_phase_fixture(run_scripted_loop_with_budget(
                provider_for_case,
                &registry,
                &NoopObserver,
                Some(&hooks),
                &zeroclaw_config::schema::PacingConfig::default(),
                "phase-prompt-rewrite",
                false,
                None,
                &mut history,
                0,
                None,
            ))
            .await
            .unwrap();
            assert_eq!(result, "done");
            assert!(provider.responses.lock().unwrap().is_empty());
            assert!(
                events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event == "after:rewritten_echo:phase-prompt-rewrite:0:0")
            );
            if prompt {
                let carriers: Vec<_> = history
                    .iter()
                    .filter(|message| message.role == "user")
                    .filter_map(|message| {
                        zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&message.content)
                    })
                    .collect();
                assert_eq!(carriers.len(), 1, "one prompt result carrier must survive");
                assert!(carriers[0].declared);
                assert!(carriers[0].attachments.is_empty());
                assert_eq!(
                    carriers[0].text,
                    "<tool_result name=\"rewritten_echo\">\n{\"n\":1}\n</tool_result>\n"
                );
                assert!(!history.iter().any(|message| message.role == "tool"));
            } else {
                assert!(
                    history
                        .iter()
                        .filter(|message| message.role == "tool")
                        .any(|message| {
                            let carrier: serde_json::Value =
                                serde_json::from_str(&message.content).unwrap();
                            let output: serde_json::Value =
                                serde_json::from_str(carrier["content"].as_str().unwrap()).unwrap();
                            output["n"] == 1
                        }),
                    "the actual rewritten tool result remains in history"
                );
            }
        }
    }

    struct SpendRefusalTool(bool);
    zeroclaw_api::mock_tool_attribution!(SpendRefusalTool);

    #[async_trait::async_trait]
    impl crate::tools::Tool for SpendRefusalTool {
        fn name(&self) -> &str {
            "refused_child"
        }
        fn description(&self) -> &str {
            "Returns an owned native refusal without a child attempt."
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn may_invoke_agent_child(&self, _: &serde_json::Value) -> bool {
            true
        }
        async fn execute(&self, _: serde_json::Value) -> Result<crate::tools::ToolResult> {
            let refusal: anyhow::Error = zeroclaw_api::turn_stop::TurnStop::fatal(
                zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted,
                "fixture child ordinary spend refusal",
            )
            .into();
            Err(
                anyhow::Error::new(zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(
                    refusal, self.0,
                ))
                .context(zeroclaw_api::tool::GoalChildOperationError),
            )
        }
    }

    #[tokio::test]
    async fn goal_settlement_child_refusal_preserves_inner_proof_and_pairs_prefix_and_tail_once() {
        use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;
        for child_clean in [true, false] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let hooks = lifecycle_runner(events.clone(), Vec::new());
            let provider = ScriptedProvider {
                calls: Mutex::new(0),
                responses: Mutex::new(vec![
                    phase_response(vec![
                        tool_call("prefix", "echo", serde_json::json!({"n": 1})),
                        tool_call("child", "refused_child", serde_json::json!({})),
                        tool_call("tail", "echo", serde_json::json!({"n": 2})),
                    ]),
                    phase_response(Vec::new()),
                ]),
            };
            let registry = registry_with(vec![
                Box::new(EchoTool {
                    name: "echo".into(),
                }),
                Box::new(SpendRefusalTool(child_clean)),
            ]);
            let mut history = vec![ChatMessage::user("run the batch")];
            let error = scope_goal_phase_fixture(run_scripted_loop(
                &provider,
                &registry,
                &NoopObserver,
                Some(&hooks),
                &zeroclaw_config::schema::PacingConfig::default(),
                "phase-child",
                true,
                None,
                &mut history,
            ))
            .await
            .unwrap_err();
            assert_eq!(
                zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
            );
            let proofs: Vec<_> = error
                .chain()
                .filter_map(|source| source.downcast_ref::<GoalOrdinarySpendRefusal>())
                .map(GoalOrdinarySpendRefusal::clean_tool_phase)
                .collect();
            assert_eq!(proofs, [false, child_clean]);
            assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
            assert_eq!(provider.responses.lock().unwrap().len(), 1);
            assert_eq!(
                *events.lock().unwrap(),
                vec![
                    "before:echo:phase-child:0:0",
                    "before:refused_child:phase-child:0:1",
                    "before:echo:phase-child:0:2",
                    "after:echo:phase-child:0:0",
                    "after:refused_child:phase-child:0:1",
                    "abandoned:echo:phase-child:0:2",
                ]
            );
            for id in ["prefix", "child", "tail"] {
                assert_eq!(
                    history
                        .iter()
                        .filter(|message| message.role == "tool"
                            && message
                                .content
                                .contains(&format!("\"tool_call_id\":\"{id}\"")))
                        .count(),
                    1
                );
            }
        }
    }

    struct PartialStreamProvider {
        cancel: Option<CancellationToken>,
        visible: bool,
        stream_calls: std::sync::atomic::AtomicUsize,
        non_stream_calls: std::sync::atomic::AtomicUsize,
    }

    impl zeroclaw_api::attribution::Attributable for PartialStreamProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "partial-stream"
        }
    }
    #[async_trait::async_trait]
    impl ModelProvider for PartialStreamProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            self.non_stream_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("unexpected replay".into())
        }
        async fn chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.non_stream_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(text_response())
        }
        fn supports_streaming(&self) -> bool {
            true
        }
        fn stream_chat(
            &self,
            _: zeroclaw_api::model_provider::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
            _: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
        > {
            use futures_util::StreamExt;
            use zeroclaw_api::model_provider::{StreamChunk, StreamEvent};
            self.stream_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if !self.visible {
                let cancellation = self.cancel.clone().unwrap();
                return Box::pin(futures_util::stream::once(async move {
                    cancellation.cancel();
                    std::future::pending::<zeroclaw_providers::traits::StreamResult<StreamEvent>>()
                        .await
                }));
            }
            let first = futures_util::stream::iter(vec![Ok(StreamEvent::TextDelta(
                StreamChunk::delta("visible partial"),
            ))]);
            if self.cancel.is_some() {
                Box::pin(first.chain(futures_util::stream::pending()))
            } else {
                Box::pin(first.chain(futures_util::stream::iter(vec![Err(
                    zeroclaw_providers::traits::StreamError::ModelProvider(
                        "503 Service Unavailable".into(),
                    ),
                )])))
            }
        }
    }

    #[tokio::test]
    async fn settlement_failures_preserve_real_stream_partial_and_cancel_without_replay() {
        use std::sync::atomic::Ordering;
        for storage in [false, true] {
            for (cancel, visible) in [(false, true), (true, true), (true, false)] {
                let token = CancellationToken::new();
                let provider = PartialStreamProvider {
                    cancel: cancel.then(|| token.clone()),
                    visible,
                    stream_calls: 0.into(),
                    non_stream_calls: 0.into(),
                };
                let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                    Arc::new(SettlementFailure(storage));
                let tools = registry_with(Vec::new());
                let pacing = zeroclaw_config::schema::PacingConfig::default();
                let (tx, mut rx) = tokio::sync::mpsc::channel(32);
                let mut observer = {
                    let token = token.clone();
                    zeroclaw_spawn::spawn!(async move {
                        let mut seen = Vec::new();
                        while let Some(event) = rx.recv().await {
                            let is_chunk =
                                matches!(event, zeroclaw_api::agent::TurnEvent::Chunk { .. });
                            seen.push(event);
                            if is_chunk && cancel {
                                token.cancel();
                            }
                        }
                        seen
                    })
                };
                // The observer cancels only after the visible chunk was received.
                let mut history = vec![ChatMessage::user("start")];
                let mut new_messages = Vec::new();
                let run_result = tokio::time::timeout(
                    Duration::from_secs(5),
                    zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING.scope(
                        Some(accountant),
                        async {
                            run_scripted_loop_observed(
                                &provider,
                                &tools,
                                &NoopObserver,
                                None,
                                &pacing,
                                "partial-failure",
                                false,
                                cancel.then(|| token.clone()),
                                &mut history,
                                0,
                                None,
                                Some(tx.clone()),
                                Some(&mut new_messages),
                                None,
                                None,
                                None,
                            )
                            .await
                        },
                    ),
                )
                .await;
                if run_result.is_err() {
                    token.cancel();
                    observer.abort();
                }
                drop(tx);
                // Even a failed observation must not leave its receiver task alive.
                let observed =
                    match tokio::time::timeout(Duration::from_secs(5), &mut observer).await {
                        Ok(observed) => observed,
                        Err(error) => {
                            observer.abort();
                            let _ = observer.await;
                            panic!("partial observer did not finish: {error}");
                        }
                    };
                let error = run_result
                    .expect("partial loop must finish within fixture bound")
                    .unwrap_err();
                let observed = observed.expect("partial observer must finish without panic");
                assert_eq!(provider.stream_calls.load(Ordering::SeqCst), 1);
                assert_eq!(provider.non_stream_calls.load(Ordering::SeqCst), 0);
                assert!(format!("{error:#}").contains(if storage {
                    "fixture storage failure"
                } else {
                    "secondary settlement failure"
                }));
                assert_eq!(
                    error
                        .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                        .is_some(),
                    !storage
                );
                if cancel {
                    assert!(!super::outcome::is_tool_loop_cancelled(&error));
                    assert!(error.chain().any(|cause| cause.is::<ToolLoopCancelled>()));
                }
                if visible && !cancel {
                    assert!(
                        error
                            .chain()
                            .any(|cause| cause.is::<super::outcome::StreamInterruptedAfterOutput>())
                    );
                }
                if visible && cancel {
                    assert!(
                        error
                            .chain()
                            .any(|cause| cause.is::<super::outcome::StreamCancelledAfterOutput>())
                    );
                }
                let marker = crate::i18n::get_required_cli_string(if cancel {
                    "turn-interrupted-by-user"
                } else {
                    "turn-stream-interrupted"
                });
                let expected = format!("visible partial\n\n{marker}");
                let partials: Vec<_> = history
                    .iter()
                    .filter(|m| m.role == "assistant")
                    .map(|m| m.content.as_str())
                    .collect();
                let new_partials: Vec<_> = new_messages
                    .iter()
                    .filter(|m| m.role == "assistant")
                    .map(|m| m.content.as_str())
                    .collect();
                if visible {
                    assert_eq!(partials, vec![expected.as_str()]);
                    assert_eq!(new_partials, partials);
                } else {
                    assert!(partials.is_empty());
                    assert!(new_partials.is_empty());
                }
                let chunks = observed
                    .into_iter()
                    .filter_map(|event| {
                        if let zeroclaw_api::agent::TurnEvent::Chunk { delta } = event {
                            Some(delta)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>();
                if visible {
                    assert_eq!(chunks, vec!["visible partial"]);
                } else {
                    assert!(chunks.is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn failed_settlement_prevents_overflow_recovery_and_another_provider_call() {
        let provider = ImageRecoveryProvider {
            requests: Mutex::new(Vec::new()),
            error_message: "maximum context length exceeded",
        };
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("old user"),
            ChatMessage::assistant("old answer"),
            ChatMessage::user("latest"),
        ];
        let before: Vec<_> = history
            .iter()
            .map(|message| message.content.clone())
            .collect();
        let tools = registry_with(Vec::new());
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(SettlementFailure(false));
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(Some(accountant), async {
                run_scripted_loop_with_budget(
                    &provider,
                    &tools,
                    &NoopObserver,
                    None,
                    &pacing,
                    "overflow-failure",
                    false,
                    None,
                    &mut history,
                    0,
                    None,
                )
                .await
                .unwrap_err()
            })
            .await;
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
        assert_eq!(
            history
                .iter()
                .map(|message| message.content.clone())
                .collect::<Vec<_>>(),
            before
        );
        assert!(
            error
                .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                .is_some()
        );
        let text = format!("{error:#}");
        assert!(text.contains("maximum context length exceeded"));
        assert!(text.contains("secondary settlement failure"));
    }

    #[tokio::test]
    async fn ordinary_unscoped_turn_preserves_overflow_recovery() {
        let provider = ImageRecoveryProvider {
            requests: Mutex::new(Vec::new()),
            error_message: "maximum context length exceeded",
        };
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("old context ".repeat(1000)),
            ChatMessage::assistant("old answer"),
            ChatMessage::user("latest"),
        ];
        let tools = registry_with(Vec::new());
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        // A failed physical attempt is Unknown under Goal policy, even if it
        // reports usage. The valid recovery control is the ordinary unscoped turn.
        let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(None, async {
                run_scripted_loop_with_budget(
                    &provider,
                    &tools,
                    &NoopObserver,
                    None,
                    &pacing,
                    "overflow-complete",
                    false,
                    None,
                    &mut history,
                    0,
                    None,
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(result, "done");
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .iter()
                .any(|message| message.content.contains("old context"))
        );
        assert!(
            requests[1]
                .iter()
                .all(|message| !message.content.contains("old context"))
        );
    }

    #[tokio::test]
    async fn malformed_protocol_stops_before_feedback_on_failed_settlement() {
        use crate::agent::history_trim::{
            TOOL_CALL_NOT_EXECUTED_PREFIX, TOOL_CALL_PARSE_ERROR_PREFIX,
        };
        for (payload, expected) in [
            (
                r#"<tool_call>{"name":"shell","arguments":{"command":"pwd"}</tool_call>"#,
                TOOL_CALL_PARSE_ERROR_PREFIX,
            ),
            (
                r#"Running: {"tool_calls":[{"name":"shell","arguments":{"command":"pwd"}}]} All done."#,
                TOOL_CALL_NOT_EXECUTED_PREFIX,
            ),
        ] {
            for (goal, failed) in [(true, true), (true, false), (false, false)] {
                let mut follow_up = text_response();
                follow_up.usage = Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(8),
                    output_tokens: Some(3),
                    ..Default::default()
                });
                let provider = ScriptedProvider {
                    calls: Mutex::new(0),
                    responses: Mutex::new(vec![
                        ChatResponse {
                            text: Some(payload.into()),
                            tool_calls: vec![],
                            usage: Some(zeroclaw_providers::traits::TokenUsage {
                                input_tokens: Some(8),
                                output_tokens: Some(3),
                                ..Default::default()
                            }),
                            reasoning_content: None,
                        },
                        follow_up,
                    ]),
                };
                let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                    if failed {
                        Arc::new(SettlementFailure(false))
                    } else {
                        Arc::new(CompleteSettlement)
                    };
                let tools = registry_with(vec![Box::new(EchoTool {
                    name: "shell".into(),
                })]);
                let pacing = zeroclaw_config::schema::PacingConfig::default();
                let mut history = vec![ChatMessage::user("start")];
                let mut checkpoint_rows = Vec::new();
                let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .scope(goal.then_some(accountant), async {
                        run_scripted_loop_observed(
                            &provider,
                            &tools,
                            &NoopObserver,
                            None,
                            &pacing,
                            "parse-settlement",
                            false,
                            None,
                            &mut history,
                            0,
                            None,
                            None,
                            Some(&mut checkpoint_rows),
                            None,
                            None,
                            None,
                        )
                        .await
                    })
                    .await;
                if failed {
                    let error = result.unwrap_err();
                    assert!(
                        error
                            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                            .is_some()
                    );
                    assert_eq!(provider.responses.lock().unwrap().len(), 1);
                    assert!(!history.iter().any(|message| {
                        message.content.contains(TOOL_CALL_PARSE_ERROR_PREFIX)
                            || message.content.contains(TOOL_CALL_NOT_EXECUTED_PREFIX)
                    }));
                    assert!(checkpoint_rows.is_empty());
                } else {
                    assert_eq!(result.unwrap(), "done");
                    assert!(provider.responses.lock().unwrap().is_empty());
                    assert!(
                        history
                            .iter()
                            .any(|message| message.content.starts_with(expected)),
                        "{expected}: {history:?}"
                    );
                    assert_eq!(
                        checkpoint_rows.iter().any(|message| {
                            message.role == "user" && message.content.starts_with(expected)
                        }),
                        !goal,
                        "transient parser feedback stays in the live Goal prompt, not its checkpoint"
                    );
                    assert!(checkpoint_rows.iter().any(|row| row.content == "done"));
                }
            }
        }
    }

    #[tokio::test]
    async fn image_recovery_does_not_restore_pre_dispatch_trimmed_history() {
        let provider = ImageRecoveryProvider {
            requests: Mutex::new(Vec::new()),
            error_message: "rejected request",
        };
        let retained_user = "inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]";
        let mut history = vec![
            ChatMessage::system("You are helpful."),
            ChatMessage::user(format!("discarded-old-turn {}", "old ".repeat(10_000))),
            ChatMessage::assistant("old answer"),
            ChatMessage::user(retained_user),
        ];
        let mut cache = zeroclaw_providers::multimodal::LocalImageCache::new();
        let mut provider_state = ProviderImageState::default();
        let result = run_scripted_loop_with_budget(
            &provider,
            &registry_with(Vec::new()),
            &NoopObserver,
            None,
            &zeroclaw_config::schema::PacingConfig::default(),
            "trim-image-recovery",
            false,
            None,
            &mut history,
            // Fit the retained image, prompt framing and trim breadcrumb.
            crate::agent::history::IMAGE_TOKEN_ESTIMATE + 1_000,
            Some(ToolLoopImageState {
                cache: &mut cache,
                provider_state: &mut provider_state,
            }),
        )
        .await
        .expect("trimmed request recovers without the image");

        let notice = crate::i18n::get_required_cli_string_with_args(
            "turn-provider-images-quarantined",
            &[("count", "1"), ("count_plural", "one")],
        );
        assert_eq!(result, format!("{notice}\n\ndone"));
        let requests = provider.requests.lock().expect("request lock");
        assert_eq!(requests.len(), 2);
        for messages in requests.iter() {
            assert!(
                messages
                    .iter()
                    .all(|m| !m.content.contains("discarded-old-turn"))
            );
        }
        assert_eq!(
            zeroclaw_providers::multimodal::provider_image_ids(&requests[0]).len(),
            1
        );
        assert!(zeroclaw_providers::multimodal::provider_image_ids(&requests[1]).is_empty());
        assert!(
            history
                .iter()
                .all(|m| !m.content.contains("discarded-old-turn"))
        );
        assert!(
            history
                .iter()
                .any(|m| m.role == "user" && m.content == retained_user)
        );
    }

    #[tokio::test]
    async fn image_recovery_requires_caller_owned_state() {
        for owned in [false, true] {
            let provider = ImageRecoveryProvider {
                requests: Mutex::new(Vec::new()),
                error_message: "rejected request",
            };
            let user = "inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]";
            let mut history = vec![
                ChatMessage::system("You are helpful."),
                ChatMessage::user(user),
            ];
            let mut cache = zeroclaw_providers::multimodal::LocalImageCache::new();
            let mut provider_state = ProviderImageState::default();
            let registry = registry_with(Vec::new());
            let result = run_scripted_loop_with_budget(
                &provider,
                &registry,
                &NoopObserver,
                None,
                &zeroclaw_config::schema::PacingConfig::default(),
                "image-state-owner",
                false,
                None,
                &mut history,
                0,
                owned.then_some(ToolLoopImageState {
                    cache: &mut cache,
                    provider_state: &mut provider_state,
                }),
            )
            .await;
            let requests = provider.requests.lock().expect("request lock");
            assert_eq!(requests.len(), if owned { 2 } else { 1 });
            assert_eq!(
                zeroclaw_providers::multimodal::provider_image_ids(&requests[0]).len(),
                1
            );
            if owned {
                assert!(
                    zeroclaw_providers::multimodal::provider_image_ids(&requests[1]).is_empty()
                );
                let notice = crate::i18n::get_required_cli_string_with_args(
                    "turn-provider-images-quarantined",
                    &[("count", "1"), ("count_plural", "one")],
                );
                assert_eq!(
                    result.expect("owned recovery succeeds"),
                    format!("{notice}\n\ndone")
                );
            } else {
                let error = result.expect_err("stateless callers keep the original error");
                assert!(error.to_string().contains("rejected request"));
            }
            assert!(
                history
                    .iter()
                    .any(|message| message.role == "user" && message.content == user)
            );
            assert!(
                history
                    .iter()
                    .filter(|message| message.role == "assistant")
                    .all(|message| message.content == "done")
            );
        }
    }

    #[tokio::test]
    async fn image_recovery_leaves_context_overflow_to_history_trimming() {
        let provider = ImageRecoveryProvider {
            requests: Mutex::new(Vec::new()),
            error_message: "prompt is too long",
        };
        let user = "inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]";
        let mut history = vec![
            ChatMessage::system("You are helpful."),
            ChatMessage::user(format!("old-context {}", "old ".repeat(10_000))),
            ChatMessage::assistant("old answer"),
            ChatMessage::user(user),
        ];
        let mut cache = zeroclaw_providers::multimodal::LocalImageCache::new();
        let mut provider_state = ProviderImageState::default();
        let registry = registry_with(Vec::new());
        let result = run_scripted_loop_with_budget(
            &provider,
            &registry,
            &NoopObserver,
            None,
            &zeroclaw_config::schema::PacingConfig::default(),
            "image-context-overflow",
            false,
            None,
            &mut history,
            0,
            Some(ToolLoopImageState {
                cache: &mut cache,
                provider_state: &mut provider_state,
            }),
        )
        .await
        .expect("trimmed request succeeds with its image");
        assert_eq!(result, "done");
        let requests = provider.requests.lock().expect("request lock");
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .iter()
                .any(|message| message.content.contains("old-context"))
        );
        assert!(
            requests[1]
                .iter()
                .all(|message| !message.content.contains("old-context"))
        );
        let image_ids = zeroclaw_providers::multimodal::provider_image_ids(&requests[0]);
        assert_eq!(image_ids.len(), 1);
        assert_eq!(
            zeroclaw_providers::multimodal::provider_image_ids(&requests[1]),
            image_ids
        );
        let route = ProviderImageState::route("scripted", "scripted-model");
        assert!(provider_state.quarantined(&route).is_empty());
        assert!(
            history
                .iter()
                .any(|message| message.role == "user" && message.content == user)
        );
    }

    #[tokio::test]
    async fn a_loop_note_survives_request_hooks_with_and_without_a_trim() {
        use crate::hooks::{HookHandler, HookResult, HookRunner};

        struct Recording(ScriptedProvider, Mutex<Vec<Vec<ChatMessage>>>);

        impl zeroclaw_api::attribution::Attributable for Recording {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Attributable::role(&self.0)
            }
            fn alias(&self) -> &str {
                "Recording"
            }
        }

        #[async_trait::async_trait]
        impl ModelProvider for Recording {
            fn supports_native_tools(&self) -> bool {
                true
            }
            async fn chat_with_system(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
                _: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("done".into())
            }
            async fn chat(
                &self,
                request: zeroclaw_api::model_provider::ChatRequest<'_>,
                model: &str,
                temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                self.1.lock().unwrap().push(request.messages.to_vec());
                self.0.chat(request, model, temperature).await
            }
        }

        const LIMIT: usize = 64;

        #[derive(Clone, Copy, Debug)]
        enum Hook {
            CapResults,
            AddUser,
            AddSystem,
            AddAssistant,
        }

        #[async_trait::async_trait]
        impl HookHandler for Hook {
            fn name(&self) -> &str {
                "request-hook"
            }
            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                match self {
                    Hook::CapResults => {
                        // Drop whatever follows the final summary prompt, too.
                        let end = crate::agent::history_trim::MAX_ITERATION_SUMMARY_PROMPT_SUFFIX;
                        for message in messages.iter_mut().filter(|m| m.role == "user") {
                            if let Some(at) = message.content.find(end) {
                                message.content.truncate(at + end.len());
                            }
                        }
                        for message in messages.iter_mut().filter(|m| m.role == "tool") {
                            let mut result: serde_json::Value =
                                serde_json::from_str(&message.content).unwrap();
                            let text = result["content"].as_str().unwrap();
                            if text.len() > LIMIT {
                                result["content"] = text[..LIMIT].into();
                                message.content = result.to_string();
                            }
                        }
                    }
                    Hook::AddUser => messages.push(ChatMessage::user("hook context")),
                    Hook::AddSystem => messages.push(ChatMessage::system("hook context")),
                    Hook::AddAssistant => messages.push(ChatMessage::assistant("hook context")),
                }
                HookResult::Continue(())
            }
        }

        // Each result is exactly as long as the hook allows. The loop adds the
        // channel to the arguments the tool echoes.
        let result =
            |text: String| serde_json::json!({ "channel": "cli", "text": text }).to_string();
        let text = "x".repeat(LIMIT - result(String::new()).len());
        let args = serde_json::json!({ "text": text }).to_string();
        let registry = registry_with(vec![Box::new(EchoTool {
            name: "poll".into(),
        })]);
        let specs: Vec<_> = registry.iter().map(|tool| tool.spec()).collect();
        let schema_tokens = crate::agent::history::estimate_tool_schema_tokens(&specs);
        // Two rounds end in an ordinary request with the note, three in the final
        // summary, where the summary prompt carries it.
        for (hook, rounds, carrier) in [
            (Hook::CapResults, 2, "tool"),
            (Hook::AddUser, 2, "tool"),
            (Hook::AddSystem, 2, "tool"),
            (Hook::AddAssistant, 2, "tool"),
            (Hook::CapResults, 3, "user"),
            (Hook::AddUser, 3, "user"),
            (Hook::AddSystem, 3, "user"),
            (Hook::AddAssistant, 3, "user"),
        ] {
            let pacing = zeroclaw_config::schema::PacingConfig {
                loop_detection_max_repeats: rounds,
                ..Default::default()
            };
            let mut budget = 0;
            for trims in [false, true] {
                let mut runner = HookRunner::new();
                runner.register(Box::new(hook));
                let call = |n: usize| ChatResponse {
                    tool_calls: vec![zeroclaw_api::model_provider::ToolCall {
                        id: format!("c{n}"),
                        name: "poll".into(),
                        arguments: args.clone(),
                        extra_content: None,
                    }],
                    text: None,
                    ..text_response()
                };
                let provider = Recording(
                    ScriptedProvider {
                        responses: Mutex::new((0..rounds).map(call).collect()),
                        calls: Mutex::new(0),
                    },
                    Mutex::default(),
                );
                let mut history = vec![
                    ChatMessage::system("system"),
                    // What a turn that reached its limit leaves behind. The
                    // final summary below asks with the same words.
                    ChatMessage::user(format!(
                        "{}{}",
                        max_iter::CompletionLimit::LocalIterations(3).explanation(),
                        crate::agent::history_trim::MAX_ITERATION_SUMMARY_PROMPT_SUFFIX
                    )),
                    ChatMessage::assistant("old turn ".repeat(40)),
                    ChatMessage::user("poll it"),
                ];
                run_scripted_loop_with_budget(
                    &provider,
                    &registry,
                    &NoopObserver,
                    Some(&runner),
                    &pacing,
                    "turn-hook-loop-note",
                    false,
                    None,
                    &mut history,
                    budget,
                    None,
                )
                .await
                .unwrap_or_else(|error| {
                    panic!("{hook:?}, rounds {rounds}, trims {trims}: {error}")
                });

                let requests = provider.1.into_inner().unwrap();
                assert_eq!(requests.len(), rounds + 1);
                let last = &requests[rounds];
                let noted: Vec<_> = last
                    .iter()
                    .filter(|m| m.content.contains("Loop detection"))
                    .collect();
                assert_eq!(
                    noted.len(),
                    1,
                    "{hook:?}, rounds {rounds}, trims {trims}: {last:?}"
                );
                assert_eq!(
                    noted[0].role, carrier,
                    "{hook:?}, rounds {rounds}, trims {trims}"
                );
                let whole = serde_json::json!(result(text.clone())).to_string();
                let whole = whole.trim_end_matches('"');
                assert_eq!(
                    last.iter().filter(|m| m.content.contains(whole)).count(),
                    rounds,
                    "{hook:?}: the hook had nothing to cut"
                );
                assert_eq!(
                    last.iter().any(|m| m.content.contains("old turn")),
                    !trims,
                    "{hook:?}: only the tight budget drops the older turn"
                );
                assert!(!format!("{history:?}").contains("Loop detection"));
                // One token short of the request that was just sent in full.
                // The final summary is sent without tools.
                let schema_tokens = if rounds == 2 { schema_tokens } else { 0 };
                budget = crate::agent::history::estimate_history_tokens(last) + schema_tokens - 1;
            }
        }
    }

    #[tokio::test]
    async fn hook_insertion_before_history_fails_the_turn_instead_of_desyncing_trim() {
        // A `before_llm_call` hook that inserts a message near the front of
        // the request shifts every later message by one position. The
        // pre-dispatch budget gate's "everything past the original prepared
        // length is a hook-appended suffix" shortcut would otherwise
        // misclassify the original final user message as the hook's
        // addition, letting a whole-turn drop retain a message the durable
        // history says was dropped (or the reverse). With no safe way to
        // reconstruct the correct request without re-invoking the hook
        // (breaking its exactly-once contract), the turn must fail
        // explicitly instead of dispatching a desynchronized request.
        use crate::hooks::{HookHandler, HookResult, HookRunner};
        use async_trait::async_trait;

        struct InsertNearFrontHook;

        #[async_trait]
        impl HookHandler for InsertNearFrontHook {
            fn name(&self) -> &str {
                "insert-near-front"
            }
            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                // Insert right after the leading system prompt, so nothing
                // this hook adds lands at the tail of the vector.
                messages.insert(1, ChatMessage::system("z".repeat(2000)));
                HookResult::Continue(())
            }
        }

        let mut runner = HookRunner::new();
        runner.register(Box::new(InsertNearFrontHook));

        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("turn0".to_string()),
            ChatMessage::assistant("a0".to_string()),
            ChatMessage::user("turn1".to_string()),
            ChatMessage::assistant("a1".to_string()),
            ChatMessage::user("turn2".to_string()),
        ];

        // Comfortably above the raw (pre-hook) history estimate, so the
        // iteration-0 preflight trim is a no-op and every turn above is
        // still present when the pre-dispatch gate below runs. The hook's
        // large insertion is what pushes the actual dispatched population
        // over this budget, forcing that gate to drop a whole turn.
        //
        // The fail-closed system-floor gate measures the post-hook request,
        // so the budget must also clear the hook-inflated system floor —
        // otherwise the turn fails with the budget refusal before the
        // pre-dispatch gate runs and the structural-mutation check below is
        // never reached.
        let post_hook_system_floor = crate::agent::history::estimate_system_floor_tokens(&[
            ChatMessage::system("system"),
            ChatMessage::system("z".repeat(2000)),
        ]);
        let budget = post_hook_system_floor + 14;

        let provider = ScriptedProvider {
            responses: Mutex::new(vec![text_response()]),
            calls: Mutex::new(0),
        };
        let registry = registry_with(Vec::new());
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();

        let result = run_scripted_loop_with_budget(
            &provider,
            &registry,
            &observer,
            Some(&runner),
            &pacing,
            "turn-hook-insert",
            false,
            None,
            &mut history,
            budget,
            None,
        )
        .await;

        let error = result.expect_err(
            "a structural hook mutation must fail the turn rather than dispatch a request \
             whose retained content no longer matches the durable, trimmed history",
        );
        assert_eq!(
            error.to_string(),
            crate::i18n::get_required_cli_string("turn-context-hook-mutation-unsafe-error")
        );
    }

    #[tokio::test]
    async fn system_floor_refusal_fails_closed_when_operator_budget_is_binding() {
        // The non-droppable system floor (~1,007 tokens) meets the operator
        // budget while staying far under model capacity, so the turn must be
        // refused before any provider call with the typed budget error — the
        // model-capacity floor path below cannot produce that refusal because
        // the request fits the window.
        let mut history = vec![
            ChatMessage::system(format!("text prompt {}", "s".repeat(4000))),
            ChatMessage::user("x".repeat(20_000)),
        ];
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![]),
            calls: Mutex::new(0),
        };
        let registry = registry_with(Vec::new());
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();

        let result = run_scripted_loop_with_budget(
            &provider,
            &registry,
            &observer,
            None,
            &pacing,
            "floor-budget-refusal",
            false,
            None,
            &mut history,
            1_000,
            None,
        )
        .await;

        let error = result
            .expect_err("a system floor at the operator budget must fail closed before dispatch");
        let refusal = error
            .chain()
            .find_map(|source| source.downcast_ref::<SystemPromptFloorExceedsBudget>())
            .expect("the refusal must keep its typed budget cause");
        assert_eq!(refusal.context_token_budget, 1_000);
        assert!(
            refusal.system_floor_tokens >= 1_000,
            "the refusal must report the measured floor, got {}",
            refusal.system_floor_tokens
        );
    }

    #[tokio::test]
    async fn system_floor_gate_counts_native_tool_schemas_and_refuses_before_dispatch() {
        // Reviewer repro: the system prompt alone fits the budget and the
        // tool schemas alone fit the budget, but their SUM meets the budget —
        // both ride in the same provider request and no history trim can
        // remove either one. The legacy system-only measurement dispatched
        // exactly this shape.
        let mut history = vec![
            ChatMessage::system("compact system prompt".to_string()),
            ChatMessage::user("hello".to_string()),
        ];
        let (schema_tokens, registry) = heavy_schema_registry(6, 6_000);
        let system_floor = crate::agent::history::estimate_system_floor_tokens(&history);
        assert!(
            schema_tokens > 0,
            "the heavy registry must contribute a native schema share"
        );
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![]),
            calls: Mutex::new(0),
        };
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();

        // The budget sits exactly at the combined floor, below the 32,000
        // model-window stub, so the operator budget (not capacity) binds.
        let budget = system_floor + schema_tokens;
        let result = run_scripted_loop_with_budget(
            &provider,
            &registry,
            &observer,
            None,
            &pacing,
            "floor-tool-schemas-refusal",
            false,
            None,
            &mut history,
            budget,
            None,
        )
        .await;

        let error = result.expect_err(
            "a floor of system messages plus native tool schemas at the budget \
             must fail closed before dispatch",
        );
        let refusal = error
            .chain()
            .find_map(|source| source.downcast_ref::<SystemPromptFloorExceedsBudget>())
            .expect("the refusal must keep its typed budget cause");
        assert_eq!(refusal.context_token_budget, budget);
        let known_minimum = system_floor + schema_tokens;
        assert!(
            refusal.system_floor_tokens >= known_minimum,
            "the measured floor ({}) must include the native tool schema tokens \
             on top of the system messages (known minimum: {known_minimum}, \
             system floor alone: {system_floor})",
            refusal.system_floor_tokens,
        );
        assert_eq!(
            *provider.calls.lock().expect("call count lock"),
            0,
            "the budget refusal must stop the turn before any provider dispatch"
        );
    }

    #[tokio::test]
    async fn system_floor_gate_dispatches_when_floor_with_schemas_fits_budget() {
        // The same heavy-schema shape dispatches once the budget clears the
        // whole non-droppable floor: the gate is a fail-closed stop, not a
        // penalty on requests that fit.
        let mut history = vec![
            ChatMessage::system("compact system prompt".to_string()),
            ChatMessage::user("hello".to_string()),
        ];
        let (schema_tokens, registry) = heavy_schema_registry(6, 6_000);
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![text_response()]),
            calls: Mutex::new(0),
        };
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();

        let budget = crate::agent::history::estimate_history_tokens(&history) + schema_tokens + 128;
        run_scripted_loop_with_budget(
            &provider,
            &registry,
            &observer,
            None,
            &pacing,
            "floor-tool-schemas-dispatch",
            false,
            None,
            &mut history,
            budget,
            None,
        )
        .await
        .expect("a request whose floor fits the budget must dispatch");
        assert_eq!(
            *provider.calls.lock().expect("call count lock"),
            1,
            "the turn must reach the provider exactly once"
        );
    }

    #[tokio::test]
    async fn system_floor_gate_opt_out_zero_budget_dispatches_heavy_schemas() {
        // A zero budget is the explicit proactive-trimming disable sentinel:
        // it must never hard-stop, even when the combined floor would meet a
        // nonzero budget. Capacity is the only remaining bound and the heavy
        // schema share fits the model-window stub.
        let mut history = vec![
            ChatMessage::system("compact system prompt".to_string()),
            ChatMessage::user("hello".to_string()),
        ];
        let (schema_tokens, registry) = heavy_schema_registry(6, 6_000);
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![text_response()]),
            calls: Mutex::new(0),
        };
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();

        run_scripted_loop_with_budget(
            &provider,
            &registry,
            &observer,
            None,
            &pacing,
            "floor-tool-schemas-zero-budget",
            false,
            None,
            &mut history,
            0,
            None,
        )
        .await
        .expect("a zero budget must keep dispatching regardless of the floor");
        assert_eq!(
            *provider.calls.lock().expect("call count lock"),
            1,
            "the opt-out budget must not block the provider call"
        );
        assert!(
            schema_tokens > 0,
            "the scenario must actually carry a native schema share"
        );
    }

    #[tokio::test]
    async fn completed_batch_pairs_before_with_after_and_never_abandons() {
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = lifecycle_runner(Arc::clone(&events), Vec::new());
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![ChatResponse {
                text: None,
                tool_calls: vec![
                    tool_call("call-a", "echo_first", serde_json::json!({"n": 1})),
                    tool_call("call-b", "echo_second", serde_json::json!({"n": 2})),
                ],
                usage: None,
                reasoning_content: None,
            }]),
            calls: Mutex::new(0),
        };
        let registry = registry_with(vec![
            Box::new(EchoTool {
                name: "echo_first".to_string(),
            }),
            Box::new(EchoTool {
                name: "echo_second".to_string(),
            }),
        ]);
        let mut history = vec![ChatMessage::user("run the tools".to_string())];

        run_scripted_loop(
            &provider,
            &registry,
            &observer,
            Some(&runner),
            &pacing,
            "turn-ok",
            false,
            None,
            &mut history,
        )
        .await
        .expect("the scripted turn completes");

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:echo_first:turn-ok:0:0".to_string(),
                "before:echo_second:turn-ok:0:1".to_string(),
                "after:echo_first:turn-ok:0:0".to_string(),
                "after:echo_second:turn-ok:0:1".to_string(),
            ],
            "each completed call pairs its before hook with exactly one after hook and is never abandoned"
        );
    }

    #[tokio::test]
    async fn failed_tool_outcome_reaches_after_not_abandonment() {
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = lifecycle_runner(Arc::clone(&events), Vec::new());
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![ChatResponse {
                text: None,
                tool_calls: vec![tool_call(
                    "call-1",
                    "failing_tool",
                    serde_json::json!({"n": 1}),
                )],
                usage: None,
                reasoning_content: None,
            }]),
            calls: Mutex::new(0),
        };
        let registry = registry_with(vec![Box::new(FailingTool {
            name: "failing_tool".to_string(),
        })]);
        let mut history = vec![ChatMessage::user("run it".to_string())];

        run_scripted_loop(
            &provider,
            &registry,
            &observer,
            Some(&runner),
            &pacing,
            "turn-fail",
            false,
            None,
            &mut history,
        )
        .await
        .expect("a failed tool outcome is a completed call, not a turn error");

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:failing_tool:turn-fail:0:0".to_string(),
                "after:failing_tool:turn-fail:0:0".to_string(),
            ],
            "a failed result is still execution completion: after fires, abandonment must not"
        );
    }

    /// This is the parent transport/hook boundary, not a substitute for the
    /// real registered child/accountant/store fixtures in tools::scoped.
    #[tokio::test]
    async fn goal_child_terminal_error_pairs_completed_prefix_and_abandons_only_tail() {
        #[derive(Debug, thiserror::Error)]
        #[error("fixture child source retained")]
        struct ChildSource;

        struct ChildFailure;
        zeroclaw_api::mock_tool_attribution!(ChildFailure);

        #[async_trait::async_trait]
        impl crate::tools::Tool for ChildFailure {
            fn name(&self) -> &str {
                "fatal_child"
            }
            fn description(&self) -> &str {
                "Returns a marked child source."
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn may_invoke_agent_child(&self, _: &serde_json::Value) -> bool {
                true
            }
            async fn execute(
                &self,
                _: serde_json::Value,
            ) -> anyhow::Result<crate::tools::ToolResult> {
                Err(anyhow::Error::new(ChildSource)
                    .context(zeroclaw_api::tool::GoalChildOperationError))
            }
        }

        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = lifecycle_runner(Arc::clone(&events), Vec::new());
        let provider = ScriptedProvider {
            calls: Mutex::new(0),
            responses: Mutex::new(vec![
                ChatResponse {
                    text: None,
                    tool_calls: vec![
                        tool_call("call-prefix", "echo_first", serde_json::json!({"n":1})),
                        tool_call("call-child", "fatal_child", serde_json::json!({})),
                        tool_call("call-tail", "echo_second", serde_json::json!({"n":2})),
                    ],
                    usage: None,
                    reasoning_content: None,
                },
                text_response(),
            ]),
        };
        let registry = registry_with(vec![
            Box::new(EchoTool {
                name: "echo_first".into(),
            }),
            Box::new(ChildFailure),
            Box::new(EchoTool {
                name: "echo_second".into(),
            }),
        ]);
        let mut history = vec![ChatMessage::user("run the prepared batch")];
        let error = zeroclaw_api::tool::ToolExecutionContext::default()
            .with_goal_foreground()
            .scope_only(run_scripted_loop(
                &provider,
                &registry,
                &observer,
                Some(&runner),
                &pacing,
                "goal-child-hooks",
                true,
                None,
                &mut history,
            ))
            .await
            .expect_err("marked child source must abort the parent after pairing");
        assert!(error.is::<ChildSource>());
        assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
        assert!(format!("{error:#}").contains("fixture child source retained"));
        assert_eq!(
            provider.responses.lock().unwrap().len(),
            1,
            "no successor model call"
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:echo_first:goal-child-hooks:0:0",
                "before:fatal_child:goal-child-hooks:0:1",
                "before:echo_second:goal-child-hooks:0:2",
                "after:echo_first:goal-child-hooks:0:0",
                "after:fatal_child:goal-child-hooks:0:1",
                "abandoned:echo_second:goal-child-hooks:0:2",
            ]
        );
        let encoded = serde_json::to_value(&history).unwrap();
        let encoded = encoded.to_string();
        for id in ["call-prefix", "call-child", "call-tail"] {
            assert_eq!(
                encoded.matches(id).count(),
                2,
                "one call/result pair for {id}"
            );
        }
        assert!(
            !encoded.contains("done"),
            "the queued successor response remains unused"
        );
    }

    #[tokio::test]
    async fn mid_batch_interruption_abandons_every_unexecuted_context() {
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = lifecycle_runner(Arc::clone(&events), Vec::new());
        let token = CancellationToken::new();
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![ChatResponse {
                text: None,
                tool_calls: vec![
                    tool_call("call-a", "interrupt_tool", serde_json::json!({"n": 1})),
                    tool_call("call-b", "echo_second", serde_json::json!({"n": 2})),
                ],
                usage: None,
                reasoning_content: None,
            }]),
            calls: Mutex::new(0),
        };
        let registry = registry_with(vec![
            Box::new(InterruptingTool {
                name: "interrupt_tool".to_string(),
                token: token.clone(),
            }),
            Box::new(EchoTool {
                name: "echo_second".to_string(),
            }),
        ]);
        let mut history = vec![ChatMessage::user("run then interrupt".to_string())];

        let error = run_scripted_loop(
            &provider,
            &registry,
            &observer,
            Some(&runner),
            &pacing,
            "turn-interrupted",
            false,
            Some(token),
            &mut history,
        )
        .await
        .expect_err("an interrupted turn surfaces as cancellation");

        assert!(
            is_tool_loop_cancelled(&error),
            "the turn must report tool-loop cancellation, got {error:?}"
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:interrupt_tool:turn-interrupted:0:0".to_string(),
                "before:echo_second:turn-interrupted:0:1".to_string(),
                "abandoned:interrupt_tool:turn-interrupted:0:0".to_string(),
                "abandoned:echo_second:turn-interrupted:0:1".to_string(),
            ],
            "every executable context of the interrupted batch gets exactly one abandonment; none reaches after"
        );
    }

    #[tokio::test]
    async fn cancelled_batch_after_repeats_still_abandons_contexts_and_closes_cards() {
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig {
            // Preflight now closes repeated dispatches before they run. Keep
            // this cancellation fixture below that limit so it reaches the
            // interrupted batch; the preflight regressions cover refusal.
            loop_detection_max_repeats: 4,
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = lifecycle_runner(Arc::clone(&events), Vec::new());
        let token = CancellationToken::new();
        let response = |last: bool| ChatResponse {
            text: None,
            tool_calls: {
                let mut calls = vec![tool_call(
                    if last { "echo-3" } else { "echo-prior" },
                    "echo_tool",
                    serde_json::json!({"n": 1}),
                )];
                if last {
                    calls.push(tool_call(
                        "interrupted",
                        "interrupt_tool",
                        serde_json::json!({"n": 2}),
                    ));
                    calls.push(tool_call(
                        "pending",
                        "echo_second",
                        serde_json::json!({"n": 3}),
                    ));
                }
                calls
            },
            usage: None,
            reasoning_content: None,
        };
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![response(false), response(false), response(true)]),
            calls: Mutex::new(0),
        };
        let tools_registry = registry_with(vec![
            Box::new(EchoTool {
                name: "echo_tool".into(),
            }),
            Box::new(InterruptingTool {
                name: "interrupt_tool".into(),
                token: token.clone(),
            }),
            Box::new(EchoTool {
                name: "echo_second".into(),
            }),
        ]);
        let mut history = vec![ChatMessage::user("repeat then cancel")];
        let turn_id = "cancelled-detector-break";
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(128);
        let mut crumb_present = false;
        let mut injected_preamble = None;
        let error = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                live_sop_interactive: false,
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "scripted",
                    model: "scripted-model",
                    dispatch_model: "scripted-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: Some(&runner),
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &pacing,
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                    context_token_budget: 0,
                    ..zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0)
                },
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            history_has_trim_breadcrumb: &mut crumb_present,
            injected_memory_preamble: &mut injected_preamble,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: Some(token),
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id,
            served_route_sink: None,
        })
        .await
        .expect_err("cancellation must stop the interrupted batch");

        assert!(
            error.is::<ToolLoopCancelled>(),
            "must exercise cancellation: {error:#}"
        );
        let recorded = events.lock().unwrap();
        for tool in ["interrupt_tool", "echo_second"] {
            assert_eq!(
                recorded
                    .iter()
                    .filter(|entry| entry.starts_with(&format!("abandoned:{tool}:")))
                    .count(),
                1
            );
            assert!(
                !recorded
                    .iter()
                    .any(|entry| entry.starts_with(&format!("after:{tool}:")))
            );
        }
        let mut terminal = std::collections::HashMap::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::ToolResult { id, .. } = event {
                *terminal.entry(id).or_insert(0usize) += 1;
            }
        }
        for id in ["echo-3", "interrupted", "pending"] {
            assert_eq!(terminal.get(id), Some(&1), "one terminal result for {id}");
        }
    }

    /// Tool that never completes on its own: the containing wrapper decides
    /// the turn's fate, not the tool.
    struct HangingTool {
        name: String,
    }

    impl zeroclaw_api::attribution::Attributable for HangingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for HangingTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "sleeps far past any test timeout"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(crate::tools::ToolResult::ok("never observed"))
        }
    }

    /// Hook that retains per-invocation state in the before phase and releases
    /// it on after/abandonment — the integrator pattern the abandonment API
    /// documents as cooperative-path-only. Used to pin what a hard future drop
    /// does and does not deliver.
    struct RetainingHook {
        events: Arc<Mutex<Vec<String>>>,
        retained: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookHandler for RetainingHook {
        fn name(&self) -> &str {
            "retaining-hook"
        }

        async fn before_tool_call_with_context(
            &self,
            context: &ToolCallHookContext,
            name: String,
            args: serde_json::Value,
        ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
            self.events
                .lock()
                .expect("retaining event lock")
                .push(format!("before:{}:{}", name, context.invocation_id()));
            self.retained
                .lock()
                .expect("retaining state lock")
                .push(context.invocation_id().to_string());
            crate::hooks::HookResult::Continue((name, args))
        }

        async fn on_after_tool_call_with_context(
            &self,
            context: &ToolCallHookContext,
            tool: &str,
            _result: &zeroclaw_api::tool::ToolResult,
            _duration: Duration,
        ) {
            self.events
                .lock()
                .expect("retaining event lock")
                .push(format!("after:{}:{}", tool, context.invocation_id()));
            self.retained
                .lock()
                .expect("retaining state lock")
                .retain(|id| id != context.invocation_id());
        }

        async fn on_tool_call_abandoned(&self, context: &ToolCallHookContext, tool: &str) {
            self.events
                .lock()
                .expect("retaining event lock")
                .push(format!("abandoned:{}:{}", tool, context.invocation_id()));
            self.retained
                .lock()
                .expect("retaining state lock")
                .retain(|id| id != context.invocation_id());
        }
    }

    #[tokio::test]
    async fn outer_turn_drop_fires_no_lifecycle_callbacks() {
        // Mirrors the channel orchestrator's containing-future race
        // (orchestrator/mod.rs): the whole turn future is wrapped in a
        // timeout and raced against the turn's cancellation token. A winning
        // outer branch DROPS the turn future, so awaited cooperative cleanup
        // inside the loop never runs. This pins the documented lifecycle
        // boundary: after and abandonment fire on awaited non-completion
        // paths only; a hard drop fires neither, and stateful hooks must
        // design for that (the webhook audit hook retains no arguments at
        // all, so a drop leaves nothing behind).
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let retained = Arc::new(Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(RetainingHook {
            events: Arc::clone(&events),
            retained: Arc::clone(&retained),
        }));
        let token = CancellationToken::new();
        let provider = ScriptedProvider {
            responses: Mutex::new(vec![ChatResponse {
                text: None,
                tool_calls: vec![tool_call(
                    "call-a",
                    "hang_tool",
                    serde_json::json!({"n": 1}),
                )],
                usage: None,
                reasoning_content: None,
            }]),
            calls: Mutex::new(0),
        };
        let registry = registry_with(vec![Box::new(HangingTool {
            name: "hang_tool".to_string(),
        })]);
        let mut history = vec![ChatMessage::user("hang forever".to_string())];

        let turn_future = run_scripted_loop(
            &provider,
            &registry,
            &observer,
            Some(&runner),
            &pacing,
            "turn-drop",
            false,
            Some(token.clone()),
            &mut history,
        );
        let outcome = tokio::select! {
            () = token.cancelled() => "cancelled",
            result = tokio::time::timeout(Duration::from_millis(300), turn_future) => {
                match result {
                    Ok(_) => "completed",
                    Err(_elapsed) => "timeout",
                }
            }
        };
        assert_eq!(
            outcome, "timeout",
            "the outer timeout must win while the tool hangs"
        );

        // The dropped turn fired exactly its before phase: neither the after
        // hook nor abandonment can run inside a dropped future.
        assert_eq!(
            *events.lock().unwrap(),
            vec!["before:hang_tool:turn-drop:0:0".to_string()],
            "a hard future drop must fire no after or abandonment callback"
        );
        // The hook's own retained entry survives the drop — the runtime makes
        // no callback promise under hard drop, which is why argument-carrying
        // completion exists: hooks that must not leak retain nothing.
        assert_eq!(
            retained.lock().unwrap().len(),
            1,
            "the retained entry documents the hard-drop boundary; release is the hook's design obligation"
        );

        // The runner itself is unharmed by the dropped turn: a direct
        // cooperative dispatch still reaches the hook and releases the entry.
        runner
            .fire_tool_call_abandoned(
                &zeroclaw_api::hook::ToolCallHookContext::new("turn-drop:0:0"),
                "hang_tool",
            )
            .await;
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:hang_tool:turn-drop:0:0".to_string(),
                "abandoned:hang_tool:turn-drop:0:0".to_string(),
            ],
            "cooperative abandonment still works after a dropped turn"
        );
        assert!(
            retained.lock().unwrap().is_empty(),
            "the cooperative dispatch releases exactly the retained entry"
        );
    }

    /// Minimal little-endian, uncompressed 1x1 RGB TIFF. Keeping the fixture
    /// local avoids adding a runtime test dependency just to encode one image.
    fn one_pixel_tiff() -> Vec<u8> {
        fn entry(bytes: &mut Vec<u8>, tag: u16, field_type: u16, count: u32, value: u32) {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&field_type.to_le_bytes());
            bytes.extend_from_slice(&count.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }

        let mut bytes = b"II*\0\x08\0\0\0".to_vec();
        let entries = [
            (256, 4, 1, 1),   // ImageWidth
            (257, 4, 1, 1),   // ImageLength
            (258, 3, 3, 134), // BitsPerSample (out-of-line)
            (259, 3, 1, 1),   // Compression = none
            (262, 3, 1, 2),   // PhotometricInterpretation = RGB
            (273, 4, 1, 140), // StripOffsets
            (277, 3, 1, 3),   // SamplesPerPixel
            (278, 4, 1, 1),   // RowsPerStrip
            (279, 4, 1, 3),   // StripByteCounts
            (284, 3, 1, 1),   // PlanarConfiguration = chunky
        ];
        bytes.extend_from_slice(&10_u16.to_le_bytes());
        for (tag, field_type, count, value) in entries {
            entry(&mut bytes, tag, field_type, count, value);
        }
        bytes.extend_from_slice(&0_u32.to_le_bytes()); // no next IFD
        assert_eq!(bytes.len(), 134);
        for _ in 0..3 {
            bytes.extend_from_slice(&8_u16.to_le_bytes());
        }
        bytes.extend_from_slice(&[0xF0, 0x20, 0x10]);
        bytes
    }

    struct TiffTurnProvider {
        calls: Mutex<usize>,
        source_path: String,
        observed_png: Mutex<Option<Vec<u8>>>,
    }

    impl zeroclaw_api::attribution::Attributable for TiffTurnProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "tiff-turn-provider"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for TiffTurnProvider {
        fn supports_native_tools(&self) -> bool {
            true
        }

        fn supports_vision(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("done".into())
        }

        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            use base64::Engine as _;

            let call_number = {
                let mut calls = self.calls.lock().expect("provider call counter lock");
                *calls += 1;
                *calls
            };
            let carrier = request.messages.iter().find_map(|message| {
                zeroclaw_api::tool_carrier::parse_native_tool_carrier(&message.content)
                    .filter(|parts| parts.declared && !parts.attachments.is_empty())
            });
            if let Some(carrier) = carrier {
                let attachment = carrier
                    .attachments
                    .iter()
                    .find(|marker| marker.kind == zeroclaw_api::media::MarkerKind::Image)
                    .ok_or_else(|| {
                        anyhow::Error::msg("provider request omitted its image attachment")
                    })?;
                let (mime, encoded) = attachment
                    .target
                    .strip_prefix("data:")
                    .and_then(|uri| uri.split_once(','))
                    .ok_or_else(|| {
                        anyhow::Error::msg("image attachment was not normalized to a data URI")
                    })?;
                anyhow::ensure!(
                    mime == "image/png;base64",
                    "unexpected attachment MIME: {mime}"
                );
                let png = base64::engine::general_purpose::STANDARD.decode(encoded)?;
                anyhow::ensure!(
                    png.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "attachment is not a PNG"
                );

                *self.observed_png.lock().expect("observed image lock") = Some(png);
                return Ok(text_response());
            }

            anyhow::ensure!(call_number == 1, "provider call omitted the declared image");
            Ok(ChatResponse {
                text: None,
                tool_calls: vec![tool_call(
                    "read-tiff",
                    "read_image",
                    serde_json::json!({"path": self.source_path}),
                )],
                usage: None,
                reasoning_content: None,
            })
        }
    }

    #[tokio::test]
    async fn run_tool_call_loop_delivers_turn_scoped_tiff_without_disk_or_history_bytes() {
        let workspace = tempfile::TempDir::new().expect("temporary workspace");
        let source_path = workspace.path().join("scan.tiff");
        std::fs::write(&source_path, one_pixel_tiff()).expect("write TIFF fixture");
        let security = Arc::new(zeroclaw_config::policy::SecurityPolicy {
            autonomy: zeroclaw_config::autonomy::AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            workspace_only: true,
            ..zeroclaw_config::policy::SecurityPolicy::default()
        });
        let registry = registry_with(vec![Box::new(
            zeroclaw_tools::read_image::ReadImageTool::new(security),
        )]);
        let provider = TiffTurnProvider {
            calls: Mutex::new(0),
            source_path: source_path.display().to_string(),
            observed_png: Mutex::new(None),
        };
        let mut history = vec![ChatMessage::user("inspect scan.tiff")];

        let result = run_scripted_loop_with_budget(
            &provider,
            &registry,
            &NoopObserver,
            None,
            &zeroclaw_config::schema::PacingConfig::default(),
            "read-image-tiff-lifetime",
            false,
            None,
            &mut history,
            0,
            None,
        )
        .await
        .expect("mocked tool-call turn completes");

        assert_eq!(result, "done");
        assert_eq!(
            *provider.calls.lock().expect("provider call counter lock"),
            2
        );
        assert!(
            source_path.exists(),
            "the source TIFF is user-owned and remains"
        );
        let png = provider
            .observed_png
            .lock()
            .expect("observed image lock")
            .take()
            .expect("the second provider request received the image");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(!workspace.path().join(".zeroclaw").exists());
        assert!(history.iter().any(|message| {
            zeroclaw_api::tool_carrier::parse_native_tool_carrier(&message.content).is_some_and(
                |carrier| {
                    carrier
                        .attachments
                        .iter()
                        .any(|attachment| attachment.target.starts_with("zeroclaw-ephemeral-png:"))
                },
            )
        }));
        assert!(
            history
                .iter()
                .all(|message| !message.content.contains("data:image/png;base64,"))
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_tiff_attachment_survives_reentry_and_expires_after_scope() {
        let workspace = tempfile::TempDir::new().expect("temporary workspace");
        let source_path = workspace.path().join("scan.tiff");
        std::fs::write(&source_path, one_pixel_tiff()).expect("write TIFF fixture");
        let security = Arc::new(zeroclaw_config::policy::SecurityPolicy {
            autonomy: zeroclaw_config::autonomy::AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            workspace_only: true,
            ..zeroclaw_config::policy::SecurityPolicy::default()
        });
        let registry = registry_with(vec![Box::new(
            zeroclaw_tools::read_image::ReadImageTool::new(security),
        )]);
        let provider = TiffTurnProvider {
            calls: Mutex::new(0),
            source_path: source_path.display().to_string(),
            observed_png: Mutex::new(None),
        };
        let mut history = vec![ChatMessage::user("inspect scan.tiff")];
        let observer = NoopObserver;
        let pacing = zeroclaw_config::schema::PacingConfig::default();

        let reference = zeroclaw_providers::multimodal::scope_ephemeral_images(async {
            let first_result = run_scripted_loop_with_budget(
                &provider,
                &registry,
                &observer,
                None,
                &pacing,
                "read-image-tiff-reentry-1",
                false,
                None,
                &mut history,
                0,
                None,
            )
            .await?;
            anyhow::ensure!(first_result == "done", "first turn did not complete");

            let reference = history
                .iter()
                .find_map(|message| {
                    zeroclaw_api::tool_carrier::parse_native_tool_carrier(&message.content)
                        .and_then(|carrier| {
                            carrier.attachments.into_iter().find(|attachment| {
                                attachment.kind == zeroclaw_api::media::MarkerKind::Image
                                    && attachment.target.starts_with("zeroclaw-ephemeral-png:")
                            })
                        })
                        .map(|attachment| attachment.target)
                })
                .ok_or_else(|| anyhow::Error::msg("turn history omitted the TIFF attachment"))?;

            let second_result = run_scripted_loop_with_budget(
                &provider,
                &registry,
                &observer,
                None,
                &pacing,
                "read-image-tiff-reentry-2",
                false,
                None,
                &mut history,
                0,
                None,
            )
            .await?;
            anyhow::ensure!(second_result == "done", "re-entered turn did not complete");

            anyhow::ensure!(
                *provider.calls.lock().expect("provider call counter lock") == 3,
                "both loop invocations must reach the provider with the image"
            );
            Ok::<_, anyhow::Error>(reference)
        })
        .await
        .expect("both loop invocations share the outer attachment scope");

        assert!(reference.starts_with("zeroclaw-ephemeral-png:"));
        assert!(
            source_path.exists(),
            "the source TIFF is user-owned and remains"
        );
        assert!(!workspace.path().join(".zeroclaw").exists());
        assert!(
            provider
                .observed_png
                .lock()
                .expect("observed image lock")
                .as_ref()
                .is_some_and(|png| png.starts_with(b"\x89PNG\r\n\x1a\n"))
        );

        let expired_result = run_scripted_loop_with_budget(
            &provider,
            &registry,
            &observer,
            None,
            &pacing,
            "read-image-tiff-after-scope",
            false,
            None,
            &mut history,
            0,
            None,
        )
        .await;
        let error = expired_result.expect_err("the attachment must expire with its outer scope");
        assert!(
            format!("{error:#}").contains("provider call omitted the declared image"),
            "the expired attachment should be stripped before dispatch: {error:#}"
        );
        assert_eq!(
            *provider.calls.lock().expect("provider call counter lock"),
            4,
            "the provider received the request without the expired image"
        );
    }
}

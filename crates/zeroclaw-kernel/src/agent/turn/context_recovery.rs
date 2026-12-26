//! LLM-failure recording and in-loop context-overflow recovery.

use super::context::TurnCtx;
use super::events::{ProgressEvent, send_progress};
use super::outcome::is_tool_loop_cancelled;
use crate::agent::history::estimate_history_tokens;
use crate::agent::history_trim::{insert_breadcrumb_deduped, trim_to_recent_turns_with_crumb};
use crate::observability::{Observer, ObserverEvent};
use std::time::Instant;
use zeroclaw_providers::ChatMessage;

/// Record a failed provider call: observer `LlmResponse` (failure) and the
/// `llm_response` failure log line.
pub(crate) fn record_llm_failure(
    ctx: &TurnCtx<'_>,
    model: &str,
    llm_started_at: Instant,
    iteration: usize,
    e: &anyhow::Error,
) {
    // User cancellation gets the fixed message the streaming consumers have
    // always seen (and pin), never a raw error string.
    let safe_error = if is_tool_loop_cancelled(e) {
        "request cancelled by user".to_string()
    } else {
        zeroclaw_providers::sanitize_api_error(&e.to_string())
    };
    ctx.observer.record_event(&ObserverEvent::LlmResponse {
        model_provider: ctx.provider_name.to_string(),
        model: model.to_string(),
        duration: llm_started_at.elapsed(),
        success: false,
        error_message: Some(safe_error.clone()),
        input_tokens: None,
        output_tokens: None,
        channel: Some(ctx.channel_name.to_string()),
        agent_alias: ctx.agent_alias.map(|s| s.to_string()),
        parent_agent_alias: ctx.parent_agent_alias.map(|s| s.to_string()),
        turn_id: Some(ctx.turn_id.to_string()),
        // Error path: no prompt/completion content captured.
        messages: None,
    });
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_category(::zeroclaw_log::EventCategory::Provider)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_duration(u64::try_from(llm_started_at.elapsed().as_millis()).unwrap_or(u64::MAX))
            .with_attrs(::serde_json::json!({
                "model": model,
                "iteration": iteration + 1,
                "error": safe_error,
                "trace_id": ctx.turn_id,
            })),
        "llm_response"
    );
}

/// What the in-loop context-overflow recovery attempt concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextRecovery {
    /// The failure was not a context-window overflow.
    NotOverflow,
    /// History was trimmed; the provider call is worth retrying.
    Recovered,
    /// It was an overflow and there is nothing left to trim.
    Unrecoverable,
}

impl ContextRecovery {
    pub(crate) fn recovered(self) -> bool {
        self == Self::Recovered
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_recover_context_overflow(
    injected_memory_preamble: &mut Option<super::MemoryPreamble>,
    history: &mut Vec<ChatMessage>,
    e: &anyhow::Error,
    iteration: usize,
    event_tx: Option<&tokio::sync::mpsc::Sender<zeroclaw_api::agent::TurnEvent>>,
    on_delta: Option<&tokio::sync::mpsc::Sender<super::events::DraftEvent>>,
    observer: &dyn Observer,
    context_limits: zeroclaw_config::schema::ResolvedContextLimits,
    agent_alias: Option<&str>,
    turn_id: &str,
    // Owner-tracked breadcrumb provenance for `history` (see
    // `history_trim::insert_breadcrumb_deduped`); set when this recovery
    // inserts a fresh crumb so classification never depends on text.
    crumb_present: &mut bool,
) -> anyhow::Result<ContextRecovery> {
    use zeroclaw_api::session_events::capture::{
        ContextTransformIntent, capture_stopped, current_provider_admission, is_capture_stopped,
    };
    if is_capture_stopped(e) || !zeroclaw_providers::reliable::is_context_window_exceeded(e) {
        return Ok(ContextRecovery::NotOverflow);
    }
    let capture = match current_provider_admission() {
        Some(admission) => admission
            .begin_context_transform(ContextTransformIntent {
                reason_key: "context_overflow_repair".into(),
                algorithm_version: "whole-turn-recovery/v1".into(),
                budget: (estimate_history_tokens(history).saturating_mul(2) / 3) as u64,
            })
            .await
            .map_err(capture_stopped)?,
        None => None,
    };
    let outcome = async {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Retry)
                .with_category(::zeroclaw_log::EventCategory::Agent)
                .with_attrs(::serde_json::json!({"iteration": iteration + 1})),
            "Context window exceeded, attempting in-loop recovery"
        );

        // One rule: drop oldest whole turns until we are under a budget
        // forced below the current size. Never splits a tool_use/tool_result
        // pair, never silently shrinks a result. Whole turns or nothing.
        //
        // NOTE (message-history-only accounting): `tokens_now`/`tokens_after`
        // here describe RAW message history only — the same estimate the
        // pre-existing retry sizing uses. They do NOT cover the full
        // provider-facing population (multimodal-normalized image payloads or
        // native tool schemas), so a schema- or image-driven overflow can
        // retry an oversized request while these values read small. The
        // distinct recovery reason and the `Estimated` provenance keep them
        // from being presented as calibrated provider-request accounting; the
        // retry-sizing limitation itself predates this token-accounting
        // feature.
        let tokens_now = estimate_history_tokens(history);
        let retention_before = super::retention_layout(history, *crumb_present);
        // Preserve the established reactive policy after a context overflow.
        let budget = tokens_now.saturating_mul(2) / 3;
        let owned = std::mem::take(history);
        let result = trim_to_recent_turns_with_crumb(owned, budget, *crumb_present);
        let trimmed = result.trimmed;
        let dropped_turns = result.dropped_turns;
        let dropped_messages = result.dropped_messages;
        let kept_turns = result.kept_turns;
        let mut tokens_after = result.tokens_after;
        let mut recovered_history = result.history;
        if trimmed {
            // Announce compaction only once the trim has actually succeeded.
            // Recognizing the overflow is not enough: a single oversized turn
            // cannot be trimmed, and announcing on recognition would claim
            // work that never happens.
            send_progress(on_delta, ProgressEvent::CompactingContext).await;
            // Insert the same model-visible breadcrumb the turn-boundary path
            // uses, owner-aware so a pre-existing crumb does not stack and a
            // genuine user turn equal to the breadcrumb is never mistaken.
            *crumb_present = insert_breadcrumb_deduped(&mut recovered_history, *crumb_present);
            // Recompute from the final recovered history (breadcrumb included)
            // so the reported count matches what the retried call sends.
            tokens_after = crate::agent::history::estimate_history_tokens(&recovered_history);
        }
        *history = recovered_history;
        super::remap_memory_after_trim(
            injected_memory_preamble,
            retention_before,
            history,
            *crumb_present,
        );
        if trimmed {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Retry)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_attrs(::serde_json::json!({
                        "dropped_turns": dropped_turns,
                        "dropped_messages": dropped_messages,
                        "tokens_before": tokens_now,
                        "tokens_after": tokens_after,
                    })),
                "Context recovery: dropped oldest whole turns, retrying"
            );
            // This path trims toward `tokens_now * 2 / 3`, not toward
            // `context_token_budget` — a provider can overflow below the
            // configured limit (or with enforcement disabled entirely, where
            // `context_token_budget` is 0). Use a distinct reason so clients
            // do not render this as "trimmed against a Z-token budget" when
            // no configured budget governed the trim. The configured limit is
            // still reported (the configured-budget exposure contract) but only when one is
            // actually set, so a disabled-enforcement recovery does not claim
            // a nonsensical zero-token budget.
            let reason = crate::i18n::get_required_cli_string("history-trim-reason-recovery");
            let reported_token_budget = (context_limits.context_token_budget > 0)
                .then_some(context_limits.context_token_budget as u64);
            if let Some(tx) = event_tx {
                let _ = tx
                    .send(zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
                        dropped_messages,
                        dropped_turns,
                        kept_turns,
                        reason: reason.clone(),
                        token_budget: reported_token_budget,
                        tokens_before: Some(tokens_now as u64),
                        tokens_after: Some(tokens_after as u64),
                        tokens_before_source: Some(
                            zeroclaw_api::agent::TokenCountSource::Estimated,
                        ),
                        tokens_after_source: Some(zeroclaw_api::agent::TokenCountSource::Estimated),
                        unsatisfiable_floor: None,
                        retained_context: Some(super::retained_context_snapshot(
                            injected_memory_preamble,
                            history,
                            *crumb_present,
                        )),
                    })
                    .await;
            }
            observer.record_event(&ObserverEvent::HistoryTrimmed {
                dropped_messages,
                kept_turns,
                reason,
                channel: None,
                agent_alias: agent_alias.map(str::to_string),
                turn_id: Some(turn_id.to_string()),
                token_budget: reported_token_budget,
                tokens_before: Some(tokens_now as u64),
                tokens_after: Some(tokens_after as u64),
                tokens_before_source: Some(zeroclaw_api::agent::TokenCountSource::Estimated),
                tokens_after_source: Some(zeroclaw_api::agent::TokenCountSource::Estimated),
                unsatisfiable_floor: None,
            });
            return ContextRecovery::Recovered;
        }

        let system_floor = crate::agent::history::estimate_system_floor_tokens(history);
        if system_floor >= context_limits.context_token_budget {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "system_floor": system_floor,
                        "budget": context_limits.context_token_budget,
                        "error_key": "context_floor_exceeds_budget",
                    })),
                crate::agent::history::context_floor_remediation(
                    system_floor,
                    context_limits.context_token_budget,
                )
            );
        } else {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "Context overflow unrecoverable: only one turn left, cannot trim further"
            );
        }
        ContextRecovery::Unrecoverable
    }
    .await;
    if let Some(capture) = capture {
        if outcome.recovered() {
            let messages = injected_memory_preamble.as_ref().map_or_else(
                || crate::agent::Agent::replay_loop_messages_for_retention(history),
                |target| {
                    crate::agent::Agent::replay_loop_messages_with_memory(
                        history,
                        &target.preamble,
                        target.index,
                    )
                },
            );
            let messages = messages
                .into_iter()
                .filter(|message| {
                    !matches!(
                        message,
                        zeroclaw_api::model_provider::ConversationMessage::Chat(chat)
                            if chat.role == "system"
                    )
                })
                .collect();
            let snapshot = zeroclaw_api::session_events::capture::ContextSnapshot {
                messages,
                history_has_trim_breadcrumb: Some(*crumb_present),
            };
            capture
                .complete_snapshot(snapshot)
                .await
                .map_err(capture_stopped)?;
        } else {
            capture
                .failed(format!("context_retention_floor_prevents_recovery: {e:#}"))
                .await
                .map_err(capture_stopped)?;
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::NoopObserver;
    use zeroclaw_providers::ChatMessage;

    #[tokio::test]
    async fn retained_snapshot_tracks_injected_memory_across_retry_turn_trims() {
        let preamble = "private recalled memory\n";
        let genuine = format!("{preamble}genuine retry text");
        let signature = serde_json::json!({"opaque_signature": "retain-this-signature"});
        let call = zeroclaw_providers::ToolCall {
            id: "listing-call".into(),
            name: "glob_search".into(),
            arguments: "{}".into(),
            extra_content: Some(signature.clone()),
        };
        let mut history = vec![
            ChatMessage::system("private system"),
            ChatMessage::user("old ".repeat(4000)),
            ChatMessage::assistant("old reply"),
            ChatMessage::user(format!("{preamble}current request")),
            ChatMessage::assistant("current progress"),
            ChatMessage::assistant(crate::agent::loop_::build_native_assistant_history("", &[call], Some("private reasoning"))),
            ChatMessage::tool(serde_json::json!({"tool_call_id": "listing-call", "content": "/tmp/listed-image.png"}).to_string()),
            ChatMessage::user(genuine.clone()),
        ];
        let mut injected = Some(super::super::MemoryPreamble {
            preamble: preamble.into(),
            index: 3,
        });
        let mut crumb = false;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let error = anyhow::Error::msg("maximum context length exceeded");
        assert_eq!(
            super::try_recover_context_overflow(
                &mut injected,
                &mut history,
                &error,
                0,
                Some(&tx),
                None,
                &NoopObserver,
                limits(32_000),
                None,
                "test",
                &mut crumb,
            )
            .await
            .expect("context recovery capture"),
            ContextRecovery::Recovered
        );
        let first = rx.try_recv().unwrap();
        let zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
            retained_context: Some(first),
            ..
        } = first
        else {
            panic!("real trim must include its retained projection");
        };
        let json = serde_json::to_string(&first.retained_messages).unwrap();
        assert!(!json.contains("private system"));
        assert_eq!(json.matches("private recalled memory").count(), 1);
        assert!(json.contains("genuine retry text"));
        assert!(!json.contains("private reasoning"));
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_infra::acp_session_store::AcpSessionStore::new(tmp.path()).unwrap();
        store
            .create_session("typed-trim", "agent", "/tmp", None)
            .unwrap();
        store
            .persist_retained_context_seed("typed-trim", &first.retained_messages, first.breadcrumb)
            .unwrap();
        drop(store);
        let store = zeroclaw_infra::acp_session_store::AcpSessionStore::new(tmp.path()).unwrap();
        let retained = store
            .load_session("typed-trim")
            .unwrap()
            .unwrap()
            .retained_context
            .unwrap();
        assert!(retained.iter().any(|message| matches!(message,
            zeroclaw_api::model_provider::ConversationMessage::AssistantToolCalls { tool_calls, reasoning_content: None, .. }
                if tool_calls[0].extra_content.as_ref() == Some(&signature))));
        assert!(retained.iter().any(|message| matches!(message,
            zeroclaw_api::model_provider::ConversationMessage::ToolResults(results)
                if results[0].tool_name == "glob_search" && results[0].content == "/tmp/listed-image.png")));
        // Internal retry feedback is a newer user boundary. A later trim may
        // remove the injected message itself; never strip the same-looking
        // genuine input that then occupies a nearby position.
        assert_eq!(
            super::try_recover_context_overflow(
                &mut injected,
                &mut history,
                &error,
                1,
                Some(&tx),
                None,
                &NoopObserver,
                limits(32_000),
                None,
                "test",
                &mut crumb,
            )
            .await
            .expect("context recovery capture"),
            ContextRecovery::Recovered
        );
        let second = rx.try_recv().unwrap();
        let zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
            retained_context: Some(second),
            ..
        } = second
        else {
            panic!("second trim must include its retained projection");
        };
        assert!(injected.is_none());
        assert!(second.retained_messages.iter().any(|message| matches!(message,
            zeroclaw_api::model_provider::ConversationMessage::Chat(chat) if chat.content == genuine)));
    }

    // Keep the existing recovery tests focused on sizing; the test below
    // calls the production seam with an explicit turn identity.
    #[allow(clippy::too_many_arguments)]
    async fn try_recover_context_overflow(
        injected_memory_preamble: &mut Option<super::super::MemoryPreamble>,
        history: &mut Vec<ChatMessage>,
        error: &anyhow::Error,
        iteration: usize,
        event_tx: Option<&tokio::sync::mpsc::Sender<zeroclaw_api::agent::TurnEvent>>,
        on_delta: Option<&tokio::sync::mpsc::Sender<super::super::events::DraftEvent>>,
        observer: &dyn Observer,
        context_limits: zeroclaw_config::schema::ResolvedContextLimits,
        crumb_present: &mut bool,
    ) -> ContextRecovery {
        super::try_recover_context_overflow(
            injected_memory_preamble,
            history,
            error,
            iteration,
            event_tx,
            on_delta,
            observer,
            context_limits,
            None,
            "test",
            crumb_present,
        )
        .await
        .expect("context recovery capture")
    }

    enum RecoveryObservation {
        Started(zeroclaw_api::session_events::capture::ContextTransformIntent),
        Completed(zeroclaw_api::session_events::capture::ContextSnapshot),
        Failed(String),
    }

    struct RecoveryCapture {
        observations: std::sync::Mutex<Vec<RecoveryObservation>>,
        fail_at: &'static str,
    }

    struct RecoveryAdmission(std::sync::Arc<RecoveryCapture>);

    #[async_trait::async_trait]
    impl zeroclaw_api::session_events::capture::ProviderAdmissionPort for RecoveryAdmission {
        async fn admit(
            &self,
            _: zeroclaw_api::session_events::capture::ProviderDispatchIntent,
        ) -> anyhow::Result<
            std::sync::Arc<dyn zeroclaw_api::session_events::capture::ProviderObservationPort>,
        > {
            unreachable!("local overflow repair dispatches no provider request")
        }
        async fn begin_context_transform(
            &self,
            intent: zeroclaw_api::session_events::capture::ContextTransformIntent,
        ) -> anyhow::Result<
            Option<std::sync::Arc<dyn zeroclaw_api::session_events::capture::ContextTransformPort>>,
        > {
            self.0
                .observations
                .lock()
                .unwrap()
                .push(RecoveryObservation::Started(intent));
            if self.0.fail_at == "start" {
                anyhow::bail!("fixture_context_start_failed");
            }
            Ok(Some(self.0.clone()))
        }
    }

    #[async_trait::async_trait]
    impl zeroclaw_api::session_events::capture::ContextTransformPort for RecoveryCapture {
        async fn complete(&self, _: Vec<ChatMessage>) -> anyhow::Result<()> {
            unreachable!("durable repair must retain the structured conversation")
        }
        async fn complete_snapshot(
            &self,
            context: zeroclaw_api::session_events::capture::ContextSnapshot,
        ) -> anyhow::Result<()> {
            self.observations
                .lock()
                .unwrap()
                .push(RecoveryObservation::Completed(context));
            if self.fail_at == "complete" {
                anyhow::bail!("fixture_context_commit_failed");
            }
            Ok(())
        }
        async fn failed(&self, diagnostic: String) -> anyhow::Result<()> {
            self.observations
                .lock()
                .unwrap()
                .push(RecoveryObservation::Failed(diagnostic));
            if self.fail_at == "failure" {
                anyhow::bail!("fixture_context_failure_record_failed");
            }
            Ok(())
        }
        async fn cancelled(&self, _: String) -> anyhow::Result<()> {
            unreachable!("synchronous local trimming has no cancellation await")
        }
        fn provider_capture(
            &self,
            _: zeroclaw_api::session_events::ProviderPurpose,
        ) -> anyhow::Result<
            std::sync::Arc<dyn zeroclaw_api::session_events::capture::ProviderAdmissionPort>,
        > {
            unreachable!("local trimming does not summarize with a provider")
        }
    }

    #[tokio::test]
    async fn overflow_repair_records_structured_context_and_propagates_capture_failures() {
        use zeroclaw_api::model_provider::{ConversationMessage, ToolResultMessage};
        use zeroclaw_api::session_events::capture::{is_capture_stopped, scope_provider_capture};
        for case in [
            "success",
            "floor",
            "not_overflow",
            "capture_stopped",
            "start",
            "complete",
            "failure",
        ] {
            let preamble = "private injected memory\n";
            let call = zeroclaw_providers::ToolCall {
                id: "call-repair".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: Some(serde_json::json!({"signature":"opaque-replay"})),
            };
            let mut history = vec![
                ChatMessage::system("private system"),
                ChatMessage::user("committed context summary"),
                ChatMessage::user("old ".repeat(4000)),
                ChatMessage::assistant("old reply"),
                ChatMessage::user(format!("{preamble}current request")),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![call],
                    Some("provider replay reasoning".into()),
                ),
                ChatMessage::tool_result(ToolResultMessage {
                    session_prompt_tool_result: false,
                    tool_call_id: "call-repair".into(),
                    tool_name: "shell".into(),
                    content: "original tool output".into(),
                    success: Some(false),
                    attachments: Vec::new(),
                }),
            ];
            let floor = matches!(case, "floor" | "failure");
            if floor {
                history.drain(2..4);
            }
            let before = serde_json::to_value(&history).unwrap();
            let mut injected = Some(super::super::MemoryPreamble {
                preamble: preamble.into(),
                index: if floor { 2 } else { 4 },
            });
            let capture = std::sync::Arc::new(RecoveryCapture {
                observations: std::sync::Mutex::new(Vec::new()),
                fail_at: case,
            });
            let error = anyhow::Error::msg(if case == "not_overflow" {
                "ordinary provider failure"
            } else {
                "maximum context length exceeded"
            });
            let error = if case == "capture_stopped" {
                zeroclaw_api::session_events::capture::capture_stopped(error)
            } else {
                error
            };
            let mut crumb = true;
            let result = scope_provider_capture(
                std::sync::Arc::new(RecoveryAdmission(capture.clone())),
                super::try_recover_context_overflow(
                    &mut injected,
                    &mut history,
                    &error,
                    0,
                    None,
                    None,
                    &NoopObserver,
                    limits(32_000),
                    None,
                    "repair-test",
                    &mut crumb,
                ),
            )
            .await;
            let observations = capture.observations.lock().unwrap();
            if matches!(case, "not_overflow" | "capture_stopped") {
                assert_eq!(result.unwrap(), ContextRecovery::NotOverflow);
                assert!(observations.is_empty());
                assert_eq!(serde_json::to_value(&history).unwrap(), before);
                continue;
            }
            let RecoveryObservation::Started(intent) = &observations[0] else {
                panic!("capture must precede mutation")
            };
            assert_eq!(intent.reason_key, "context_overflow_repair");
            assert_eq!(intent.algorithm_version, "whole-turn-recovery/v1");
            assert!(intent.budget > 0);
            if matches!(case, "start" | "complete" | "failure") {
                assert!(is_capture_stopped(&result.unwrap_err()));
            } else {
                assert_eq!(
                    result.unwrap(),
                    if floor {
                        ContextRecovery::Unrecoverable
                    } else {
                        ContextRecovery::Recovered
                    }
                );
            }
            if case == "start" {
                assert_eq!(observations.len(), 1);
                assert_eq!(serde_json::to_value(&history).unwrap(), before);
                continue;
            }
            assert_eq!(observations.len(), 2);
            match &observations[1] {
                RecoveryObservation::Completed(snapshot) => {
                    assert!(!floor);
                    assert_eq!(snapshot.history_has_trim_breadcrumb, Some(true));
                    let json = serde_json::to_string(&snapshot.messages).unwrap();
                    assert!(!json.contains("private injected memory"));
                    assert!(!json.contains("private system"));
                    assert!(json.contains("committed context summary"));
                    assert!(snapshot.messages.iter().any(|message| matches!(message,
                        ConversationMessage::AssistantToolCalls { reasoning_content: Some(reasoning), tool_calls, .. }
                            if reasoning == "provider replay reasoning" && tool_calls[0].extra_content.as_ref().unwrap()["signature"] == "opaque-replay")));
                    assert!(snapshot.messages.iter().any(|message| matches!(message,
                        ConversationMessage::ToolResults(results)
                            if results[0].tool_call_id == "call-repair" && results[0].success == Some(false) && results[0].content == "original tool output")));
                }
                RecoveryObservation::Failed(diagnostic) => {
                    assert!(floor);
                    assert!(diagnostic.contains("context_retention_floor_prevents_recovery"));
                    assert!(diagnostic.contains("maximum context length exceeded"));
                }
                RecoveryObservation::Started(_) => panic!("a repair has only one start"),
            }
        }
    }

    #[derive(Default)]
    struct TrimObserver(std::sync::Mutex<Vec<ObserverEvent>>);

    impl Observer for TrimObserver {
        fn record_event(&self, event: &ObserverEvent) {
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

    fn overflowing_history() -> Vec<ChatMessage> {
        let big = "x".repeat(4000);
        let mut h = vec![ChatMessage::system("system")];
        for i in 0..6 {
            h.push(ChatMessage::user(format!("turn {i} {big}").as_str()));
            h.push(ChatMessage::assistant(format!("reply {i} {big}").as_str()));
        }
        h
    }

    #[tokio::test]
    async fn recovery_observer_identifies_the_effective_turn() {
        let mut history = overflowing_history();
        let observer = TrimObserver::default();
        let recovered = super::try_recover_context_overflow(
            &mut None,
            &mut history,
            &anyhow::Error::msg("maximum context length exceeded"),
            1,
            None,
            None,
            &observer,
            limits(32_000),
            Some("effective-agent"),
            "turn-1",
            &mut false,
        )
        .await
        .expect("context recovery capture");
        assert_eq!(recovered, ContextRecovery::Recovered);
        let events = observer.0.lock().expect("trim events lock");
        assert!(events.iter().any(|event| matches!(
            event,
            ObserverEvent::HistoryTrimmed { agent_alias, turn_id, .. }
                if agent_alias.as_deref() == Some("effective-agent")
                    && turn_id.as_deref() == Some("turn-1")
        )));
    }

    fn limits(context_token_budget: usize) -> zeroclaw_config::schema::ResolvedContextLimits {
        zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: context_token_budget.max(32_000),
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
            context_token_budget,
        }
    }

    /// The `CompactingContext` lifecycle state is only reachable through this
    /// recovery path, so it must be exercised with a live draft channel rather
    /// than the `None` sender the other cases use — otherwise the state is
    /// never emitted by any test and only appears in the enumeration tables.
    #[tokio::test]
    async fn recovery_emits_compacting_context_lifecycle_to_the_draft_channel() {
        let mut history = overflowing_history();
        let err = anyhow::Error::msg("maximum context length exceeded");
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            None,
            Some(&delta_tx),
            &observer,
            limits(32_000),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::Recovered,
            "an overflowing history must trim and recover"
        );
        let delta = delta_rx
            .try_recv()
            .expect("context recovery must emit a lifecycle delta");
        assert!(
            matches!(
                delta,
                super::super::events::StreamDelta::Lifecycle(ProgressEvent::CompactingContext)
            ),
            "context recovery must emit the typed CompactingContext state, got {delta:?}"
        );
    }

    /// An unrelated provider error is not a compaction trigger at all.
    #[tokio::test]
    async fn unrecoverable_error_emits_no_compacting_context_lifecycle() {
        let mut history = vec![ChatMessage::system("system")];
        let err = anyhow::Error::msg("some unrelated provider failure");
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            None,
            Some(&delta_tx),
            &observer,
            limits(32_000),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::NotOverflow,
            "a non-overflow error must not report recovery"
        );
        assert!(
            delta_rx.try_recv().is_err(),
            "no lifecycle state may be emitted when compaction never ran"
        );
    }

    /// The case that matters for state accuracy: a genuine context overflow
    /// that cannot be trimmed, because a single oversized turn leaves nothing
    /// to drop. Recognizing the overflow must not announce compaction, or the
    /// user is told the agent is compacting when it provably cannot.
    #[tokio::test]
    async fn overflow_that_cannot_trim_emits_no_compacting_context_lifecycle() {
        // One system message plus a single user turn: `trim_to_recent_turns`
        // always keeps the current turn, so there is no whole turn to drop.
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("only turn {}", "x".repeat(40_000)).as_str()),
        ];
        let before = history.clone();
        let err = anyhow::Error::msg("maximum context length exceeded");
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            None,
            Some(&delta_tx),
            &observer,
            limits(32_000),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::Unrecoverable,
            "an overflow with a single turn cannot be recovered"
        );
        assert_eq!(
            history.len(),
            before.len(),
            "nothing was trimmable, so history must be unchanged"
        );
        assert!(
            delta_rx.try_recv().is_err(),
            "recognizing an overflow must not announce compaction that cannot happen"
        );
    }

    #[tokio::test]
    async fn recovery_emits_history_trimmed_event_on_trim() {
        let mut history = overflowing_history();
        let err = anyhow::Error::msg("maximum context length exceeded");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            Some(&tx),
            None,
            &observer,
            limits(32_000),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::Recovered,
            "an overflowing history must trim and recover"
        );
        // The retried history must carry the model-visible breadcrumb after the
        // leading system messages, matching the turn-boundary contract.
        let breadcrumb_text = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        assert!(
            history.iter().any(|m| m.content == breadcrumb_text),
            "recovery must insert the breadcrumb so the model sees the trim"
        );
        let event = rx.try_recv().expect("recovery must emit a TurnEvent");
        match event {
            zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
                dropped_messages,
                dropped_turns,
                kept_turns,
                reason,
                token_budget,
                tokens_before,
                tokens_after,
                tokens_before_source,
                tokens_after_source,
                unsatisfiable_floor: _,
                retained_context: _,
            } => {
                assert!(dropped_messages > 0, "must report dropped messages");
                assert!(dropped_turns > 0, "must report dropped turns");
                assert!(kept_turns >= 1, "must keep at least the current turn");
                assert_eq!(
                    reason,
                    crate::i18n::get_required_cli_string("history-trim-reason-recovery"),
                    "recovery must use a reason distinct from configured-budget trims: \
                     the trim target is tokens_now * 2/3, not the configured budget"
                );
                assert_eq!(
                    token_budget,
                    Some(32_000),
                    "recovery must report the configured budget when one is set"
                );
                assert!(
                    tokens_before.is_some_and(|before| before > tokens_after.unwrap_or(0)),
                    "pre-trim count must exceed post-trim count"
                );
                assert_eq!(
                    (tokens_before_source, tokens_after_source),
                    (
                        Some(zeroclaw_api::agent::TokenCountSource::Estimated),
                        Some(zeroclaw_api::agent::TokenCountSource::Estimated),
                    ),
                    "estimate-based recovery counts are marked estimated"
                );
                assert_eq!(
                    tokens_after,
                    Some(crate::agent::history::estimate_history_tokens(&history) as u64),
                    "tokens_after must describe the final recovered history (breadcrumb included)"
                );
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn recovery_below_configured_budget_does_not_claim_it_governed_the_trim() {
        // A provider can overflow at a token count below the configured
        // limit (e.g. the provider's own window is smaller than our
        // configured budget). The recovery trim target here is
        // tokens_now * 2/3, unrelated to the configured budget, so the
        // emitted reason must not read as a configured-budget trim even
        // though the configured budget is still reported for the contract.
        let mut history = overflowing_history();
        let tokens_now = estimate_history_tokens(&history);
        let configured_budget = tokens_now * 4; // configured limit far above the overflow point
        let err = anyhow::Error::msg("maximum context length exceeded");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            Some(&tx),
            None,
            &observer,
            limits(configured_budget),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::Recovered,
            "an overflowing history must trim and recover"
        );
        let event = rx.try_recv().expect("recovery must emit a TurnEvent");
        match event {
            zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
                reason,
                token_budget,
                ..
            } => {
                assert_eq!(
                    reason,
                    crate::i18n::get_required_cli_string("history-trim-reason-recovery"),
                    "a below-configured-limit overflow must not be reported as a \
                     configured-budget trim"
                );
                assert_eq!(
                    token_budget,
                    Some(configured_budget as u64),
                    "the configured limit is still reported for the #9619 contract"
                );
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn recovery_with_enforcement_disabled_reports_no_budget() {
        // `context_token_budget == 0` means configured enforcement is
        // disabled. A provider overflow can still trigger recovery in this
        // state; the emitted event must not claim a nonsensical "0-token
        // budget" governed the trim.
        let mut history = overflowing_history();
        let err = anyhow::Error::msg("maximum context length exceeded");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            Some(&tx),
            None,
            &observer,
            limits(0),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::Recovered,
            "an overflowing history must trim and recover"
        );
        let event = rx.try_recv().expect("recovery must emit a TurnEvent");
        match event {
            zeroclaw_api::agent::TurnEvent::HistoryTrimmed { token_budget, .. } => {
                assert_eq!(
                    token_budget, None,
                    "disabled enforcement must not report a 0-token budget as governing"
                );
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn floor_exceeds_budget_single_turn_does_not_recover() {
        // the system prompt + tool definitions alone dominate
        // the budget and only one turn exists. Recovery must NOT loop — it
        // returns false (nothing left to drop) so the caller breaks instead of
        // re-running the same turn forever.
        let big = "x".repeat(8000);
        let mut history = vec![
            ChatMessage::system(format!("system {big}").as_str()),
            ChatMessage::user("only turn"),
            ChatMessage::assistant("reply"),
        ];
        let err = anyhow::Error::msg("maximum context length exceeded");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            Some(&tx),
            None,
            &observer,
            limits(100),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::Unrecoverable,
            "single-turn floor overflow must not retry (no #5808 loop)"
        );
        assert!(
            rx.try_recv().is_err(),
            "no trim event when nothing can be dropped"
        );
        // The system floor must dominate the recovery budget — this is what
        // makes the new remediation branch fire.
        assert!(
            crate::agent::history::estimate_system_floor_tokens(&history)
                >= estimate_history_tokens(&history) * 2 / 3,
            "system floor should dominate the recovery budget in the #5808 case"
        );
    }

    #[tokio::test]
    async fn non_overflow_error_is_not_recovered_and_emits_nothing() {
        let mut history = overflowing_history();
        let err = anyhow::Error::msg("some unrelated provider error");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let observer = NoopObserver;

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            Some(&tx),
            None,
            &observer,
            limits(32_000),
            &mut false,
        )
        .await;

        assert_eq!(
            recovered,
            ContextRecovery::NotOverflow,
            "a non-overflow error must not trigger recovery"
        );
        assert!(rx.try_recv().is_err(), "no event on the non-overflow path");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn floor_exceeds_budget_emits_event_with_resolved_budget_and_remediation() {
        // Serialize against the broadcast-hook tests for the whole test: we drive
        // `record!` -> LogCaptureLayer -> broadcast hook, and a parallel
        // `clear_broadcast_hook` would otherwise drop our event.
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();

        // System prompt + tool definitions dominate; a single turn means nothing
        // can be trimmed, so the floor-dominates-budget remediation branch fires.
        let big = "x".repeat(8000);
        let mut history = vec![
            ChatMessage::system(format!("system {big}").as_str()),
            ChatMessage::user("only turn"),
            ChatMessage::assistant("reply"),
        ];
        let err = anyhow::Error::msg("maximum context length exceeded");
        let observer = NoopObserver;
        let budget = 100usize;

        // Drain any pre-existing broadcast traffic from parallel tests.
        while rx.try_recv().is_ok() {}

        let recovered = try_recover_context_overflow(
            &mut None,
            &mut history,
            &err,
            1,
            None,
            None,
            &observer,
            limits(budget),
            &mut false,
        )
        .await;
        assert_eq!(
            recovered,
            ContextRecovery::Unrecoverable,
            "floor-dominates overflow must not recover"
        );

        // Read the emitted `context_floor_exceeds_budget` record within a 2s
        // deadline, tolerating `Lagged` from parallel broadcast traffic.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let record = loop {
            if std::time::Instant::now() >= deadline {
                panic!("did not observe the context_floor_exceeds_budget record in time");
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    if value
                        .get("attributes")
                        .and_then(|a| a.get("error_key"))
                        .and_then(|v| v.as_str())
                        == Some("context_floor_exceeds_budget")
                    {
                        break value;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    panic!("broadcast closed before the record arrived")
                }
                Err(_elapsed) => {}
            }
        };

        let attrs = record.get("attributes").expect("record carries attributes");
        // The recorded budget is the RESOLVED budget passed in, not the local
        // 2/3-of-current recovery budget.
        assert_eq!(
            attrs.get("budget").and_then(|v| v.as_u64()),
            Some(budget as u64),
            "emitted budget must be the resolved effective budget"
        );
        assert!(
            attrs.get("system_floor").and_then(|v| v.as_u64()).unwrap() >= budget as u64,
            "system_floor must meet or exceed the resolved budget in this branch"
        );
        // The visible message names the resolved budget and the runtime-profile
        // surface, and never the inert agent.max_context_tokens wording.
        let message = record
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            message.contains("100"),
            "remediation message must name the resolved budget: {message}"
        );
        assert!(
            message.contains("[runtime_profiles"),
            "remediation message must name the runtime-profile surface: {message}"
        );
        assert!(
            !message.contains("agent.max_context_tokens"),
            "remediation message must not reference the inert knob: {message}"
        );

        zeroclaw_log::clear_broadcast_hook();
    }
}

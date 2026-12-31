//! Transfer an entrance-bound command into the existing RPC execution task.
//! The native port owns durable admission; this adapter owns no store or policy.

use super::{StreamedTurnError, StreamedTurnSuccess};
use std::future::Future;
use std::sync::Arc;
use zeroclaw_api::session_events::capture::{
    EngineTurnInput, SessionExecutionPort, current_engine_input, current_provider_admission,
    current_session_execution, scope_session_execution,
};

pub(super) struct NativeTurnBinding {
    session: Arc<dyn SessionExecutionPort>,
    input: EngineTurnInput,
}

impl NativeTurnBinding {
    /// Restore the committed projection and drain only verified effect-free
    /// accepted inputs. Completed tools and external effects are never replayed.
    pub(super) async fn restore_agent(
        &mut self,
        agent: &mut super::Agent,
        request: &mut super::TurnRequest,
    ) -> anyhow::Result<()> {
        if let Some(admit) = request.admission.as_mut() {
            admit(agent)?;
        }
        let pending = self
            .session
            .pending_inputs(
                request.attribution.model_provider.clone(),
                request.attribution.model.clone(),
            )
            .await?;
        for mut input in pending {
            self.restore_projection(agent).await?;
            let (_, provider, model) = agent.attribution_fields();
            input.provider_ref = provider;
            input.model = model;
            let materialize = request
                .recovery
                .as_ref()
                .ok_or_else(|| anyhow::Error::msg("native_rpc_recovery_materializer_missing"))?;
            let accepted = input.clone();
            let cancel = request.cancel.clone();
            let session_id = request.attribution.session_id.clone();
            let cost_context = request.cost_context.clone();
            let admission = &mut request.admission;
            let engine = async {
                let prompt = materialize(accepted).await?;
                if let Some(admit) = admission.as_mut() {
                    admit(agent)?;
                }
                let (events, mut receiver) = tokio::sync::mpsc::channel(64);
                let turn = agent.turn_streamed_with_steering_state(
                    &prompt.content,
                    events,
                    Some(cancel),
                    None,
                );
                let (result, ()) =
                    tokio::join!(turn, async { while receiver.recv().await.is_some() {} });
                result
                    .map(|value| value.response)
                    .map_err(|value| value.error)
            };
            scope_session_execution(
                self.session.clone(),
                crate::agent::loop_::scope_session_id(
                    session_id,
                    super::TOOL_LOOP_COST_TRACKING_CONTEXT
                        .scope(cost_context, self.session.execute(input, Box::pin(engine))),
                ),
            )
            .await?;
        }
        self.restore_projection(agent).await?;
        let (_, provider, model) = agent.attribution_fields();
        self.input.provider_ref = provider.clone();
        self.input.model = model.clone();
        request.attribution.model_provider = provider;
        request.attribution.model = model;
        Ok(())
    }

    async fn restore_projection(&self, agent: &mut super::Agent) -> anyhow::Result<()> {
        let prompt_attachments = if let Some(reader) = self.session.history_reader() {
            let summary = reader.current().await?;
            zeroclaw_infra::session_prompts::render_session_prompts(
                &zeroclaw_infra::session_prompts::prompts_from_fields(&summary.fields),
            )
        } else {
            String::new()
        };
        agent.set_session_prompt_attachments(prompt_attachments);
        if let Some(selection) = self.session.restore_model_override().await? {
            agent.restore_session_model_selection(selection)?;
        }
        if let Some(context) = self.session.restore_context().await? {
            agent.restore_session_context(context)?;
        }
        Ok(())
    }

    /// Capture a pending host command, before its execution task is spawned.
    /// An already-admitted engine cannot acquire the same foreground lane again.
    pub(super) fn current() -> anyhow::Result<Option<Self>> {
        match (current_session_execution(), current_engine_input()) {
            (None, None) => Ok(None),
            (Some(session), Some(input)) => {
                anyhow::ensure!(
                    current_provider_admission().is_none(),
                    "native_rpc_turn_already_admitted"
                );
                Ok(Some(Self { session, input }))
            }
            _ => anyhow::bail!("native_rpc_turn_binding_incomplete"),
        }
    }

    pub(super) async fn execute(
        self,
        engine: impl Future<Output = Result<StreamedTurnSuccess, StreamedTurnError>> + Send,
    ) -> Result<StreamedTurnSuccess, StreamedTurnError> {
        let mut observed = None;
        let recorded = scope_session_execution(
            self.session.clone(),
            self.session.execute(
                self.input,
                Box::pin(async {
                    match engine.await {
                        Ok(success) => {
                            let response = success.response.clone();
                            observed = Some(Ok(success));
                            Ok(response)
                        }
                        Err(failure) => {
                            observed =
                                Some(Err((failure.committed_response, failure.new_messages)));
                            Err(failure.error)
                        }
                    }
                }),
            ),
        )
        .await;
        match recorded {
            Ok(response) => match observed {
                Some(Ok(success)) => Ok(success),
                Some(Err((committed_response, new_messages))) => Err(StreamedTurnError {
                    error: anyhow::Error::msg("native_rpc_failed_engine_reported_complete"),
                    committed_response,
                    new_messages,
                }),
                None => Ok(StreamedTurnSuccess {
                    response,
                    new_messages: Vec::new(),
                    provider_name: String::new(),
                    model: String::new(),
                    final_context_limits: None,
                    safeguard_fallback: None,
                }),
            },
            Err(error) => {
                let (committed_response, new_messages) = match observed {
                    Some(Ok(success)) => (success.response, success.new_messages),
                    Some(Err(partial)) => partial,
                    None => (String::new(), Vec::new()),
                };
                Err(StreamedTurnError {
                    error,
                    committed_response,
                    new_messages,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};
    use zeroclaw_api::session_events::capture::{
        EngineInputPart, EngineTurnFuture, ProviderAdmissionPort, ProviderDispatchIntent,
        ProviderObservationPort, SessionContextPort, SessionControlPort, scope_engine_input,
        scope_provider_capture,
    };

    #[derive(Clone, Copy)]
    enum Mode {
        Execute,
        Replay,
        Refuse,
        CommitFailure,
        MaskEngineFailure,
    }

    struct Execution {
        mode: Mode,
    }

    #[async_trait::async_trait]
    impl SessionContextPort for Execution {}
    #[async_trait::async_trait]
    impl SessionControlPort for Execution {}

    #[async_trait::async_trait]
    impl SessionExecutionPort for Execution {
        async fn execute(
            &self,
            input: EngineTurnInput,
            engine: EngineTurnFuture<'_>,
        ) -> anyhow::Result<String> {
            match self.mode {
                Mode::Replay => Ok("recorded answer".into()),
                Mode::Refuse => anyhow::bail!("fixture_admission_refused"),
                Mode::Execute => scope_engine_input(input, engine).await,
                Mode::CommitFailure => {
                    scope_engine_input(input, engine).await?;
                    anyhow::bail!("fixture_commit_failed")
                }
                Mode::MaskEngineFailure => {
                    let _ = scope_engine_input(input, engine).await;
                    Ok("incorrectly reported complete".into())
                }
            }
        }
    }

    #[async_trait::async_trait]
    impl ProviderAdmissionPort for Execution {
        async fn admit(
            &self,
            _intent: ProviderDispatchIntent,
        ) -> anyhow::Result<Arc<dyn ProviderObservationPort>> {
            anyhow::bail!("provider_not_expected")
        }
    }

    fn input() -> EngineTurnInput {
        EngineTurnInput {
            execution_workspace: None,
            turn_id: "fixture-turn".into(),
            agent_alias: Some("fixture-agent".into()),
            ingress: zeroclaw_api::ingress::IngressContext::interactive(),
            reply_route: None,
            parts: vec![
                EngineInputPart::Text("hello".into()),
                EngineInputPart::Opaque {
                    type_name: "fixture-content".into(),
                    body: serde_json::json!({"value": 42}),
                },
            ],
            provider_ref: "fixture-provider".into(),
            model: "fixture-model".into(),
        }
    }

    fn success() -> StreamedTurnSuccess {
        let mut message = ChatMessage::assistant("answer");
        message.reasoning_content = Some("retained reasoning".into());
        StreamedTurnSuccess {
            response: "answer".into(),
            new_messages: vec![ConversationMessage::Chat(message)],
            provider_name: "fixture-provider".into(),
            model: "fixture-model".into(),
            final_context_limits: None,
            safeguard_fallback: None,
        }
    }

    async fn bind(mode: Mode) -> NativeTurnBinding {
        let execution: Arc<dyn SessionExecutionPort> = Arc::new(Execution { mode });
        scope_session_execution(
            execution,
            scope_engine_input(input(), async { NativeTurnBinding::current() }),
        )
        .await
        .unwrap()
        .expect("native binding")
    }

    #[tokio::test]
    async fn spawned_execution_transfers_the_bound_port_and_complete_input() {
        let binding = bind(Mode::Execute).await;
        let expected = binding.session.clone();
        let task = zeroclaw_spawn::spawn!(async move {
            assert!(current_session_execution().is_none());
            assert!(current_engine_input().is_none());
            binding
                .execute(async move {
                    assert!(Arc::ptr_eq(
                        &expected,
                        &current_session_execution().expect("execution scope"),
                    ));
                    let observed = current_engine_input().expect("command scope");
                    assert_eq!(observed.turn_id, "fixture-turn");
                    assert!(matches!(
                        &observed.parts[1],
                        EngineInputPart::Opaque { type_name, body }
                            if type_name == "fixture-content" && body["value"] == 42
                    ));
                    Ok(success())
                })
                .await
        });
        let result = task.await.unwrap().unwrap();
        assert_eq!(result.response, "answer");
        assert_eq!(result.provider_name, "fixture-provider");
        assert_eq!(
            serde_json::to_value(result.new_messages).unwrap(),
            serde_json::to_value(success().new_messages).unwrap(),
        );
    }

    #[tokio::test]
    async fn replay_and_refusal_never_poll_the_engine() {
        let replay = bind(Mode::Replay)
            .await
            .execute(async { panic!("replay must not execute effects") })
            .await
            .unwrap();
        assert_eq!(replay.response, "recorded answer");
        assert!(replay.new_messages.is_empty());

        let refused = bind(Mode::Refuse)
            .await
            .execute(async { panic!("refusal must not execute effects") })
            .await
            .unwrap_err();
        assert_eq!(refused.error.to_string(), "fixture_admission_refused");
    }

    #[tokio::test]
    async fn commit_failure_preserves_the_engine_output_and_structured_messages() {
        let failed = bind(Mode::CommitFailure)
            .await
            .execute(async { Ok(success()) })
            .await
            .unwrap_err();
        assert_eq!(failed.error.to_string(), "fixture_commit_failed");
        assert_eq!(failed.committed_response, "answer");
        assert_eq!(
            serde_json::to_value(failed.new_messages).unwrap(),
            serde_json::to_value(success().new_messages).unwrap(),
        );
    }

    #[tokio::test]
    async fn engine_refusal_keeps_its_type_and_partial_messages() {
        for mode in [Mode::Execute, Mode::MaskEngineFailure] {
            let failed = bind(mode)
                .await
                .execute(async {
                    Err(StreamedTurnError {
                        error: super::super::TurnRefusal {
                            code: zeroclaw_api::jsonrpc::error_codes::FORBIDDEN,
                            message: "fixture_refusal".into(),
                        }
                        .into(),
                        committed_response: "partial".into(),
                        new_messages: success().new_messages,
                    })
                })
                .await
                .unwrap_err();
            assert_eq!(failed.committed_response, "partial");
            assert!(!failed.new_messages.is_empty());
            if matches!(mode, Mode::Execute) {
                assert!(failed.error.is::<super::super::TurnRefusal>());
            } else {
                assert_eq!(
                    failed.error.to_string(),
                    "native_rpc_failed_engine_reported_complete",
                );
            }
        }
    }

    #[tokio::test]
    async fn incomplete_and_already_admitted_bindings_are_refused() {
        let execution = Arc::new(Execution {
            mode: Mode::Execute,
        });
        assert!(NativeTurnBinding::current().unwrap().is_none());
        assert!(
            scope_session_execution(execution.clone(), async { NativeTurnBinding::current() })
                .await
                .is_err()
        );
        assert!(
            scope_engine_input(input(), async { NativeTurnBinding::current() })
                .await
                .is_err()
        );
        assert!(
            scope_provider_capture(
                execution.clone(),
                scope_session_execution(
                    execution,
                    scope_engine_input(input(), async { NativeTurnBinding::current() }),
                ),
            )
            .await
            .is_err()
        );
    }
}

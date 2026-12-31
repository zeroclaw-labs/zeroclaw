use super::*;
use zeroclaw_api::attribution::{Attributable, Role};
use zeroclaw_api::session_events::capture::{
    ProviderAdmissionPort, ProviderDispatchIntent, ProviderObservationPort, scope_provider_capture,
};
use zeroclaw_api::session_events::payloads::{StoredPayload, content_leaf, nested_refs};
use zeroclaw_infra::session_events::open_event_store;

struct FixtureAdmission {
    store: Arc<dyn SessionEventStore>,
    stream: SessionStreamId,
    branch: BranchId,
    turn: TurnId,
    context_event_id: EventId,
}

struct FixtureObservation {
    admission: Arc<FixtureAdmission>,
    invocation: InvocationId,
    started_event_id: EventId,
}

#[async_trait::async_trait]
impl ProviderAdmissionPort for FixtureAdmission {
    async fn admit(
        &self,
        intent: ProviderDispatchIntent,
    ) -> anyhow::Result<Arc<dyn ProviderObservationPort>> {
        let messages = PayloadRecord::json("session.conversation/v1", &intent.messages)?;
        let tools = PayloadRecord::json("session.bytes/v1", &intent.tools)?;
        let request = PayloadRecord::json(
            "session.request/v1",
            &serde_json::json!({
                "messages_ref": StoredPayloadRef::from(&messages),
                "tools_ref": StoredPayloadRef::from(&tools),
                "temperature": intent.temperature,
                "thinking": intent.thinking,
                "tool_round_policy": intent.tool_round_policy,
            }),
        )?;
        let route = PayloadRecord::json(
            "session.route/v1",
            &serde_json::json!({
                "actual_dispatch": {
                    "provider_ref": intent.provider_ref,
                    "model": intent.model,
                }
            }),
        )?;
        let invocation = InvocationId::new();
        let mut prepared = SessionEvent::typed(
            self.stream,
            EventData::ProviderRequestPrepared {
                context_event_id: self.context_event_id.clone(),
                request_ref: StoredPayloadRef::from(&request),
                route_attribution_ref: StoredPayloadRef::from(&route),
                purpose: ProviderPurpose::Main,
            },
            EventActor::System {
                component: "provider_capture_fixture".into(),
            },
        )?;
        prepared.branch_id = Some(self.branch.clone());
        prepared.turn_id = Some(self.turn.clone());
        prepared.invocation_id = Some(invocation.clone());
        let mut started = SessionEvent::typed(
            self.stream,
            EventData::ProviderAttemptStarted {
                prepared_event_id: prepared.event_id.clone(),
                previous_attempt_event_id: intent.previous_attempt_event_id,
                idempotency_ref: None,
            },
            prepared.actor.clone(),
        )?;
        started.branch_id = prepared.branch_id.clone();
        started.turn_id = prepared.turn_id.clone();
        started.invocation_id = Some(invocation.clone());
        let head = self.store.head(&self.stream)?;
        self.store.append_batch(AppendRequest {
            stream_id: self.stream,
            expected_head: head,
            idempotency_key: format!("fixture-provider-start:{}", started.event_id),
            events: vec![prepared, started.clone()],
            payloads: vec![messages, tools, request, route],
            erasure_reference_commitment: None,
        })?;
        Ok(Arc::new(FixtureObservation {
            admission: Arc::new(self.clone()),
            invocation,
            started_event_id: started.event_id,
        }))
    }
}

impl Clone for FixtureAdmission {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            stream: self.stream,
            branch: self.branch.clone(),
            turn: self.turn.clone(),
            context_event_id: self.context_event_id.clone(),
        }
    }
}

#[async_trait::async_trait]
impl ProviderObservationPort for FixtureObservation {
    fn started_event_id(&self) -> EventId {
        self.started_event_id.clone()
    }

    async fn observe(
        &self,
        data: EventData,
        payloads: Vec<PayloadRecord>,
    ) -> anyhow::Result<AppendReceipt> {
        let mut event = SessionEvent::typed(
            self.admission.stream,
            data,
            EventActor::System {
                component: "provider_capture_fixture".into(),
            },
        )?;
        event.branch_id = Some(self.admission.branch.clone());
        event.turn_id = Some(self.admission.turn.clone());
        event.invocation_id = Some(self.invocation.clone());
        let head = self.admission.store.head(&self.admission.stream)?;
        Ok(self.admission.store.append_batch(AppendRequest {
            stream_id: self.admission.stream,
            expected_head: head,
            idempotency_key: format!("fixture-provider-observe:{}", event.event_id),
            events: vec![event],
            payloads,
            erasure_reference_commitment: None,
        })?)
    }
}

struct DelayedObservationPort {
    inner: Arc<dyn ProviderObservationPort>,
    completed: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl ProviderObservationPort for DelayedObservationPort {
    fn started_event_id(&self) -> EventId {
        self.inner.started_event_id()
    }
    async fn observe(
        &self,
        data: EventData,
        payloads: Vec<PayloadRecord>,
    ) -> anyhow::Result<AppendReceipt> {
        if matches!(data, EventData::ProviderResponseProgressObserved { .. }) {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let receipt = self.inner.observe(data, payloads).await?;
            self.completed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(receipt);
        }
        self.inner.observe(data, payloads).await
    }
}

#[tokio::test]
async fn acp_exchange_captures_native_activity_and_settles_writes_before_deadlines() {
    use crate::acp_cli::protocol::{
        self as acp, AcpPermissionPolicy, AcpPromptContent, OneshotPrompt,
    };
    use tokio::io::AsyncReadExt;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for mode in ["complete", "remote_error", "invalid", "closed", "timeout"] {
            let h = Harness::new(backend);
            let provider = Leaf {
                store: h.store.clone(),
                stream: h.stream,
                error: false,
            };
            let mut recorder = scope_provider_capture(
                h.admission.clone(),
                Recorder::begin(
                    &provider,
                    intent(&provider, "fixture", &[], None, None, None),
                ),
            )
            .await
            .expect("admission");
            let committed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            if mode == "timeout" {
                let recording = recorder.as_mut().expect("recorder");
                recording.port = Arc::new(DelayedObservationPort {
                    inner: recording.port.clone(),
                    completed: committed.clone(),
                });
            }
            let update = |kind: &str, content: serde_json::Value| {
                serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"fixture-session", "update":{"sessionUpdate":kind, "content":content}}
                })
            };
            let mut frames = vec![
                serde_json::json!({"jsonrpc":"2.0", "id":1, "result":{"protocolVersion":zeroclaw_api::jsonrpc::ACP_PROTOCOL_VERSION, "authMethods":[{"id":"not-history-auth"}]}}),
                serde_json::json!({"jsonrpc":"2.0", "id":2, "result":{"sessionId":"fixture-session"}}),
                serde_json::json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"other-session", "update":{"sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":"wrong-session"}}}}),
                update(
                    "agent_message_chunk",
                    serde_json::json!({"type":"text", "text":"progress "}),
                ),
                serde_json::json!({"jsonrpc":"2.0", "method":"session/request_permission", "id":9, "params":{"sessionId":"fixture-session", "toolCall":{"toolCallId":"native-call"}, "options":[{"kind":"allow_once", "optionId":"allow-fixture"},{"kind":"reject_once", "optionId":"reject-fixture"}]}}),
                serde_json::json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"fixture-session", "update":{"sessionUpdate":"tool_call", "toolCallId":"native-call", "status":"in_progress", "rawInput":{"value":7}}}}),
                update(
                    "agent_thought_chunk",
                    serde_json::json!({"type":"text", "text":"think\n", "opaque":"signature\n"}),
                ),
                update(
                    "agent_message_chunk",
                    serde_json::json!({"type":"image", "data":"AAEC", "mimeType":"image/png", "future_image":7}),
                ),
                serde_json::json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"fixture-session", "update":{"sessionUpdate":"tool_call_update", "toolCallId":"native-call", "status":"completed", "rawOutput":{"value":7}}}}),
                serde_json::json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"fixture-session", "update":{"sessionUpdate":"usage_update", "used":120, "size":4096, "cost":{"amount":0.01, "currency":"USD"}}}}),
                serde_json::json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"fixture-session", "update":{"sessionUpdate":"future_update", "future_field":7}}}),
                update(
                    "agent_message_chunk",
                    serde_json::json!({"type":"text", "text":"  answer\n", "future_text":7}),
                ),
            ];
            if mode == "complete" {
                frames.push(serde_json::json!({"jsonrpc":"2.0", "id":3, "result":{"stopReason":"end_turn", "future_result":7}}));
            } else if mode == "remote_error" {
                frames.push(serde_json::json!({"jsonrpc":"2.0", "id":3, "error":{"code":"future.error", "message":"opaque remote detail", "data":{"future_error":7}}}));
            }
            let mut bytes = frames
                .into_iter()
                .map(|frame| format!("{frame}\n"))
                .collect::<String>();
            if mode == "invalid" {
                bytes.push_str("{broken-json\n");
            }
            let (mut stdin, mut received) = tokio::io::duplex(65536);
            let prompt = [AcpPromptContent::Text("fixture".into())];
            let request = OneshotPrompt {
                prompt: &prompt,
                cwd: std::path::Path::new("/"),
                permission_policy: AcpPermissionPolicy::RejectOnce,
                max_stdout_bytes: acp::DEFAULT_ACP_STDOUT_LIMIT_BYTES,
                session_meta: None,
                model: None,
                session_check: None,
                failure_marker: None,
            };
            let budget =
                std::time::Duration::from_millis(if mode == "timeout" { 100 } else { 5000 });
            let result = scope_adapter_capture(
                &mut recorder,
                acp::scope_deadline(
                    budget,
                    acp::run_oneshot_prompt(
                        &mut stdin,
                        std::io::Cursor::new(bytes.into_bytes()),
                        &request,
                        |_| Ok(None),
                    ),
                ),
            )
            .await;
            drop(stdin);
            let mut sent = String::new();
            received
                .read_to_string(&mut sent)
                .await
                .expect("sent frames");
            let recording = recorder.as_mut().expect("restored recorder");
            match result {
                Ok(text) => {
                    assert_eq!(mode, "complete");
                    assert_eq!(text, "answer");
                    recording.text_response(&text).await.expect("complete");
                }
                Err(error) => {
                    assert_ne!(mode, "complete");
                    if mode == "remote_error" {
                        assert!(!error.to_string().contains("opaque remote detail"));
                    }
                    let error = anyhow::Error::new(acp::LabeledAcpError {
                        flavor: acp::AcpCliFlavor {
                            label: "Fixture",
                            key_prefix: "fixture",
                        },
                        error,
                    });
                    recording.error(&error).await.expect("terminal");
                }
            }
            let events = h.events();
            let (reference, diagnostic) = match &events.last().expect("terminal").body.data {
                EventData::ProviderAttemptCompleted { response_ref, .. } => (response_ref, None),
                EventData::ProviderAttemptFailed {
                    partial_response_ref: Some(reference),
                    error_ref,
                    ..
                } => {
                    assert_eq!(mode, "remote_error");
                    (reference, Some(error_ref))
                }
                EventData::InvocationOutcomeUnknown {
                    observed_partial_ref: Some(reference),
                    error_ref,
                    ..
                } => {
                    assert!(["invalid", "closed", "timeout"].contains(&mode));
                    (reference, error_ref.as_ref())
                }
                _ => panic!("unexpected terminal event"),
            };
            let stored: ProviderResponsePayload = h.payload(reference);
            let mut text = Vec::new();
            let mut evidence = String::new();
            for block in &stored.blocks {
                match block {
                    ResponseBlock::Text { text_ref } => text.extend(h.bytes(text_ref)),
                    ResponseBlock::Reasoning {
                        payload_ref,
                        completion,
                        ..
                    } => {
                        assert_eq!(*completion, ContentCompletion::Partial);
                        let value: serde_json::Value = h.payload(payload_ref);
                        assert_eq!(value["content"]["opaque"], "signature\n");
                        evidence.push_str(&value.to_string());
                    }
                    ResponseBlock::Other { body_ref, .. } => {
                        evidence.push_str(&h.payload::<serde_json::Value>(body_ref).to_string())
                    }
                    ResponseBlock::Media {
                        received: MediaReceived::Captured { representation_ref },
                        ..
                    } => assert_eq!(h.bytes(representation_ref), [0, 1, 2]),
                    ResponseBlock::ToolCall { .. } => {
                        panic!("provider-native work must not become local proposals")
                    }
                    _ => panic!("unexpected media representation"),
                }
            }
            if mode == "timeout" {
                assert!(
                    committed.load(std::sync::atomic::Ordering::SeqCst),
                    "inflight write was not cancelled"
                );
                assert_eq!(text, b"progress ");
            } else {
                assert_eq!(
                    text, b"progress   answer\n",
                    "display projection must not be appended again"
                );
                for event in &events {
                    if let EventData::ProviderResponseProgressObserved { observation_ref } =
                        &event.body.data
                    {
                        let observation: ProviderObservationPayload = h.payload(observation_ref);
                        for operation in observation.operations {
                            if let ProviderObservation::MetadataObserved { metadata_ref } =
                                operation
                            {
                                evidence.push_str(
                                    &h.payload::<serde_json::Value>(&metadata_ref).to_string(),
                                );
                            }
                        }
                    }
                }
                for field in [
                    "provider_permission_request",
                    "selected",
                    "sent",
                    "reject-fixture",
                    "future_image",
                    "future_text",
                    "future_field",
                    "usage_update",
                    "rawInput",
                    "rawOutput",
                ] {
                    assert!(evidence.contains(field), "missing {field}");
                }
                assert!(
                    sent.contains("reject-fixture"),
                    "existing permission policy is unchanged"
                );
                assert!(!evidence.contains("not-history-auth"));
            }
            if let Some(reference) = diagnostic {
                let diagnostic: ProviderDiagnostic = h.payload(reference);
                assert_eq!(
                    diagnostic.error_key,
                    match mode {
                        "timeout" => "provider_response_timeout",
                        "invalid" => "provider_decode_error",
                        "remote_error" => "provider_protocol_error",
                        _ => "provider_outcome_unresolved",
                    }
                );
            } else {
                let finish: serde_json::Value =
                    h.payload(stored.finish_evidence_ref.as_ref().expect("finish"));
                assert_eq!(finish["stop_reason"], "end_turn");
                assert!(evidence.contains("future_result"));
            }
            assert!(
                !String::from_utf8(text)
                    .expect("text")
                    .contains("wrong-session")
            );
        }
    }
}

#[tokio::test]
async fn bedrock_wire_capture_retains_signed_content_and_cache_usage() {
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    let app = axum::Router::new().route("/{mode}", axum::routing::post(
        |axum::extract::Path(mode): axum::extract::Path<String>, axum::Json(body): axum::Json<serde_json::Value>| async move {
            if mode == "structured" {
                assert_eq!(body["messages"][1]["content"], serde_json::json!([
                    {"reasoningContent":{"reasoningText":{"text":"master text\n", "signature":"master signature\n"}}},
                    {"reasoningContent":{"reasoningText":{"text":"think\n", "signature":"opaque\n signature"}}},
                    {"reasoningContent":{"redactedContent":"AAEC"}},
                    {"text":"working"},
                    {"toolUse":{"toolUseId":"incoming-call", "name":"fixture", "input":{}}}
                ]));
            }
            if mode == "error" {
                return axum::response::IntoResponse::into_response((
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    axum::Json(serde_json::json!({"message":"fixture limit"})),
                ));
            }
            let content = serde_json::json!([
                {"reasoningContent":{"reasoningText":{"text":"think\n", "signature":"opaque\n signature", "future_reasoning":7}}},
                {"reasoningContent":{"redactedContent":"AAEC", "future_redacted":7}},
                {"text":"  answer\n", "future_text":7},
                {"toolUse":{"toolUseId":"call-fixture", "name":"fixture_tool", "input":{"value":7}, "future_tool":7}},
                {"image":{"format":"png", "source":{"bytes":"AAEC"}, "future_image":7}},
                {"video":{"format":"mp4", "source":{"s3Location":{"uri":"s3://fixture/video", "bucketOwner":"fixture-owner"}}}},
                {"future_block":{"value":"retain"}}
            ]);
            axum::response::IntoResponse::into_response(axum::Json(serde_json::json!({
                "output":{"message":{"role":"assistant", "content":content, "future_message":7}, "future_output":7},
                "stopReason":"tool_use", "metrics":{"latencyMs":7}, "future_response":7,
                "usage":{"inputTokens":120, "outputTokens":40, "cacheReadInputTokens":50,
                    "cacheWriteInputTokens":20, "totalTokens":160, "cacheDetails":[{"inputTokens":20, "ttl":"5m"}]}
            })))
        }
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = ::zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for mode in ["structured", "system", "history", "tools", "error"] {
            let h = Harness::new(backend);
            let provider = crate::bedrock::BedrockModelProvider::builder("fixture")
                .bearer_token("fixture-credential")
                .build()
                .with_test_endpoint(&format!("http://{address}/{mode}"));
            let mut messages = vec![ChatMessage::user("fixture")];
            if mode == "structured" {
                let reasoning = [
                    serde_json::json!({"text":"master text\n", "signature":"master signature\n"}),
                    serde_json::json!({"reasoningContent":{"reasoningText":{"text":"think\n", "signature":"opaque\n signature", "future_reasoning":7}}}),
                    serde_json::json!({"reasoningContent":{"redactedContent":"AAEC", "future_redacted":7}}),
                ];
                messages.push(ChatMessage::assistant_tool_calls(
                    "working",
                    vec![zeroclaw_api::model_provider::ToolCall {
                        id: "incoming-call".into(),
                        name: "fixture".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    Some(
                        reasoning
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                ));
                messages.push(ChatMessage::tool_result(
                    zeroclaw_api::model_provider::ToolResultMessage {
                        tool_call_id: "incoming-call".into(),
                        tool_name: "fixture".into(),
                        content: "done".into(),
                        success: Some(true),
                        attachments: Vec::new(),

                        session_prompt_tool_result: false,
                    },
                ));
            }
            scope_provider_capture(h.admission.clone(), async {
                let dispatch = ProviderDispatch::from_ref(&provider);
                match mode {
                    "error" => {
                        let error = dispatch
                            .chat(
                                ChatRequest {
                                    thinking_level: None,
                                    messages: &messages,
                                    tools: None,
                                    thinking: None,
                                },
                                "fixture",
                                None,
                            )
                            .await
                            .expect_err("HTTP failure");
                        assert!(
                            error
                                .chain()
                                .any(|cause| cause.is::<crate::dispatch::ProviderHttpFailure>())
                        );
                    }
                    "system" => assert_eq!(
                        dispatch
                            .chat_with_system(None, "fixture", "fixture", None)
                            .await
                            .expect("text"),
                        "answer"
                    ),
                    "history" => assert_eq!(
                        dispatch
                            .chat_with_history(&messages, "fixture", None)
                            .await
                            .expect("text"),
                        "answer"
                    ),
                    _ => {
                        let response = if mode == "tools" {
                            dispatch
                                .chat_with_tools(&messages, &[], "fixture", None)
                                .await
                        } else {
                            dispatch
                                .chat(
                                    ChatRequest {
                                        thinking_level: None,
                                        messages: &messages,
                                        tools: None,
                                        thinking: None,
                                    },
                                    "fixture",
                                    None,
                                )
                                .await
                        }
                        .expect("response");
                        assert_eq!(response.text.as_deref(), Some("answer"));
                        if mode == "structured" {
                            let reasoning = response.reasoning_content.expect("native replay blocks");
                            let blocks = reasoning.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).expect("reasoning JSON")).collect::<Vec<_>>();
                            assert_eq!(blocks, vec![
                                serde_json::json!({"reasoningContent":{"reasoningText":{"text":"think\n", "signature":"opaque\n signature", "future_reasoning":7}}}),
                                serde_json::json!({"reasoningContent":{"redactedContent":"AAEC", "future_redacted":7}}),
                            ]);
                        }
                        if mode != "tools" {
                            assert_eq!(response.tool_calls.len(), 1);
                            assert_eq!(response.tool_calls[0].id, "call-fixture");
                        }
                    }
                }
            })
            .await;
            let events = h.events();
            if mode == "error" {
                assert!(matches!(
                    events.last().expect("terminal").body.data,
                    EventData::ProviderAttemptFailed { .. }
                ));
                continue;
            }
            let EventData::ProviderAttemptCompleted {
                response_ref,
                served_attribution_ref,
                ..
            } = &events.last().expect("terminal").body.data
            else {
                panic!("complete response");
            };
            assert!(
                served_attribution_ref.is_none(),
                "Converse does not report a served model"
            );
            let stored: ProviderResponsePayload = h.payload(response_ref);
            let usage: serde_json::Value = h.payload(stored.usage_ref.as_ref().expect("usage"));
            // Bedrock reports the uncached portion separately from cache reads and writes.
            assert_eq!(usage["input_tokens"], 190);
            assert_eq!(usage["output_tokens"], 40);
            assert_eq!(usage["cached_input_tokens"], 50);
            assert_eq!(usage["cache_creation_input_tokens"], 20);
            let finish: serde_json::Value =
                h.payload(stored.finish_evidence_ref.as_ref().expect("finish"));
            assert_eq!(finish["stop_reason"], "tool_use");
            let mut texts = Vec::new();
            let mut reasoning = Vec::new();
            let mut metadata = String::new();
            let mut tools = 0;
            let mut media = 0;
            for block in &stored.blocks {
                match block {
                    ResponseBlock::Text { text_ref } => texts.push(h.bytes(text_ref)),
                    ResponseBlock::Reasoning { payload_ref, .. } => {
                        reasoning.push(h.payload::<serde_json::Value>(payload_ref))
                    }
                    ResponseBlock::Other { body_ref, .. } => {
                        metadata.push_str(&h.payload::<serde_json::Value>(body_ref).to_string())
                    }
                    ResponseBlock::ToolCall { tool_call_ref } => {
                        tools += 1;
                        let call: serde_json::Value = h.payload(tool_call_ref);
                        assert_eq!(call["provider_call_id"], "call-fixture");
                    }
                    ResponseBlock::Media {
                        media_descriptor_ref,
                        received,
                    } => {
                        media += 1;
                        let descriptor: serde_json::Value = h.payload(media_descriptor_ref);
                        if descriptor["media_type"] == "image" {
                            assert_eq!(descriptor["format"], "png");
                            let MediaReceived::Captured { representation_ref } = received else {
                                panic!("captured image");
                            };
                            assert_eq!(h.bytes(representation_ref), [0, 1, 2]);
                        } else {
                            assert_eq!(descriptor["format"], "mp4");
                            let MediaReceived::ReferenceOnly { locator_ref, .. } = received else {
                                panic!("video reference");
                            };
                            assert_eq!(h.bytes(locator_ref), b"s3://fixture/video");
                        }
                    }
                }
            }
            assert_eq!(
                texts,
                [b"  answer\n".to_vec()],
                "display trimming must not change history"
            );
            assert_eq!(tools, 1, "one recorder, no duplicate tool observation");
            assert_eq!(media, 2);
            assert_eq!(reasoning.len(), 2);
            assert_eq!(
                reasoning[0]["reasoningContent"]["reasoningText"]["signature"],
                "opaque\n signature"
            );
            assert_eq!(
                reasoning[0]["reasoningContent"]["reasoningText"]["future_reasoning"],
                7
            );
            assert_eq!(reasoning[1]["reasoningContent"]["redactedContent"], "AAEC");
            for field in [
                "future_response",
                "future_output",
                "future_message",
                "future_text",
                "future_tool",
                "future_image",
                "future_block",
                "cacheDetails",
                "totalTokens",
                "bucketOwner",
            ] {
                assert!(metadata.contains(field), "missing {field}");
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn ollama_wire_history_retains_thinking_and_original_tool_arguments() {
    use crate::traits::StreamError;
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    let app = axum::Router::new().route("/{mode}/api/chat", axum::routing::post(
        |axum::extract::Path(mode): axum::extract::Path<String>| async move {
            let mode = mode.split_once('-').map_or(mode.as_str(), |(_, mode)| mode);
            if mode == "http_error" {
                return axum::response::IntoResponse::into_response((
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    [("x-request-id", "fixture-request"), ("retry-after", "7")],
                    axum::Json(serde_json::json!({"error":"fixture limit"})),
                ));
            }
            if mode == "malformed" {
                return axum::response::IntoResponse::into_response("{broken-json");
            }
            let content = match mode {
                "thinking_only" => "",
                "unterminated" => "before<think>unfinished",
                _ => "before<think>inline thought</think>answer",
            };
            let mut message = serde_json::json!({"role":"assistant","content":content,"thinking":"native thought","future_message":7});
            if mode == "tools" {
                message["tool_calls"] = serde_json::json!([
                    {"function":{"name":"tool.fixture","arguments":"not-json","future_function":7},"future_call":7},
                    {"function":{"name":"tool_call","arguments":" { \"name\": \"second\", \"arguments\": { \"value\": 7 } } \n"}}
                ]);
            }
            let mut body = serde_json::json!({
                "model":"fixture-served","message":message,"done":true,"done_reason":"stop",
                "prompt_eval_count":120,"eval_count":40,"future_response":7
            });
            if ["incomplete", "missing_done"].contains(&mode) {
                body["done"] = false.into();
                body["done_reason"] = serde_json::Value::Null;
                if mode == "missing_done" {
                    body.as_object_mut().expect("object").remove("done");
                }
            }
            axum::response::IntoResponse::into_response(axum::Json(body))
        }
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = ::zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for adapter in ["ollama", "hailo"] {
            for mode in [
                "full",
                "thinking_only",
                "unterminated",
                "tools",
                "incomplete",
                "missing_done",
                "malformed",
                "http_error",
            ] {
                if adapter == "hailo" && mode == "tools" {
                    continue;
                }
                let h = Harness::new(backend);
                // Quarantined device generations are endpoint-scoped. Keep
                // each backend's failure case independent.
                let base = format!("http://{address}/{backend}-{mode}");
                let provider: Box<dyn ModelProvider> = if adapter == "ollama" {
                    Box::new(
                        crate::ollama::OllamaModelProvider::builder("fixture")
                            .base_url(Some(&base))
                            .reasoning_enabled(Some(false))
                            .build(),
                    )
                } else {
                    Box::new(
                        crate::hailo_ollama::HailoOllamaModelProvider::new(
                            "fixture",
                            Some(&base),
                            5,
                            5,
                            crate::ollama::OllamaTuning::default(),
                        )
                        .expect("provider"),
                    )
                };
                let messages = [ChatMessage::user("fixture")];
                scope_provider_capture(h.admission.clone(), async {
                    let result = ProviderDispatch::from_ref(provider.as_ref())
                        .chat(
                            ChatRequest {
                                thinking_level: None,
                                messages: &messages,
                                tools: None,
                                thinking: None,
                            },
                            "fixture",
                            None,
                        )
                        .await;
                    if ["incomplete", "missing_done", "malformed", "http_error"].contains(&mode) {
                        let error = result.expect_err("classified failure");
                        match mode {
                            "http_error" => {
                                let failure = error
                                    .downcast_ref::<crate::dispatch::ProviderHttpFailure>()
                                    .expect("canonical HTTP error");
                                assert_eq!(failure.status(), 429);
                                assert_eq!(failure.request_id(), Some("fixture-request"));
                                assert_eq!(failure.retry_after(), Some("7"));
                            }
                            "malformed" => {
                                assert!(error.chain().any(|cause| cause.is::<serde_json::Error>()))
                            }
                            _ => assert!(error.chain().any(|cause| matches!(
                                cause.downcast_ref::<StreamError>(),
                                Some(StreamError::MissingFinal(_))
                            ))),
                        }
                        return;
                    }
                    let response = result.expect("response");
                    if mode == "tools" {
                        assert_eq!(
                            response.tool_calls[0].name, "fixture",
                            "existing execution normalization"
                        );
                        assert_eq!(
                            response.tool_calls[0].arguments, "{}",
                            "existing invalid-JSON execution fallback"
                        );
                        assert_eq!(response.tool_calls[1].name, "second");
                        assert_eq!(response.tool_calls[1].arguments, r#"{"value":7}"#);
                    }
                    if mode == "thinking_only" {
                        assert_eq!(response.text.as_deref(), Some("native thought"));
                    }
                })
                .await;
                let events = h.events();
                let response_ref = match &events.last().expect("terminal").body.data {
                    EventData::ProviderAttemptCompleted {
                        response_ref,
                        served_attribution_ref: Some(served_ref),
                        ..
                    } => {
                        let served: serde_json::Value = h.payload(served_ref);
                        assert_eq!(served["model"], "fixture-served");
                        response_ref
                    }
                    EventData::ProviderAttemptFailed { error_ref, .. } => {
                        assert_eq!(mode, "http_error");
                        let diagnostic: ProviderDiagnostic = h.payload(error_ref);
                        assert_eq!(diagnostic.error_key, "provider_http_error");
                        assert!(diagnostic.protocol_evidence.iter().any(|evidence| matches!(evidence,
                            ProtocolEvidence::Http {status_code:429, provider_request_id:Some(id), retry_after:Some(after), ..} if id=="fixture-request" && after=="7"
                        )));
                        continue;
                    }
                    EventData::InvocationOutcomeUnknown {
                        observed_partial_ref,
                        error_ref: Some(error_ref),
                        ..
                    } => {
                        let diagnostic: ProviderDiagnostic = h.payload(error_ref);
                        assert_eq!(
                            diagnostic.error_key,
                            if mode == "malformed" {
                                "provider_decode_error"
                            } else {
                                "provider_missing_final"
                            }
                        );
                        if adapter == "hailo" {
                            let error = provider
                                .chat(
                                    ChatRequest {
                                        thinking_level: None,
                                        messages: &messages,
                                        tools: None,
                                        thinking: None,
                                    },
                                    "fixture",
                                    None,
                                )
                                .await
                                .expect_err("device quarantined");
                            assert!(error.to_string().contains("quarantined"));
                        }
                        if mode == "malformed" {
                            assert!(observed_partial_ref.is_none());
                            continue;
                        }
                        observed_partial_ref
                            .as_ref()
                            .expect("received content survives missing completion")
                    }
                    _ => panic!("unexpected terminal event"),
                };
                let stored: ProviderResponsePayload = h.payload(response_ref);
                assert_eq!(
                    stored.completion,
                    if ["incomplete", "missing_done"].contains(&mode) {
                        ContentCompletion::Partial
                    } else {
                        ContentCompletion::Complete
                    }
                );
                let usage: serde_json::Value = h.payload(stored.usage_ref.as_ref().expect("usage"));
                assert_eq!(usage["input_tokens"], 120);
                assert_eq!(usage["output_tokens"], 40);
                let mut texts = String::new();
                let mut thoughts = Vec::new();
                let mut saw_response_extra = false;
                let mut saw_original_tool = false;
                for block in &stored.blocks {
                    match block {
                        ResponseBlock::Text { text_ref } => {
                            texts.push_str(std::str::from_utf8(&h.bytes(text_ref)).expect("text"))
                        }
                        ResponseBlock::Reasoning { payload_ref, .. } => {
                            thoughts.push(h.bytes(payload_ref))
                        }
                        ResponseBlock::Other { body_ref, .. } => {
                            let value: serde_json::Value = h.payload(body_ref);
                            saw_response_extra |= value["type_name"] == "ollama.response"
                                && value["fields"]["future_response"] == 7;
                        }
                        ResponseBlock::ToolCall { tool_call_ref } => {
                            let value: serde_json::Value = h.payload(tool_call_ref);
                            let args: StoredPayloadRef =
                                serde_json::from_value(value["arguments_ref"].clone())
                                    .expect("args");
                            let original = if value["name"] == "fixture" {
                                "not-json"
                            } else {
                                assert_eq!(value["name"], "second");
                                " { \"name\": \"second\", \"arguments\": { \"value\": 7 } } \n"
                            };
                            assert_eq!(h.bytes(&args), original.as_bytes());
                            assert!(
                                value["provider_call_id"]
                                    .as_str()
                                    .is_some_and(|id| !id.is_empty())
                            );
                            saw_original_tool = true;
                        }
                        _ => {}
                    }
                }
                assert!(thoughts.iter().any(|thought| thought == b"native thought"));
                assert!(saw_response_extra);
                match mode {
                    "thinking_only" => assert!(
                        texts.is_empty(),
                        "display fallback must not become an observed answer"
                    ),
                    "unterminated" => {
                        assert_eq!(texts, "before");
                        assert!(
                            thoughts
                                .iter()
                                .any(|thought| thought == b"<think>unfinished")
                        );
                    }
                    _ => {
                        assert_eq!(texts, "beforeanswer");
                        assert!(
                            thoughts
                                .iter()
                                .any(|thought| thought == b"<think>inline thought</think>")
                        );
                    }
                }
                assert_eq!(saw_original_tool, mode == "tools");
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn chat_completions_wire_output_retains_content_usage_and_service_failures() {
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    let app = axum::Router::new().route("/{mode}/chat/completions", axum::routing::post(
        |axum::extract::Path(mode): axum::extract::Path<String>| async move {
            if mode == "error" {
                return axum::response::IntoResponse::into_response(axum::Json(serde_json::json!({"error":{"code":"context_length_exceeded","message":"fixture limit","future":7}})));
            }
            let content = serde_json::json!([
                {"type":"text","text":"answer"},
                {"type":"image_url","image_url":{"url":"https://fixture.invalid/image"}},
                {"type":"future_content","result":"retained"}
            ]);
            let usage = serde_json::json!({"prompt_tokens":120,"completion_tokens":40,"prompt_tokens_details":{"cached_tokens":50,"cache_write_tokens":20,"future":7},"completion_tokens_details":{"reasoning_tokens":9},"cost":0.01});
            if mode == "stream" {
                let frames = [
                    serde_json::json!({"model":"fixture-served","choices":[{"index":0,"delta":{"content":content,"reasoning_content":"consider"}}]}),
                    serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage}),
                ];
                let wire = frames.iter().map(|frame| format!("data: {frame}\n\n")).collect::<String>() + "data: [DONE]\n\n";
                return axum::response::IntoResponse::into_response(([("content-type", "text/event-stream")], wire));
            }
            axum::response::IntoResponse::into_response(axum::Json(serde_json::json!({
                "id":"fixture-response","model":"fixture-served","future_root":7,
                "choices":[{"index":0,"finish_reason":"tool_calls","message":{
                    "role":"assistant","content":content,"reasoning_content":if mode == "reasoning_alias" { None } else { Some("consider") },"reasoning":"alternate consideration",
                    "reasoning_details":[{"type":"reasoning.encrypted","data":"fixture-opaque\nkeep","signature":"fixture-signature"}],
                    "images":[{"image_url":{"url":"data:image/png;base64,AAEC","future":7},"future_image":7}],
                    "tool_calls":[{"id":"call_fixture","type":"function","extra_content":{"signature":"fixture-signature"},"function":{"name":"fixture","arguments":"null","future":7}}]
                }}],"usage":usage
            })))
        }
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = ::zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for adapter in ["openrouter", "azure", "copilot"] {
            for mode in [
                "structured",
                "reasoning_alias",
                "tools",
                "system",
                "history",
                "stream",
                "error",
            ] {
                if mode == "stream" && adapter != "openrouter" {
                    continue;
                }
                let h = Harness::new(backend);
                let endpoint = format!("http://{address}/{mode}");
                let provider: Box<dyn ModelProvider> = match adapter {
                    "openrouter" => Box::new(
                        crate::openrouter::OpenRouterModelProvider::builder("fixture")
                            .credential(Some("fixture-credential"))
                            .test_base_url(&endpoint)
                            .build(),
                    ),
                    "azure" => Box::new(
                        crate::azure_openai::AzureOpenAiModelProvider::builder("fixture")
                            .resource_name("fixture")
                            .deployment_name("fixture")
                            .credential(Some("fixture-credential"))
                            .build()
                            .with_test_endpoint(&endpoint),
                    ),
                    "copilot" => Box::new(crate::copilot::CopilotModelProvider::for_test_endpoint(
                        &endpoint,
                    )),
                    _ => unreachable!("fixed adapter list"),
                };
                let messages = [ChatMessage::user("fixture")];
                scope_provider_capture(h.admission.clone(), async {
                    let dispatch = ProviderDispatch::from_ref(provider.as_ref());
                    let request = || ChatRequest {
                        thinking_level: None,
                        messages: &messages,
                        tools: None,
                        thinking: None,
                    };
                    match mode {
                        "error" => {
                            let error = dispatch
                                .chat(request(), "fixture", None)
                                .await
                                .expect_err("service failure");
                            assert!(error.chain().any(|cause| {
                                cause.is::<crate::dispatch::ProviderProtocolFailure>()
                            }));
                        }
                        "stream" => {
                            let events = dispatch
                                .stream_chat(request(), "fixture", None, StreamOptions::new(true))
                                .collect::<Vec<_>>()
                                .await;
                            assert!(events.iter().all(Result::is_ok));
                            assert!(
                                events
                                    .iter()
                                    .any(|event| matches!(event, Ok(StreamEvent::Final)))
                            );
                        }
                        "system" => assert_eq!(
                            dispatch
                                .chat_with_system(None, "fixture", "fixture", None)
                                .await
                                .expect("text"),
                            "answer"
                        ),
                        "history" => assert_eq!(
                            dispatch
                                .chat_with_history(&messages, "fixture", None)
                                .await
                                .expect("text"),
                            "answer"
                        ),
                        _ => {
                            let response = if mode == "tools" {
                                dispatch
                                    .chat_with_tools(&messages, &[], "fixture", None)
                                    .await
                            } else {
                                dispatch.chat(request(), "fixture", None).await
                            }
                            .expect("response");
                            if adapter == "copilot" && mode == "tools" {
                                assert!(
                                    response.tool_calls.is_empty(),
                                    "existing default text-only projection remains"
                                );
                            } else {
                                assert_eq!(response.tool_calls[0].arguments, "null");
                                assert_eq!(
                                    response.tool_calls[0].extra_content,
                                    Some(serde_json::json!({"signature":"fixture-signature"}))
                                );
                                assert_eq!(
                                    response.reasoning_content.as_deref(),
                                    Some(if mode == "reasoning_alias" {
                                        "alternate consideration"
                                    } else {
                                        "consider"
                                    })
                                );
                            }
                        }
                    }
                })
                .await;
                let events = h.events();
                if mode == "error" {
                    let EventData::ProviderAttemptFailed { error_ref, .. } =
                        &events.last().expect("terminal").body.data
                    else {
                        panic!("definite failure")
                    };
                    let diagnostic: ProviderDiagnostic = h.payload(error_ref);
                    assert_eq!(diagnostic.error_key, "provider_context_limit");
                    continue;
                }
                let EventData::ProviderAttemptCompleted {
                    response_ref,
                    served_attribution_ref: Some(served_ref),
                    ..
                } = &events.last().expect("terminal").body.data
                else {
                    panic!(
                        "{backend}/{adapter}/{mode}: expected completion with served model, got {:?}",
                        events.last().map(|event| event.body.kind())
                    )
                };
                let served: serde_json::Value = h.payload(served_ref);
                assert_eq!(served["model"], "fixture-served");
                let stored: ProviderResponsePayload = h.payload(response_ref);
                let usage: serde_json::Value = h.payload(stored.usage_ref.as_ref().expect("usage"));
                assert_eq!(usage["input_tokens"], 120);
                assert_eq!(
                    usage["output_tokens"], 40,
                    "reasoning is a breakdown, not extra output"
                );
                assert_eq!(usage["cached_input_tokens"], 50);
                assert_eq!(usage["cache_creation_input_tokens"], 20);
                assert!(
                    stored
                        .blocks
                        .iter()
                        .any(|block| matches!(block, ResponseBlock::Media { .. }))
                );
                assert!(
                    stored
                        .blocks
                        .iter()
                        .any(|block| matches!(block, ResponseBlock::Reasoning { .. }))
                );
                let finish: serde_json::Value =
                    h.payload(stored.finish_evidence_ref.as_ref().expect("finish"));
                assert_eq!(
                    finish["finish_reason"],
                    if mode == "stream" {
                        "stop"
                    } else {
                        "tool_calls"
                    }
                );
                if mode != "stream" {
                    assert_eq!(
                        stored
                            .blocks
                            .iter()
                            .filter(|block| matches!(block, ResponseBlock::ToolCall { .. }))
                            .count(),
                        1,
                        "one recorder, no duplicate proposals"
                    );
                    let thoughts = stored
                        .blocks
                        .iter()
                        .filter_map(|block| match block {
                            ResponseBlock::Reasoning { payload_ref, .. } => {
                                Some(h.bytes(payload_ref))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    assert!(
                        thoughts
                            .iter()
                            .any(|thought| thought == b"alternate consideration")
                    );
                    assert_eq!(
                        thoughts.len(),
                        if mode == "reasoning_alias" { 2 } else { 3 }
                    );
                    let signed = stored
                        .blocks
                        .iter()
                        .find_map(|block| match block {
                            ResponseBlock::Reasoning {
                                representation_kind,
                                payload_ref,
                                ..
                            } if representation_kind == "reasoning_details" => {
                                Some(h.payload::<serde_json::Value>(payload_ref))
                            }
                            _ => None,
                        })
                        .expect("opaque reasoning details");
                    assert_eq!(signed[0]["data"], "fixture-opaque\nkeep");
                    assert_eq!(signed[0]["signature"], "fixture-signature");
                    let mut saw_inline_image = false;
                    for block in &stored.blocks {
                        if let ResponseBlock::Media {
                            media_descriptor_ref,
                            received: MediaReceived::Captured { representation_ref },
                        } = block
                        {
                            assert_eq!(h.bytes(representation_ref), [0, 1, 2]);
                            let descriptor: serde_json::Value = h.payload(media_descriptor_ref);
                            assert_eq!(descriptor["format"], "image/png");
                            saw_inline_image = true;
                        }
                    }
                    assert!(
                        saw_inline_image,
                        "separate images arrays are structured media"
                    );
                    let metadata = stored
                        .blocks
                        .iter()
                        .filter_map(|block| match block {
                            ResponseBlock::Other { body_ref, .. } => {
                                Some(h.payload::<serde_json::Value>(body_ref))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    assert!(
                        metadata
                            .iter()
                            .any(|value| value["type_name"] == "usage_details"
                                && value["fields"]["cost"] == 0.01
                                && value["fields"]["prompt_tokens_details"]["future"] == 7)
                    );
                    assert!(
                        metadata
                            .iter()
                            .any(|value| value["type_name"] == "response_metadata"
                                && value["fields"]["future_root"] == 7)
                    );
                    let call_ref = stored
                        .blocks
                        .iter()
                        .find_map(|block| match block {
                            ResponseBlock::ToolCall { tool_call_ref } => Some(tool_call_ref),
                            _ => None,
                        })
                        .expect("tool call");
                    let call: serde_json::Value = h.payload(call_ref);
                    let arguments_ref: StoredPayloadRef =
                        serde_json::from_value(call["arguments_ref"].clone()).expect("arguments");
                    assert_eq!(h.bytes(&arguments_ref), b"null");
                    let extension_ref: StoredPayloadRef =
                        serde_json::from_value(call["extension_ref"].clone()).expect("extension");
                    let extension: serde_json::Value = h.payload(&extension_ref);
                    assert_eq!(extension["signature"], "fixture-signature");
                }
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn compatible_wire_capture_retains_content_raw_arguments_and_interrupted_tool_deltas() {
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    let app = axum::Router::new().route("/{mode}/chat/completions", axum::routing::post(
        |axum::extract::Path(mode): axum::extract::Path<String>| async move {
            let content = serde_json::json!([
                {"type":"text","text":"answer"},
                {"type":"image_url","image_url":{"url":"https://fixture.invalid/image"}},
                {"type":"future_content","result":"retained"}
            ]);
            if mode.starts_with("stream") {
                let mut frames = vec![
                    serde_json::json!({"model":"fixture-served","choices":[{"index":0,"delta":{
                        "reasoning_content":"consider","reasoning":"alternate\nraw","content":content,
                        "thinking_blocks":[{"index":2,"type":"thinking","thinking":"signed thought","signature":"opaque-signature"}],
                        "reasoning_details":[{"type":"reasoning.encrypted","data":"opaque-data","signature":"opaque-signature"}],
                        "images":[{"index":3,"image_url":{"url":"data:image/png;base64,AAEC"},"future_image":7}],
                        "future_field":{"retained":true}
                    }}]}),
                    serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_fixture","type":"function","function":{"name":"fixture","arguments":"nu"}}]}}]}),
                    serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ll"}}]}}]}),
                ];
                if mode == "stream_complete" {
                    frames.push(serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":4}}));
                }
                let mut wire = frames.iter().map(|frame| format!("data: {frame}\n\n")).collect::<String>();
                if mode == "stream_complete" { wire.push_str("data: [DONE]\n\n"); }
                return axum::response::IntoResponse::into_response(([("content-type", "text/event-stream")], wire));
            }
            let mut response = serde_json::json!({
                "model":"fixture-served","choices":[{"message":{
                    "role":"assistant","content":content,"reasoning_content":"consider","reasoning":"alternate\nraw",
                    "tool_calls":[{"id":"call_fixture","type":"function","function":{"name":"fixture","arguments":"null"}}]
                },"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":4}
            });
            if mode == "thinking" {
                response["choices"][0]["message"]["thinking_blocks"] = serde_json::json!([
                    {"type":"thinking","thinking":"signed thought","signature":"opaque-signature"}
                ]);
            }
            axum::response::IntoResponse::into_response(axum::Json(response))
        }
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = ::zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for mode in [
            "structured",
            "thinking",
            "system",
            "history",
            "stream_complete",
            "stream_interrupted",
        ] {
            let h = Harness::new(backend);
            let builder = crate::compatible::OpenAiCompatibleModelProvider::builder("fixture")
                .display_name("mistral")
                .auth_style(crate::compatible::AuthStyle::Bearer)
                .base_url(&format!("http://{address}/{mode}"))
                .credential(None)
                .with_native_tools(true);
            let provider = if mode == "thinking" {
                builder.with_thinking_passthrough()
            } else {
                builder
            }
            .build();
            let messages = [ChatMessage::user("fixture")];
            scope_provider_capture(h.admission.clone(), async {
                let dispatch = ProviderDispatch::from_ref(&provider);
                match mode {
                    "system" => assert_eq!(
                        dispatch
                            .chat_with_system(None, "fixture", "fixture", None)
                            .await
                            .expect("text"),
                        "answer"
                    ),
                    "history" => assert_eq!(
                        dispatch
                            .chat_with_history(&messages, "fixture", None)
                            .await
                            .expect("text"),
                        "answer"
                    ),
                    "structured" | "thinking" => {
                        let response = dispatch
                            .chat(
                                ChatRequest {
                                    thinking_level: None,
                                    messages: &messages,
                                    tools: None,
                                    thinking: None,
                                },
                                "fixture",
                                None,
                            )
                            .await
                            .expect("response");
                        if mode == "thinking" {
                            let replay: serde_json::Value = serde_json::from_str(
                                response
                                    .reasoning_content
                                    .as_deref()
                                    .expect("signed replay"),
                            )
                            .expect("signed JSON");
                            assert_eq!(replay["signature"], "opaque-signature");
                            assert_eq!(replay["thinking"], "signed thought");
                        } else {
                            assert_eq!(response.reasoning_content.as_deref(), Some("consider"));
                        }
                        assert_eq!(
                            response.tool_calls[0].arguments, "{}",
                            "existing execution normalization remains"
                        );
                        assert_ne!(
                            response.tool_calls[0].id, "call_fixture",
                            "existing Mistral ID normalization remains"
                        );
                    }
                    _ => {
                        let events = dispatch
                            .stream_chat(
                                ChatRequest {
                                    thinking_level: None,
                                    messages: &messages,
                                    tools: None,
                                    thinking: None,
                                },
                                "fixture",
                                None,
                                StreamOptions::new(true),
                            )
                            .collect::<Vec<_>>()
                            .await;
                        assert_eq!(events.iter().all(Result::is_ok), mode == "stream_complete");
                        let visible_reasoning: Vec<_> = events
                            .iter()
                            .filter_map(|event| match event {
                                Ok(StreamEvent::TextDelta(chunk)) => chunk.reasoning.as_deref(),
                                _ => None,
                            })
                            .collect();
                        assert_eq!(visible_reasoning, ["consider"]);
                        assert_eq!(
                            events
                                .iter()
                                .any(|event| matches!(event, Ok(StreamEvent::Final))),
                            mode == "stream_complete"
                        );
                    }
                }
            })
            .await;
            let events = h.events();
            let stored: ProviderResponsePayload = match &events.last().expect("terminal").body.data
            {
                EventData::ProviderAttemptCompleted { response_ref, .. } => h.payload(response_ref),
                EventData::InvocationOutcomeUnknown {
                    observed_partial_ref: Some(response_ref),
                    ..
                } => h.payload(response_ref),
                other => panic!("unexpected terminal {other:?}"),
            };
            assert_eq!(
                stored.completion,
                if mode == "stream_interrupted" {
                    ContentCompletion::Partial
                } else {
                    ContentCompletion::Complete
                }
            );
            assert!(
                stored
                    .blocks
                    .iter()
                    .any(|block| matches!(block, ResponseBlock::Media { .. }))
            );
            assert_eq!(
                stored
                    .blocks
                    .iter()
                    .filter(|block| matches!(block, ResponseBlock::ToolCall { .. }))
                    .count(),
                1
            );
            let mut raw_fragments = String::new();
            let mut saw_original_identity = false;
            let mut reasoning_fields = std::collections::BTreeMap::new();
            let mut partial_reasoning = std::collections::BTreeMap::new();
            let mut captured_image = false;
            let mut signed_thinking = false;
            let mut future_field = false;
            for block in &stored.blocks {
                match block {
                    ResponseBlock::Reasoning {
                        representation_kind,
                        payload_ref,
                        completion,
                        replay_requirement,
                    } => {
                        if representation_kind.starts_with("chat_completions.") {
                            assert_eq!(*completion, ContentCompletion::Partial);
                            assert_eq!(replay_requirement, "display_only");
                            let value: serde_json::Value = h.payload(payload_ref);
                            if representation_kind == "chat_completions.thinking_blocks" {
                                assert_eq!(value["content"]["index"], 2);
                            }
                            partial_reasoning.insert(representation_kind.as_str(), value);
                        } else if representation_kind == "thinking" {
                            let value: serde_json::Value = h.payload(payload_ref);
                            assert_eq!(value["signature"], "opaque-signature");
                            signed_thinking = true;
                        } else {
                            reasoning_fields.insert(
                                representation_kind.as_str(),
                                String::from_utf8(h.bytes(payload_ref)).expect("raw reasoning"),
                            );
                        }
                    }
                    ResponseBlock::Media {
                        received: MediaReceived::Captured { representation_ref },
                        ..
                    } => {
                        assert_eq!(h.bytes(representation_ref), [0, 1, 2]);
                        captured_image = true;
                    }
                    ResponseBlock::ToolCall { tool_call_ref } if !mode.starts_with("stream") => {
                        let call: serde_json::Value = h.payload(tool_call_ref);
                        let arguments_ref: StoredPayloadRef =
                            serde_json::from_value(call["arguments_ref"].clone())
                                .expect("reference");
                        assert_eq!(
                            h.bytes(&arguments_ref),
                            b"null",
                            "trace keeps original arguments"
                        );
                    }
                    ResponseBlock::Other {
                        type_name,
                        body_ref,
                        ..
                    } => {
                        let value: serde_json::Value = h.payload(body_ref);
                        if type_name == "assistant.future_field" {
                            assert_eq!(value["retained"], true);
                            future_field = true;
                        }
                        if value["type_name"] == "tool_call_identity" {
                            assert_eq!(value["fields"]["provider_call_id"], "call_fixture");
                            saw_original_identity = true;
                        }
                        if value["type_name"] == "chat_completions.tool_call_delta"
                            && let Some(part) = value
                                .pointer("/activity/function/arguments")
                                .and_then(serde_json::Value::as_str)
                        {
                            raw_fragments.push_str(part);
                        }
                    }
                    _ => {}
                }
            }
            if mode.starts_with("stream") {
                assert_eq!(reasoning_fields["human_readable_delta"], "consider");
                assert_eq!(
                    partial_reasoning["chat_completions.reasoning"]["content"],
                    "alternate\nraw"
                );
                assert_eq!(
                    partial_reasoning["chat_completions.thinking_blocks"]["content"]["signature"],
                    "opaque-signature"
                );
                assert_eq!(
                    partial_reasoning["chat_completions.reasoning_details"]["content"][0]["data"],
                    "opaque-data"
                );
                assert!(captured_image);
                assert!(future_field);
                let mut coordinates = Vec::new();
                for event in &events {
                    if let EventData::ProviderResponseProgressObserved { observation_ref } =
                        &event.body.data
                    {
                        let observation: ProviderObservationPayload = h.payload(observation_ref);
                        for operation in observation.operations {
                            if let ProviderObservation::ProtocolSegmentObserved {
                                position,
                                component,
                                segment_ref,
                                ..
                            } = operation
                                && matches!(
                                    (position.content_index, component.as_str()),
                                    (Some(2), "reasoning") | (Some(3), "media")
                                )
                            {
                                assert_eq!(position.output_index, 0);
                                let segment: ResponseBlock = h.payload(&segment_ref);
                                assert!(matches!(
                                    segment,
                                    ResponseBlock::Reasoning { .. } | ResponseBlock::Media { .. }
                                ));
                                coordinates.push((position.content_index, component));
                            }
                        }
                    }
                }
                // Object-field arrival order does not determine content order.
                coordinates.sort_unstable();
                assert_eq!(
                    coordinates,
                    [(Some(2), "reasoning".into()), (Some(3), "media".into())]
                );
                assert_eq!(
                    raw_fragments, "null",
                    "interruption retains received tool arguments"
                );
            } else {
                assert_eq!(reasoning_fields["reasoning_content"], "consider");
                assert_eq!(reasoning_fields["reasoning"], "alternate\nraw");
                assert_eq!(signed_thinking, mode == "thinking");
                assert!(saw_original_identity);
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn gemini_media_thinking_and_wrapped_errors_keep_their_semantics() {
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    let app = axum::Router::new().route("/{mode}", axum::routing::get(
        |axum::extract::Path(mode): axum::extract::Path<String>| async move {
            axum::Json(match mode.as_str() {
                "media" => serde_json::json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"AAEC"}}]}}]}),
                "thinking" => serde_json::json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"consider"}]}}]}),
                "error" => serde_json::json!({"error":{"message":"fixture refusal","code":"invalid_api_key","future":7}}),
                "wrapped_error" => serde_json::json!({"response":{"error":{"message":"fixture refusal","code":"invalid_api_key","future":7}}}),
                _ => unreachable!("fixed fixture paths"),
            })
        }
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = ::zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for mode in ["media", "thinking", "error", "wrapped_error"] {
            let h = Harness::new(backend);
            let provider = Leaf {
                store: h.store.clone(),
                stream: h.stream,
                error: false,
            };
            let mut recorder = scope_provider_capture(
                h.admission.clone(),
                Recorder::begin(
                    &provider,
                    intent(&provider, "fixture", &[], None, None, None),
                ),
            )
            .await
            .expect("admission");
            let wire = reqwest::Client::new()
                .get(format!("http://{address}/{mode}"))
                .send()
                .await
                .expect("HTTP response");
            let result = scope_adapter_capture(
                &mut recorder,
                crate::gemini::decode_generate_content_response(wire),
            )
            .await;
            let recorder = recorder.as_mut().expect("recorder");
            if mode.ends_with("error") {
                let error = result.expect_err("typed service failure");
                let failure = error
                    .downcast_ref::<ProviderProtocolFailure>()
                    .expect("protocol error");
                assert_eq!(failure.body["error"]["future"], 7);
                assert!(recorder.error(&error).await.expect("failure committed"));
                assert!(matches!(
                    h.events().last().expect("terminal").body.data,
                    EventData::ProviderAttemptFailed { .. }
                ));
            } else {
                let response = result.expect("valid semantic output");
                assert_eq!(
                    response.text.as_deref(),
                    (mode == "thinking").then_some("consider")
                );
                recorder.response(&response).await.expect("complete");
                let events = h.events();
                let EventData::ProviderAttemptCompleted { response_ref, .. } =
                    &events.last().expect("terminal").body.data
                else {
                    panic!("complete")
                };
                let stored: ProviderResponsePayload = h.payload(response_ref);
                assert_eq!(stored.blocks.len(), 1);
                if mode == "media" {
                    assert!(matches!(stored.blocks[0], ResponseBlock::Media { .. }));
                } else {
                    assert!(matches!(stored.blocks[0], ResponseBlock::Reasoning { .. }));
                }
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn gemini_wire_decoder_captures_full_content_before_text_projection() {
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    let parts = serde_json::json!([
        {"thought":true,"text":"consider","thoughtSignature":"fixture-signature","future":7},
        {"text":"answer"},
        {"inlineData":{"mimeType":"image/png","data":"AAEC"}},
        {"future_part":{"unchanged":true}}
    ]);
    let wire = serde_json::json!({
        "modelVersion":"gemini-fixture-served",
        "usageMetadata":{"promptTokenCount":120,"toolUsePromptTokenCount":3,"candidatesTokenCount":40,"thoughtsTokenCount":9,"cachedContentTokenCount":50},
        "response":{"candidates":[{"finishReason":"STOP","content":{"parts":parts}}]}
    });
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move || {
            let wire = wire.clone();
            async move { axum::Json(wire) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = ::zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for text_projection in [false, true] {
            let h = Harness::new(backend);
            let provider = Leaf {
                store: h.store.clone(),
                stream: h.stream,
                error: false,
            };
            let mut recorder = scope_provider_capture(
                h.admission.clone(),
                Recorder::begin(
                    &provider,
                    intent(&provider, "fixture", &[], None, None, None),
                ),
            )
            .await
            .expect("admission");
            let wire_response = reqwest::Client::new()
                .get(format!("http://{address}/"))
                .send()
                .await
                .expect("HTTP response");
            let mut response = scope_adapter_capture(
                &mut recorder,
                crate::gemini::decode_generate_content_response(wire_response),
            )
            .await
            .expect("decoded response");
            assert_eq!(response.text.as_deref(), Some("answer"));
            let replay = crate::gemini::interactions::decode_replay_thoughts(
                response
                    .reasoning_content
                    .as_deref()
                    .expect("Gemini replay"),
            );
            assert_eq!(replay[0].text.as_deref(), Some("consider"));
            if text_projection {
                // Match a public text-only return after the adapter observed
                // the complete response. Completion must not lose or duplicate it.
                response.output_blocks.clear();
                response.reasoning_content = None;
                response.usage = None;
                response.tool_calls.clear();
            }
            recorder
                .as_mut()
                .expect("recorder")
                .response(&response)
                .await
                .expect("complete");
            let events = h.events();
            let EventData::ProviderAttemptCompleted {
                response_ref,
                served_attribution_ref,
                ..
            } = &events.last().expect("terminal").body.data
            else {
                panic!("completed")
            };
            let stored: ProviderResponsePayload = h.payload(response_ref);
            assert_eq!(stored.completion, ContentCompletion::Complete);
            assert_eq!(
                stored.blocks.len(),
                4,
                "metadata must not duplicate content"
            );
            let ResponseBlock::Reasoning { payload_ref, .. } = &stored.blocks[0] else {
                panic!("reasoning")
            };
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&h.bytes(payload_ref)).expect("part"),
                parts[0]
            );
            let ResponseBlock::Text { text_ref } = &stored.blocks[1] else {
                panic!("text")
            };
            assert_eq!(h.bytes(text_ref), b"answer");
            let ResponseBlock::Media {
                received: MediaReceived::Captured { representation_ref },
                ..
            } = &stored.blocks[2]
            else {
                panic!("media")
            };
            assert_eq!(h.bytes(representation_ref), [0, 1, 2]);
            let ResponseBlock::Other { body_ref, .. } = &stored.blocks[3] else {
                panic!("future part")
            };
            assert_eq!(h.payload::<serde_json::Value>(body_ref), parts[3]);
            let usage: serde_json::Value = h.payload(stored.usage_ref.as_ref().expect("usage"));
            assert_eq!(usage["input_tokens"], 123);
            assert_eq!(usage["output_tokens"], 49);
            assert_eq!(usage["cached_input_tokens"], 50);
            assert!(usage["cache_creation_input_tokens"].is_null());
            let finish: serde_json::Value =
                h.payload(stored.finish_evidence_ref.as_ref().expect("finish"));
            assert_eq!(finish["finish_reason"], "STOP");
            let served: serde_json::Value =
                h.payload(served_attribution_ref.as_ref().expect("served model"));
            assert_eq!(served["model"], "gemini-fixture-served");
        }
    }
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn cli_deadline_cannot_cancel_an_inflight_durable_checkpoint() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let provider = Leaf {
            store: h.store.clone(),
            stream: h.stream,
            error: false,
        };
        let mut recorder = scope_provider_capture(
            h.admission.clone(),
            Recorder::begin(
                &provider,
                intent(&provider, "fixture", &[], None, None, None),
            ),
        )
        .await
        .expect("admission");
        let completed = Arc::new(AtomicBool::new(false));
        let recording = recorder.as_mut().expect("native recorder");
        recording.port = Arc::new(DelayedObservationPort {
            inner: recording.port.clone(),
            completed: completed.clone(),
        });
        let child = tokio::process::Command::new("sh")
            .args(["-c", "printf partial; exec sleep 60"])
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("fixture child");
        let error = scope_adapter_capture(
            &mut recorder,
            crate::cli_output::run(
                child,
                "",
                "fixture_cli",
                std::time::Duration::from_millis(200),
            ),
        )
        .await
        .expect_err("deadline");
        assert!(
            completed.load(Ordering::SeqCst),
            "inflight observation was cancelled"
        );
        assert!(error.chain().any(|cause| matches!(
            cause.downcast_ref::<zeroclaw_api::model_provider::StreamError>(),
            Some(zeroclaw_api::model_provider::StreamError::ResponseTimeout(
                _
            ))
        )));
        let recording = recorder.as_mut().expect("recorder restored");
        recording.error(&error).await.expect("terminal event");
        let events = h.events();
        let EventData::InvocationOutcomeUnknown {
            observed_partial_ref: Some(reference),
            error_ref: Some(diagnostic_ref),
            ..
        } = &events.last().expect("terminal").body.data
        else {
            panic!("unknown partial")
        };
        let response: ProviderResponsePayload = h.payload(reference);
        assert_eq!(
            response
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ResponseBlock::Text { text_ref } => Some(h.bytes(text_ref)),
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>(),
            b"partial"
        );
        let diagnostic: ProviderDiagnostic = h.payload(diagnostic_ref);
        assert_eq!(diagnostic.error_key, "provider_response_timeout");
    }
}

#[tokio::test]
async fn ordinary_reasoning_preserves_original_content_without_signed_adapter_evidence() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let provider = Leaf {
            store: h.store.clone(),
            stream: h.stream,
            error: false,
        };
        let mut recorder = scope_provider_capture(
            h.admission.clone(),
            Recorder::begin(
                &provider,
                intent(&provider, "fixture", &[], None, None, None),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let plain = "ordinary token=fixture-secret";
        let structured = r#"{"thinking":"ordinary","signature":"sk-fixture-signature"}"#;
        for event in [
            StreamEvent::ThinkingDelta(plain.into()),
            StreamEvent::ReasoningFinalized(plain.into()),
            StreamEvent::ReasoningFinalized(structured.into()),
        ] {
            recorder.event(&event).await.unwrap();
        }
        recorder.event(&StreamEvent::Final).await.unwrap();
        assert_eq!(recorder.blocks.len(), 3);
        for (block, expected) in recorder
            .blocks
            .iter()
            .map(|segment| &segment.block)
            .zip([plain, plain, structured])
        {
            let ResponseBlock::Reasoning { payload_ref, .. } = block else {
                panic!("reasoning")
            };
            let text = String::from_utf8(h.bytes(payload_ref)).unwrap();
            assert_eq!(text, expected);
        }
    }
}

#[tokio::test]
async fn signed_reasoning_projection_is_consumed_once_and_only_when_adjacent() {
    use zeroclaw_api::model_provider::ProviderOutputBlock;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let provider = Leaf {
            store: h.store.clone(),
            stream: h.stream,
            error: false,
        };
        let mut recorder = scope_provider_capture(
            h.admission.clone(),
            Recorder::begin(
                &provider,
                intent(&provider, "fixture", &[], None, None, None),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let signed = r#"{"thinking":"ordinary","signature":"sk-fixture-signature"}"#;
        let typed = StreamEvent::OutputBlock(ProviderOutputBlock::Reasoning {
            representation: crate::anthropic::SIGNED_REPLAY_REPRESENTATION.into(),
            bytes: signed.as_bytes().to_vec(),
            replay_requirement: "provider_defined".into(),
        });
        for event in [
            typed.clone(),
            StreamEvent::ReasoningFinalized(signed.into()),
            StreamEvent::ReasoningFinalized(signed.into()),
            typed,
            StreamEvent::ProtocolMetadata(serde_json::json!({"kind":"fixture_boundary"})),
            StreamEvent::ReasoningFinalized(signed.into()),
            StreamEvent::Final,
        ] {
            recorder.event(&event).await.unwrap();
        }
        assert_eq!(recorder.blocks.len(), 4);
        for (index, block) in recorder
            .blocks
            .iter()
            .map(|segment| &segment.block)
            .enumerate()
        {
            let ResponseBlock::Reasoning {
                representation_kind,
                payload_ref,
                ..
            } = block
            else {
                panic!("reasoning block")
            };
            let bytes = h.bytes(payload_ref);
            if index % 2 == 0 {
                assert_eq!(
                    representation_kind,
                    crate::anthropic::SIGNED_REPLAY_REPRESENTATION
                );
                assert_eq!(bytes, signed.as_bytes());
            } else {
                assert_eq!(representation_kind, "provider_replay");
                assert_eq!(bytes, signed.as_bytes());
            }
        }
    }
}

#[tokio::test]
async fn native_provider_tool_activity_preserves_real_ids_and_absence() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let port = h
            .admission
            .admit(ProviderDispatchIntent {
                requested_route: None,
                previous_attempt_event_id: None,
                tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                thinking: None,
                provider_ref: "fixture".into(),
                model: "fixture".into(),
                messages: vec![],
                tools: None,
                temperature: None,
            })
            .await
            .expect("admit");
        let mut recorder = Recorder {
            port,
            blocks: vec![],
            last_progress: None,
            captured_bytes: 0,
            usage_ref: None,
            finish_ref: None,
            served_ref: None,
            adapter_response_observed: false,
            completed: false,
            pending_signed_projection: None,
            pending_position: None,
        };
        recorder
            .event(&StreamEvent::ToolCall(
                zeroclaw_api::model_provider::ToolCall {
                    id: "invalid-args".into(),
                    name: "fixture".into(),
                    arguments: "{invalid JSON".into(),
                    extra_content: None,
                },
            ))
            .await
            .expect("malformed argument evidence must survive");
        let ResponseBlock::ToolCall { tool_call_ref } = &recorder.blocks[0].block else {
            panic!("call evidence")
        };
        let call: serde_json::Value = h.payload(tool_call_ref);
        let arguments: StoredPayloadRef =
            serde_json::from_value(call["arguments_ref"].clone()).expect("argument ref");
        assert_eq!(h.bytes(&arguments), b"{invalid JSON");
        for id in [Some("call-1"), Some("call-2"), None] {
            recorder
                .event(&StreamEvent::PreExecutedToolCall {
                    provider_call_id: id.map(str::to_owned),
                    name: "same-tool".into(),
                    args: "{}".into(),
                })
                .await
                .expect("call");
        }
        recorder.event(&StreamEvent::ProtocolMetadata(serde_json::json!({"kind":"provider_tool_activity","activity":{"type":"response.web_search_call.searching","item_id":"call-2","payload_id":"external-provider-id"}}))).await.expect("activity");
        let ids = h
            .events()
            .iter()
            .filter_map(|e| match &e.body.data {
                EventData::ProviderResponseProgressObserved {
                    observation_ref, ..
                } => Some(h.payload::<ProviderObservationPayload>(observation_ref)),
                _ => None,
            })
            .flat_map(|p| p.operations)
            .filter_map(|o| match o {
                ProviderObservation::ProviderToolActivityObserved {
                    provider_call_id, ..
                } => Some(provider_call_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        let observation = h
            .events()
            .iter()
            .find_map(|event| match &event.body.data {
                EventData::ProviderResponseProgressObserved { observation_ref } => {
                    let value: ProviderObservationPayload = h.payload(observation_ref);
                    value
                        .operations
                        .iter()
                        .find_map(|operation| match operation {
                            ProviderObservation::ProviderToolActivityObserved {
                                provider_call_id: Some(id),
                                activity_ref,
                            } if id == "call-2"
                                && h.bytes(activity_ref)
                                    .windows(b"external-provider-id".len())
                                    .any(|part| part == b"external-provider-id") =>
                            {
                                Some(activity_ref.clone())
                            }
                            _ => None,
                        })
                }
                _ => None,
            })
            .expect("opaque external identity survives");
        assert_eq!(observation.expected_codec, "session.bytes/v1");
        assert!(content_leaf(&observation.expected_codec));
        assert_eq!(
            nested_refs(&StoredPayload {
                reference: observation.clone(),
                body: Some(h.bytes(&observation))
            })
            .expect("content has no internal edges"),
            Vec::<StoredPayloadRef>::new()
        );
        assert_eq!(
            ids,
            vec![
                Some("call-1".into()),
                Some("call-2".into()),
                None,
                Some("call-2".into())
            ]
        );
    }
}
struct Harness {
    _dir: tempfile::TempDir,
    store: Arc<dyn SessionEventStore>,
    stream: SessionStreamId,
    admission: Arc<dyn zeroclaw_api::session_events::capture::ProviderAdmissionPort>,
}
impl Harness {
    fn new(backend: &str) -> Self {
        let dir = tempfile::TempDir::new().expect("dir");
        let store = open_event_store(dir.path(), backend).expect("store");
        let stream = SessionStreamId::new();
        let branch = BranchId::new();
        let turn = TurnId::new();
        let ingress = PayloadRecord::json(
            "session.ingress/v1",
            &serde_json::json!({"source":"embedded_test"}),
        )
        .expect("ingress");
        let binding = PayloadRecord::json(
            "session.execution-binding/v1",
            &serde_json::json!({"execution":"fixture"}),
        )
        .expect("binding");
        let content = PayloadRecord::json(
            "session.content/v1",
            &ContentPayload {
                message_id: MessageId::new(),
                parts: vec![],
                reasoning_ref: None,
            },
        )
        .expect("content");
        let context = PayloadRecord::json(
            "session.context/v1",
            &serde_json::json!({"input_ref":StoredPayloadRef::from(&content)}),
        )
        .expect("context");
        let make = |data: EventData, is_turn: bool| {
            let mut event =
                SessionEvent::typed(stream, data, EventActor::default()).expect("event");
            event.branch_id = Some(branch.clone());
            if is_turn {
                event.turn_id = Some(turn.clone());
            }
            event
        };
        let root = make(
            EventData::SessionStarted {
                session_id: zeroclaw_api::session_events::SessionId::from(stream.to_string()),
                owning_agent: "fixture".into(),
                capture_mode: CaptureMode::Native,
                owner_principal_id: None,
            },
            false,
        );
        let accepted = make(
            EventData::TurnAccepted {
                input_ref: StoredPayloadRef::from(&content),
                ingress_ref: StoredPayloadRef::from(&ingress),
                reply_route_ref: None,
            },
            true,
        );
        let started = make(
            EventData::TurnStarted {
                accepted_event_id: accepted.event_id.clone(),
                execution_binding_ref: StoredPayloadRef::from(&binding),
            },
            true,
        );
        let projection = make(
            EventData::ContextProjectionCreated {
                source_ranges: vec![],
                summary_ref: None,
                budget: 4096,
                reason_key: "fixture_context".into(),
                algorithm_version: "fixture/v1".into(),
                result_ref: StoredPayloadRef::from(&context),
                summary_source_refs: vec![],
                transform_started_event_id: None,
            },
            true,
        );
        let context_id = projection.event_id.clone();
        store
            .append_batch(AppendRequest {
                stream_id: stream,
                expected_head: EventCursor::beginning(stream),
                idempotency_key: "fixture".into(),
                events: vec![root, accepted, started, projection],
                payloads: vec![ingress, binding, content, context],
                erasure_reference_commitment: None,
            })
            .expect("fixture commit");
        let admission = Arc::new(FixtureAdmission {
            store: Arc::clone(&store),
            stream,
            branch,
            turn,
            context_event_id: context_id,
        });
        Self {
            _dir: dir,
            store,
            stream,
            admission,
        }
    }
    fn events(&self) -> Vec<SessionEvent> {
        self.store
            .read_page(
                &self.stream,
                &EventCursor::beginning(self.stream),
                None,
                1000,
            )
            .expect("events")
            .events
    }
    fn payload<T: serde::de::DeserializeOwned>(&self, reference: &StoredPayloadRef) -> T {
        let PayloadRead::Present(record) = self
            .store
            .read_payload(&reference.payload_id)
            .expect("payload")
        else {
            panic!("present")
        };
        serde_json::from_slice(&record.body).expect("decode")
    }
    fn bytes(&self, reference: &StoredPayloadRef) -> Vec<u8> {
        let PayloadRead::Present(record) = self
            .store
            .read_payload(&reference.payload_id)
            .expect("payload")
        else {
            panic!("present")
        };
        record.body
    }
}

struct Leaf {
    store: Arc<dyn SessionEventStore>,
    stream: SessionStreamId,
    error: bool,
}
impl Attributable for Leaf {
    fn role(&self) -> Role {
        Role::System
    }
    fn alias(&self) -> &str {
        "capture-fixture"
    }
}
#[async_trait::async_trait]
impl ModelProvider for Leaf {
    async fn chat_with_system(
        &self,
        _system: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("answer".into())
    }
    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        let events = self.store.read_page(
            &self.stream,
            &EventCursor::beginning(self.stream),
            None,
            1000,
        )?;
        assert_eq!(
            events
                .events
                .last()
                .expect("started before network")
                .body
                .kind(),
            EventKind::ProviderAttemptStarted
        );
        if self.error {
            return Err(crate::api_error_from_parts(
                "fixture",
                reqwest::StatusCode::UNAUTHORIZED,
                r#"{"error":{"message":"invalid sk-fixture-secret"}}"#,
            )
            .into());
        }
        Ok(ChatResponse {
            output_blocks: Vec::new(),
            text: Some("answer".into()),
            tool_calls: vec![],
            usage: None,
            reasoning_content: Some("opaque signed reasoning fixture".into()),
        })
    }
    fn stream_chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
        _options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
        let events = vec![
            Ok(StreamEvent::ThinkingDelta("visible thought".into())),
            Ok(StreamEvent::ReasoningFinalized("signed reasoning".into())),
            Ok(StreamEvent::TextDelta(
                zeroclaw_api::model_provider::StreamChunk::delta("answer"),
            )),
            Ok(StreamEvent::Final),
        ];
        stream::iter(events).boxed()
    }
}

#[tokio::test]
async fn session_capture_forwards_and_freezes_tool_round_policy() {
    use zeroclaw_api::model_provider::ToolRoundPolicy;

    struct PolicyLeaf(Leaf);
    impl Attributable for PolicyLeaf {
        fn role(&self) -> Role {
            Role::System
        }
        fn alias(&self) -> &str {
            "policy-fixture"
        }
    }
    #[async_trait::async_trait]
    impl ModelProvider for PolicyLeaf {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            panic!("policy dispatch must retain its structured entrypoint")
        }
        async fn chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
            policy: ToolRoundPolicy,
        ) -> anyhow::Result<ChatResponse> {
            assert_eq!(policy, ToolRoundPolicy::Single);
            self.0.chat(request, model, temperature).await
        }
        fn stream_chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
            options: StreamOptions,
            policy: ToolRoundPolicy,
        ) -> stream::BoxStream<'static, StreamResult<StreamEvent>> {
            assert_eq!(policy, ToolRoundPolicy::Single);
            self.0.stream_chat(request, model, temperature, options)
        }
    }

    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for owned in [false, true] {
            for streaming in [false, true] {
                let h = Harness::new(backend);
                let leaf = Arc::new(PolicyLeaf(Leaf {
                    store: h.store.clone(),
                    stream: h.stream,
                    error: false,
                }));
                let messages = [ChatMessage::user("single tool fixture")];
                let request = ChatRequest {
                    thinking_level: None,
                    messages: &messages,
                    tools: None,
                    thinking: None,
                };
                scope_provider_capture(h.admission.clone(), async {
                    if owned {
                        let dispatch = ProviderDispatch::new(leaf.clone());
                        if streaming {
                            let mut events = dispatch.stream_chat_with_tool_round_policy(
                                request,
                                "fixture",
                                None,
                                StreamOptions::default(),
                                ToolRoundPolicy::Single,
                            );
                            while let Some(event) = events.next().await {
                                event.expect("stream event");
                            }
                        } else {
                            dispatch
                                .chat_with_tool_round_policy(
                                    request,
                                    "fixture",
                                    None,
                                    ToolRoundPolicy::Single,
                                )
                                .await
                                .expect("response");
                        }
                    } else {
                        // Pass the Arc itself through the blanket implementation.
                        let dispatch = ProviderDispatch::from_ref(&leaf);
                        if streaming {
                            let mut events = dispatch.stream_chat_with_tool_round_policy(
                                request,
                                "fixture",
                                None,
                                StreamOptions::default(),
                                ToolRoundPolicy::Single,
                            );
                            while let Some(event) = events.next().await {
                                event.expect("stream event");
                            }
                        } else {
                            dispatch
                                .chat_with_tool_round_policy(
                                    request,
                                    "fixture",
                                    None,
                                    ToolRoundPolicy::Single,
                                )
                                .await
                                .expect("response");
                        }
                    }
                })
                .await;
                let events = h.events();
                let requests: Vec<_> = events
                    .iter()
                    .filter_map(|event| match &event.body.data {
                        EventData::ProviderRequestPrepared { request_ref, .. } => {
                            Some(h.payload::<serde_json::Value>(request_ref))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0]["tool_round_policy"], "single");
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.body.kind() == EventKind::ProviderAttemptCompleted)
                        .count(),
                    1
                );
            }
        }
    }
}

#[tokio::test]
async fn session_capture_preserves_per_request_native_thinking_parameters() {
    use zeroclaw_api::model_provider::{NativeThinkingParams, ThinkingDisplay};
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for owned in [false, true] {
            for streaming in [false, true] {
                for thinking in [
                    None,
                    Some(NativeThinkingParams {
                        budget_tokens: 4096,
                        display: None,
                    }),
                    Some(NativeThinkingParams {
                        budget_tokens: 8192,
                        display: Some(ThinkingDisplay::Updates),
                    }),
                ] {
                    let h = Harness::new(backend);
                    let leaf = Arc::new(Leaf {
                        store: Arc::clone(&h.store),
                        stream: h.stream,
                        error: false,
                    });
                    let messages = [ChatMessage::user("fixture")];
                    let request = ChatRequest {
                        thinking_level: None,
                        messages: &messages,
                        tools: None,
                        thinking,
                    };
                    scope_provider_capture(h.admission.clone(), async {
                        if owned {
                            let dispatch = ProviderDispatch::new(leaf.clone());
                            if streaming {
                                let mut stream = dispatch.stream_chat(
                                    request,
                                    "fixture",
                                    Some(0.25),
                                    StreamOptions::default(),
                                );
                                while let Some(event) = stream.next().await {
                                    event.expect("event");
                                }
                            } else {
                                dispatch
                                    .chat(request, "fixture", Some(0.25))
                                    .await
                                    .expect("response");
                            }
                        } else {
                            let dispatch = ProviderDispatch::from_ref(leaf.as_ref());
                            if streaming {
                                let mut stream = dispatch.stream_chat(
                                    request,
                                    "fixture",
                                    Some(0.25),
                                    StreamOptions::default(),
                                );
                                while let Some(event) = stream.next().await {
                                    event.expect("event");
                                }
                            } else {
                                dispatch
                                    .chat(request, "fixture", Some(0.25))
                                    .await
                                    .expect("response");
                            }
                        }
                    })
                    .await;
                    let events = h.events();
                    let prepared = events
                        .iter()
                        .find(|event| event.body.kind() == EventKind::ProviderRequestPrepared)
                        .expect("prepared");
                    let EventData::ProviderRequestPrepared { request_ref, .. } =
                        &prepared.body.data
                    else {
                        panic!("request");
                    };
                    let payload: serde_json::Value = h.payload(request_ref);
                    assert!(
                        payload.get("thinking").is_some(),
                        "absence must be an explicit dispatch fact"
                    );
                    assert_eq!(
                        payload["thinking"],
                        serde_json::to_value(thinking).expect("thinking")
                    );
                    assert_eq!(payload["temperature"], 0.25);
                    assert_eq!(payload["tool_round_policy"], "batch");
                }
            }
        }
    }
}

#[tokio::test]
async fn session_capture_commits_start_and_preserves_callless_reasoning() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let leaf = Leaf {
            store: Arc::clone(&h.store),
            stream: h.stream,
            error: false,
        };
        let messages = [ChatMessage::user("fixture")];
        scope_provider_capture(
            Arc::clone(&h.admission),
            ProviderDispatch::from_ref(&leaf).chat(
                ChatRequest {
                    thinking_level: None,
                    messages: &messages,
                    tools: None,
                    thinking: None,
                },
                "fixture-model",
                None,
            ),
        )
        .await
        .expect("response");
        let events = h.events();
        let EventData::ProviderAttemptCompleted { response_ref, .. } =
            &events.last().expect("completed").body.data
        else {
            panic!("completed")
        };
        let response: ProviderResponsePayload = h.payload(response_ref);
        let ResponseBlock::Reasoning { payload_ref, .. } = &response.blocks[0] else {
            panic!("reasoning block")
        };
        assert_eq!(h.bytes(payload_ref), b"opaque signed reasoning fixture");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.body.kind() == EventKind::ProviderAttemptStarted)
                .count(),
            1
        );
        assert_eq!(response.completion, ContentCompletion::Complete);
        let evidence: serde_json::Value = h.payload(
            response
                .finish_evidence_ref
                .as_ref()
                .expect("observed response return"),
        );
        assert_eq!(evidence["observed"], "adapter_response_returned");
    }
}

#[tokio::test]
async fn session_capture_http_failure_is_definite_and_secrets_are_scrubbed() {
    let h = Harness::new("sqlite");
    let leaf = Leaf {
        store: Arc::clone(&h.store),
        stream: h.stream,
        error: true,
    };
    let messages = [ChatMessage::user("fixture")];
    let result = scope_provider_capture(
        Arc::clone(&h.admission),
        ProviderDispatch::from_ref(&leaf).chat(
            ChatRequest {
                thinking_level: None,
                messages: &messages,
                tools: None,
                thinking: None,
            },
            "fixture-model",
            None,
        ),
    )
    .await;
    assert!(result.is_err());
    let events = h.events();
    let EventData::ProviderAttemptFailed { error_ref, .. } =
        &events.last().expect("failed").body.data
    else {
        panic!("definite failed")
    };
    let diagnostic: ProviderDiagnostic = h.payload(error_ref);
    assert!(matches!(
        diagnostic.protocol_evidence.as_slice(),
        [ProtocolEvidence::Http {
            status_code: 401,
            ..
        }]
    ));
    let DiagnosticDetail::Available { detail_ref } = diagnostic.detail else {
        panic!("error text")
    };
    let detail = String::from_utf8(h.bytes(&detail_ref)).expect("text");
    assert!(detail.contains("[REDACTED]"));
    assert!(!detail.contains("sk-fixture-secret"));
}

#[tokio::test]
async fn session_capture_stream_checkpoints_precede_display() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let leaf = Leaf {
            store: Arc::clone(&h.store),
            stream: h.stream,
            error: false,
        };
        let messages = [ChatMessage::user("fixture")];
        scope_provider_capture(Arc::clone(&h.admission), async {
            let mut output = ProviderDispatch::from_ref(&leaf).stream_chat(
                ChatRequest {
                    thinking_level: None,
                    messages: &messages,
                    tools: None,
                    thinking: None,
                },
                "fixture-model",
                None,
                StreamOptions::default(),
            );
            for _ in 0..3 {
                output.next().await.expect("chunk").expect("success");
                assert_eq!(
                    h.events().last().expect("durable progress").body.kind(),
                    EventKind::ProviderResponseProgressObserved
                );
            }
            assert!(matches!(output.next().await, Some(Ok(StreamEvent::Final))));
            assert!(output.next().await.is_none());
        })
        .await;
        let events = h.events();
        let EventData::ProviderAttemptCompleted { response_ref, .. } =
            &events.last().expect("completed").body.data
        else {
            panic!("completed")
        };
        let response: ProviderResponsePayload = h.payload(response_ref);
        assert_eq!(response.blocks.len(), 3);
        let ResponseBlock::Reasoning {
            payload_ref,
            completion: ContentCompletion::Complete,
            ..
        } = &response.blocks[1]
        else {
            panic!("signed reasoning")
        };
        assert_eq!(h.bytes(payload_ref), b"signed reasoning");
    }
}

#[tokio::test]
async fn classified_nested_failures_and_uncertain_streams_retain_distinct_diagnostics() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for (status, code) in [
            (401, "invalid_api_key"),
            (403, "permission_denied"),
            (429, "rate_limit"),
            (500, "server_error"),
            (400, "context_length_exceeded"),
        ] {
            let h = Harness::new(backend);
            let port = h
                .admission
                .admit(ProviderDispatchIntent {
                    requested_route: None,
                    previous_attempt_event_id: None,
                    tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                    thinking: None,
                    provider_ref: "fixture".into(),
                    model: "fixture-model".into(),
                    messages: vec![ChatMessage::user("fixture")],
                    tools: None,
                    temperature: None,
                })
                .await
                .expect("admit");
            let mut recorder = Recorder {
                port,
                blocks: Vec::new(),
                last_progress: None,
                captured_bytes: 0,
                usage_ref: None,
                finish_ref: None,
                served_ref: None,
                adapter_response_observed: false,
                completed: false,
                pending_signed_projection: None,
                pending_position: None,
            };
            let typed: anyhow::Error = crate::api_error_from_parts(
                "fixture",
                reqwest::StatusCode::from_u16(status).expect("status"),
                &serde_json::json!({"error":{"code":code,"message":"fixture failure"}}).to_string(),
            )
            .into();
            let nested =
                anyhow::Error::new(zeroclaw_api::model_provider::StreamError::ProtocolFailure(
                    typed.reallocate_into_boxed_dyn_error_without_backtrace(),
                ))
                .context("stream adapter");
            assert!(recorder.error(&nested).await.expect("capture"));
            let events = h.events();
            let EventData::ProviderAttemptFailed { error_ref, .. } =
                &events.last().expect("terminal").body.data
            else {
                panic!("definite failure")
            };
            let diagnostic: ProviderDiagnostic = h.payload(error_ref);
            assert_eq!(
                diagnostic.error_key,
                if status == 400 {
                    "provider_context_limit"
                } else {
                    "provider_http_error"
                }
            );
            assert!(
                matches!(&diagnostic.protocol_evidence[..], [ProtocolEvidence::Http {status_code,provider_error_code:Some(observed),..}] if *status_code==status && observed==code)
            );
            assert!(!events.iter().any(|event| matches!(
                event.body.data,
                EventData::InvocationOutcomeUnknown { .. }
            )));
        }
        for body in [
            serde_json::json!({"type":"response.failed","response":{"error":{"code":"context_length_exceeded","message":"fixture limit"}}}),
            serde_json::json!({"type":"error","error":{"type":"overloaded_error","message":"fixture overloaded"}}),
        ] {
            let h = Harness::new(backend);
            let port = h
                .admission
                .admit(ProviderDispatchIntent {
                    requested_route: None,
                    previous_attempt_event_id: None,
                    tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                    thinking: None,
                    provider_ref: "fixture".into(),
                    model: "fixture-model".into(),
                    messages: vec![ChatMessage::user("fixture")],
                    tools: None,
                    temperature: None,
                })
                .await
                .expect("admit");
            let mut recorder = Recorder {
                port,
                blocks: Vec::new(),
                last_progress: None,
                captured_bytes: 0,
                usage_ref: None,
                finish_ref: None,
                served_ref: None,
                adapter_response_observed: false,
                completed: false,
                pending_signed_projection: None,
                pending_position: None,
            };
            let typed = crate::dispatch::ProviderProtocolFailure::new(body);
            let code = typed.code().expect("actual code");
            let error = anyhow::Error::new(
                zeroclaw_api::model_provider::StreamError::ProtocolFailure(Box::new(typed)),
            );
            assert!(
                recorder
                    .error(&error)
                    .await
                    .expect("capture explicit failure")
            );
            let events = h.events();
            let EventData::ProviderAttemptFailed { error_ref, .. } =
                &events.last().expect("terminal").body.data
            else {
                panic!("definite protocol failure")
            };
            let diagnostic: ProviderDiagnostic = h.payload(error_ref);
            assert_eq!(
                diagnostic.error_key,
                if code == "context_length_exceeded" {
                    "provider_context_limit"
                } else {
                    "provider_protocol_error"
                }
            );
            assert_eq!(
                diagnostic.protocol_evidence,
                vec![ProtocolEvidence::StreamTermination {
                    evidence: format!("provider_error_code={code}")
                }]
            );
        }
        for (error, key) in [
            (
                anyhow::Error::new(zeroclaw_api::model_provider::StreamError::MissingFinal(
                    "message_stop".into(),
                )),
                "provider_missing_final",
            ),
            (
                anyhow::Error::msg("stream_eof_without_final"),
                "provider_missing_final",
            ),
            (
                anyhow::Error::new(super::super::ProviderAdapterPanic),
                "provider_adapter_panicked",
            ),
            (
                anyhow::Error::new(zeroclaw_api::model_provider::StreamError::InvalidSse(
                    "fixture partial frame".into(),
                )),
                "provider_decode_error",
            ),
            (
                anyhow::Error::new(zeroclaw_api::model_provider::StreamError::ResponseTimeout(
                    "fixture response deadline".into(),
                )),
                "provider_response_timeout",
            ),
            (
                anyhow::Error::new(zeroclaw_api::model_provider::StreamError::ConnectFailed(
                    "fixture connect failure".into(),
                )),
                "provider_connect_error",
            ),
        ] {
            let h = Harness::new(backend);
            let port = h
                .admission
                .admit(ProviderDispatchIntent {
                    requested_route: None,
                    previous_attempt_event_id: None,
                    tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                    thinking: None,
                    provider_ref: "fixture".into(),
                    model: "fixture-model".into(),
                    messages: vec![ChatMessage::user("fixture")],
                    tools: None,
                    temperature: None,
                })
                .await
                .expect("admit");
            let mut recorder = Recorder {
                port,
                blocks: Vec::new(),
                last_progress: None,
                captured_bytes: 0,
                usage_ref: None,
                finish_ref: None,
                served_ref: None,
                adapter_response_observed: false,
                completed: false,
                pending_signed_projection: None,
                pending_position: None,
            };
            recorder
                .event(&StreamEvent::TextDelta(
                    zeroclaw_api::model_provider::StreamChunk::delta("partial"),
                ))
                .await
                .expect("durable partial");
            assert!(!recorder.error(&error).await.expect("capture"));
            let events = h.events();
            let EventData::InvocationOutcomeUnknown {
                error_ref: Some(error_ref),
                observed_partial_ref: Some(partial),
                ..
            } = &events.last().expect("terminal").body.data
            else {
                panic!("uncertain partial")
            };
            let diagnostic: ProviderDiagnostic = h.payload(error_ref);
            assert_eq!(diagnostic.error_key, key);
            let response: ProviderResponsePayload = h.payload(partial);
            assert_eq!(response.completion, ContentCompletion::Partial);
            assert!(!response.blocks.is_empty());
            if key == "provider_adapter_panicked" {
                assert!(matches!(
                    diagnostic.detail,
                    DiagnosticDetail::Unavailable { .. }
                ));
            }
        }
    }
}

#[tokio::test]
async fn native_capture_limits_stop_before_publishing_incomplete_response() {
    use zeroclaw_api::model_provider::ProviderOutputBlock;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for blocks in [
            vec![ProviderOutputBlock::Text {
                text: "x".repeat(32 * 1024 * 1024 + 1),
            }],
            vec![ProviderOutputBlock::Text { text: "x".into() }; 16_385],
        ] {
            let h = Harness::new(backend);
            let port = h
                .admission
                .admit(ProviderDispatchIntent {
                    requested_route: None,
                    previous_attempt_event_id: None,
                    tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                    thinking: None,
                    provider_ref: "fixture".into(),
                    model: "fixture".into(),
                    messages: vec![ChatMessage::user("fixture")],
                    tools: None,
                    temperature: None,
                })
                .await
                .expect("admission");
            let mut recorder = Recorder {
                port,
                blocks: vec![],
                last_progress: None,
                captured_bytes: 0,
                usage_ref: None,
                finish_ref: None,
                served_ref: None,
                adapter_response_observed: false,
                completed: false,
                pending_signed_projection: None,
                pending_position: None,
            };
            recorder
                .event(&StreamEvent::ThinkingDelta("durable reasoning".into()))
                .await
                .expect("checkpoint");
            let response = ChatResponse {
                text: None,
                tool_calls: vec![],
                reasoning_content: None,
                usage: None,
                output_blocks: blocks,
            };
            let error = recorder
                .response(&response)
                .await
                .expect_err("bounded capture");
            assert!(
                !recorder
                    .error(&error)
                    .await
                    .expect("bounded failure diagnostic")
            );
            let events = h.events();
            let EventData::InvocationOutcomeUnknown {
                observed_partial_ref: Some(partial),
                error_ref: Some(diagnostic),
                ..
            } = &events.last().expect("unknown").body.data
            else {
                panic!("typed capture uncertainty")
            };
            let diagnostic: ProviderDiagnostic = h.payload(diagnostic);
            assert_eq!(diagnostic.error_key, "provider_capture_limit");
            let partial: ProviderResponsePayload = h.payload(partial);
            assert_eq!(
                partial.blocks.len(),
                1,
                "discard undurable response staging"
            );
            assert!(zeroclaw_api::session_events::capture::is_capture_stopped(
                &stop(error)
            ));
            let events = h.events();
            assert!(events.iter().any(|event| matches!(
                event.body.data,
                EventData::ProviderResponseProgressObserved { .. }
            )));
            assert!(!events.iter().any(|event| matches!(
                event.body.data,
                EventData::ProviderAttemptCompleted { .. }
            )));
        }
    }
}

struct OversizedStreamLeaf;
impl Attributable for OversizedStreamLeaf {
    fn role(&self) -> Role {
        Role::System
    }
    fn alias(&self) -> &str {
        "oversized-stream-fixture"
    }
}
#[async_trait::async_trait]
impl ModelProvider for OversizedStreamLeaf {
    async fn chat_with_system(
        &self,
        _system: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("unexpected non-streaming fallback")
    }
    fn stream_chat_with_system(
        &self,
        _system: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
        _options: StreamOptions,
    ) -> stream::BoxStream<'static, StreamResult<zeroclaw_api::model_provider::StreamChunk>> {
        use zeroclaw_api::model_provider::StreamChunk;
        stream::iter([
            Ok(StreamChunk::reasoning("durable reasoning")),
            Ok(StreamChunk::delta("x".repeat(32 * 1024 * 1024 + 1))),
            Ok(StreamChunk::final_chunk()),
        ])
        .boxed()
    }
}

#[tokio::test]
async fn streaming_capture_limit_retains_diagnostic_and_partial_before_returning_error() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for structured in [true, false] {
            let h = Harness::new(backend);
            let leaf = OversizedStreamLeaf;
            let messages = [ChatMessage::user("fixture")];
            scope_provider_capture(h.admission.clone(), async {
                let dispatch = ProviderDispatch::from_ref(&leaf);
                let mut output = if structured {
                    dispatch.stream_chat(
                        ChatRequest {
                            thinking_level: None,
                            messages: &messages,
                            tools: None,
                            thinking: None,
                        },
                        "fixture-model",
                        None,
                        StreamOptions::default(),
                    )
                } else {
                    dispatch
                        .stream_chat_with_history(
                            &messages,
                            "fixture-model",
                            None,
                            StreamOptions::default(),
                        )
                        .map(|item| item.map(StreamEvent::TextDelta))
                        .boxed()
                };
                output.next().await.expect("reasoning").expect("checkpoint");
                let error = output
                    .next()
                    .await
                    .expect("error")
                    .expect_err("capture limit");
                assert!(zeroclaw_api::session_events::capture::is_capture_stopped(
                    &anyhow::Error::new(error)
                ));
                assert!(
                    output.next().await.is_none(),
                    "no final after capture stopped"
                );
                let events = h.events();
                let EventData::InvocationOutcomeUnknown {
                    error_ref: Some(error),
                    observed_partial_ref: Some(partial),
                    ..
                } = &events.last().expect("terminal before returning").body.data
                else {
                    panic!("capture limit must settle with diagnostic and partial")
                };
                let diagnostic: ProviderDiagnostic = h.payload(error);
                assert_eq!(diagnostic.error_key, "provider_capture_limit");
                assert_eq!(diagnostic.stage, DiagnosticStage::Capture);
                let DiagnosticDetail::Available { detail_ref } = diagnostic.detail else {
                    panic!("capture limit detail")
                };
                assert_eq!(h.bytes(&detail_ref), b"session_capture_limit_exceeded");
                let partial: ProviderResponsePayload = h.payload(partial);
                assert_eq!(partial.completion, ContentCompletion::Partial);
                assert_eq!(partial.blocks.len(), 1);
                let ResponseBlock::Reasoning { payload_ref, .. } = &partial.blocks[0] else {
                    panic!("durable reasoning")
                };
                assert_eq!(h.bytes(payload_ref), b"durable reasoning");
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| rules::terminal(&event.body.kind()))
                        .count(),
                    1
                );
            })
            .await;
        }
    }
}

#[tokio::test]
async fn native_partial_response_preserves_observed_finish_evidence() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let port = h
            .admission
            .admit(ProviderDispatchIntent {
                requested_route: None,
                previous_attempt_event_id: None,
                tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                thinking: None,
                provider_ref: "fixture".into(),
                model: "fixture".into(),
                messages: vec![ChatMessage::user("fixture")],
                tools: None,
                temperature: None,
            })
            .await
            .expect("admission");
        let mut recorder = Recorder {
            port,
            blocks: vec![],
            last_progress: None,
            captured_bytes: 0,
            usage_ref: None,
            finish_ref: None,
            served_ref: None,
            adapter_response_observed: false,
            completed: false,
            pending_signed_projection: None,
            pending_position: None,
        };
        recorder
            .event(&StreamEvent::ThinkingDelta("partial reasoning".into()))
            .await
            .expect("checkpoint");
        let evidence = serde_json::json!({"kind":"finish","finish_reason":"length"});
        recorder
            .event(&StreamEvent::ProtocolMetadata(evidence.clone()))
            .await
            .expect("evidence");
        recorder
            .error(&anyhow::Error::new(
                zeroclaw_api::model_provider::StreamError::MissingFinal("[DONE]".into()),
            ))
            .await
            .expect("unknown");
        let events = h.events();
        let EventData::InvocationOutcomeUnknown {
            observed_partial_ref: Some(reference),
            ..
        } = &events.last().expect("terminal").body.data
        else {
            panic!("unknown partial")
        };
        let response: ProviderResponsePayload = h.payload(reference);
        assert_eq!(response.completion, ContentCompletion::Partial);
        let actual: serde_json::Value = h.payload(
            response
                .finish_evidence_ref
                .as_ref()
                .expect("observed evidence"),
        );
        assert_eq!(actual, evidence);
    }
}

#[tokio::test]
async fn native_finish_metadata_is_separate_from_content_and_checkpoint_bytes_are_reused() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let port = h
            .admission
            .admit(ProviderDispatchIntent {
                requested_route: None,
                previous_attempt_event_id: None,
                tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                thinking: None,
                provider_ref: "fixture".into(),
                model: "fixture".into(),
                messages: vec![ChatMessage::user("fixture")],
                tools: None,
                temperature: None,
            })
            .await
            .expect("admission");
        let mut recorder = Recorder {
            port,
            blocks: vec![],
            last_progress: None,
            captured_bytes: 0,
            usage_ref: None,
            finish_ref: None,
            served_ref: None,
            adapter_response_observed: false,
            completed: false,
            pending_signed_projection: None,
            pending_position: None,
        };
        recorder
            .event(&StreamEvent::TextDelta(
                zeroclaw_api::model_provider::StreamChunk::delta("字节片段"),
            ))
            .await
            .expect("checkpoint");
        let event = h.events().last().expect("progress").clone();
        let EventData::ProviderResponseProgressObserved { observation_ref } = event.body.data
        else {
            panic!("progress");
        };
        let observation: ProviderObservationPayload = h.payload(&observation_ref);
        let bytes_ref = observation
            .operations
            .iter()
            .find_map(|operation| match operation {
                ProviderObservation::BytesAppended {
                    block_index: 0,
                    byte_offset: 0,
                    component,
                    bytes_ref,
                } if component == "text" => Some(bytes_ref.clone()),
                _ => None,
            })
            .expect("byte coordinates");
        assert_eq!(h.bytes(&bytes_ref), "字节片段".as_bytes());
        let evidence = serde_json::json!({"kind":"finish", "finish_reason":"length"});
        recorder
            .event(&StreamEvent::ProtocolMetadata(evidence.clone()))
            .await
            .expect("actual finish");
        recorder
            .event(&StreamEvent::ProtocolMetadata(
                serde_json::json!({"kind":"completion_signal", "signal":"[DONE]"}),
            ))
            .await
            .expect("boundary");
        recorder
            .event(&StreamEvent::Final)
            .await
            .expect("completion");
        let event = h.events().last().expect("completed").clone();
        let EventData::ProviderAttemptCompleted { response_ref, .. } = event.body.data else {
            panic!("completed");
        };
        let response: ProviderResponsePayload = h.payload(&response_ref);
        assert_eq!(response.blocks.len(), 1);
        assert!(
            matches!(&response.blocks[0], ResponseBlock::Text { text_ref } if text_ref == &bytes_ref)
        );
        assert_eq!(
            h.payload::<serde_json::Value>(
                response.finish_evidence_ref.as_ref().expect("evidence")
            ),
            evidence
        );

        let h = Harness::new(backend);
        let port = h
            .admission
            .admit(ProviderDispatchIntent {
                requested_route: None,
                previous_attempt_event_id: None,
                tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                thinking: None,
                provider_ref: "fixture".into(),
                model: "fixture".into(),
                messages: vec![ChatMessage::user("fixture")],
                tools: None,
                temperature: None,
            })
            .await
            .expect("admission");
        let mut recorder = Recorder {
            port,
            blocks: vec![],
            last_progress: None,
            captured_bytes: 0,
            usage_ref: None,
            finish_ref: None,
            served_ref: None,
            adapter_response_observed: false,
            completed: false,
            pending_signed_projection: None,
            pending_position: None,
        };
        recorder
            .response(&ChatResponse {
                output_blocks: vec![
                    zeroclaw_api::model_provider::ProviderOutputBlock::ProtocolMetadata {
                        metadata: evidence.clone(),
                    },
                ],
                text: Some("legacy content".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: Some("retained reasoning".into()),
            })
            .await
            .expect("response");
        let event = h.events().last().expect("completed").clone();
        let EventData::ProviderAttemptCompleted { response_ref, .. } = event.body.data else {
            panic!("completed");
        };
        let response: ProviderResponsePayload = h.payload(&response_ref);
        assert_eq!(response.blocks.len(), 2);
        assert_eq!(
            h.payload::<serde_json::Value>(
                response.finish_evidence_ref.as_ref().expect("evidence")
            ),
            evidence
        );
    }
}

#[tokio::test]
async fn native_stream_does_not_dispatch_before_durable_admission_or_when_unpolled() {
    use zeroclaw_api::session_events::capture::ProviderAdmissionPort;
    struct Gate {
        admitted: Arc<dyn ProviderAdmissionPort>,
        ready: tokio::sync::Semaphore,
    }
    #[async_trait::async_trait]
    impl ProviderAdmissionPort for Gate {
        async fn admit(
            &self,
            intent: ProviderDispatchIntent,
        ) -> anyhow::Result<Arc<dyn ProviderObservationPort>> {
            self.ready.acquire().await?.forget();
            self.admitted.admit(intent).await
        }
    }
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let h = Harness::new(backend);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let store = h.store.clone();
        let stream = h.stream;
        let app = axum::Router::new().route("/chat/completions", axum::routing::post(move || {
            let calls=seen.clone(); let store=store.clone();
            async move {
                let events=store.read_page(&stream,&EventCursor::beginning(stream),None,100).expect("history");
                assert!(events.events.iter().any(|e| e.body.kind()==EventKind::ProviderAttemptStarted), "request must follow durable start");
                calls.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
                "data: {\"choices\":[{\"delta\":{\"content\":\"fixture\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let address = listener.local_addr().expect("address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("server");
        });
        let provider = crate::compatible::OpenAiCompatibleModelProvider::builder("fixture")
            .display_name("fixture")
            .auth_style(crate::compatible::AuthStyle::Bearer)
            .base_url(&format!("http://{address}"))
            .credential(None)
            .build();
        let gate = Arc::new(Gate {
            admitted: h.admission.clone(),
            ready: tokio::sync::Semaphore::new(0),
        });
        let messages = [ChatMessage::user("fixture")];
        scope_provider_capture(gate.clone(), async {
            let make = || {
                ProviderDispatch::from_ref(&provider).stream_chat(
                    ChatRequest {
                        thinking_level: None,
                        messages: &messages,
                        tools: None,
                        thinking: None,
                    },
                    "fixture",
                    None,
                    StreamOptions {
                        enabled: true,
                        ..StreamOptions::default()
                    },
                )
            };
            drop(make());
            tokio::task::yield_now().await;
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            let mut output = make();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), output.next())
                    .await
                    .is_err(),
                "blocked admission"
            );
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "no request while waiting for durable admission"
            );
            gate.ready.add_permits(1);
            let mut completed = false;
            while let Some(event) = output.next().await {
                completed |= matches!(event.expect("event"), StreamEvent::Final);
            }
            assert!(completed);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        })
        .await;
        server.abort();
    }
}

#[tokio::test]
async fn provider_content_metadata_survives_complete_and_interrupted_capture() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for streamed in [false, true] {
            let h = Harness::new(backend);
            let provider = Leaf {
                store: h.store.clone(),
                stream: h.stream,
                error: false,
            };
            let mut recorder = scope_provider_capture(
                h.admission.clone(),
                Recorder::begin(
                    &provider,
                    intent(&provider, "fixture", &[], None, None, None),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let blocks = crate::output::responses_blocks(&[
                serde_json::json!({"type":"message","id":"msg_fixture","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"answer","annotations":[{"url":"https://fixture.invalid"}],"future":{"token":"fixture-secret"}}]}),
                serde_json::json!({"type":"function_call","id":"fc_fixture","call_id":"call_fixture","name":"lookup","namespace":"search","arguments":"{}"}),
            ]);
            if streamed {
                for block in &blocks {
                    recorder
                        .event(&StreamEvent::OutputBlock(block.clone()))
                        .await
                        .unwrap();
                }
                recorder
                    .error(&anyhow::Error::msg("fixture interrupted"))
                    .await
                    .unwrap();
            } else {
                recorder
                    .response(&ChatResponse {
                        output_blocks: blocks,
                        text: None,
                        tool_calls: vec![],
                        usage: None,
                        reasoning_content: None,
                    })
                    .await
                    .unwrap();
            }
            let events = h.events();
            let reference = match &events.last().unwrap().body.data {
                EventData::ProviderAttemptCompleted { response_ref, .. } => response_ref,
                EventData::ProviderAttemptFailed {
                    partial_response_ref: Some(reference),
                    ..
                } => reference,
                EventData::InvocationOutcomeUnknown {
                    observed_partial_ref: Some(reference),
                    ..
                } => reference,
                other => panic!("unexpected terminal {other:?}"),
            };
            let response: ProviderResponsePayload = h.payload(reference);
            let metadata: Vec<serde_json::Value> = response
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ResponseBlock::Other {
                        type_name,
                        body_ref,
                    } if type_name == "provider.content_metadata" => Some(h.payload(body_ref)),
                    _ => None,
                })
                .collect();
            assert_eq!(metadata.len(), 3);
            assert_eq!(metadata[0]["fields"]["id"], "msg_fixture");
            assert_eq!(metadata[0]["fields"]["phase"], "final_answer");
            assert_eq!(
                metadata[1]["position"],
                serde_json::json!({"output_index":0,"content_index":0})
            );
            assert_eq!(metadata[1]["fields"]["future"]["token"], "fixture-secret");
            assert_eq!(metadata[2]["fields"]["id"], "fc_fixture");
            assert_eq!(metadata[2]["fields"]["namespace"], "search");
            assert_eq!(
                response.completion,
                if streamed {
                    ContentCompletion::Partial
                } else {
                    ContentCompletion::Complete
                }
            );
        }
    }
}

#[tokio::test]
async fn native_codex_buffered_api_checkpoints_wire_reasoning_and_never_retries_uncertainty() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for mode in [
            "completed",
            "truncated",
            "json",
            "malformed_sse",
            "invalid_utf8",
        ] {
            for string_api in [false, true] {
                let h = Harness::new(backend);
                let calls = Arc::new(AtomicUsize::new(0));
                let seen = calls.clone();
                let store = h.store.clone();
                let session_id = h.stream;
                let app = axum::Router::new().route("/responses", axum::routing::post(move || {
                    let seen = seen.clone();
                    let store = store.clone();
                    async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        let output = serde_json::json!([
                            {"type":"reasoning","id":"reason-1","encrypted_content":"opaque-continuation","summary":[{"type":"summary_text","text":"thinking fixture"}]},
                            {"type":"message","id":"message-1","content":[{"type":"output_text","text":"answer fixture"}]}
                        ]);
                        if mode == "json" {
                            return axum::response::Response::new(axum::body::Body::from(serde_json::json!({
                                "status":"completed", "output":output, "usage":{"input_tokens":7,"output_tokens":9}
                            }).to_string()));
                        }
                        let first = "data: {\"type\":\"response.output_audio.delta\",\"delta\":\"AAEC\"}\n\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"reason-1\",\"delta\":\"thinking fixture\"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"answer fixture\"}\n\n".to_string();
                        let second = format!("data: {}\n\ndata: {}\n\n", serde_json::json!({"type":"response.output_item.done","item":output[0]}), serde_json::json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":7,"output_tokens":9}}}));
                        let chunks = futures_util::stream::unfold(0, move |phase| {
                            let first=first.clone(); let second=second.clone(); let store=store.clone();
                            async move {
                                if phase == 0 {
                                    return Some((Ok::<_, std::io::Error>(first.into_bytes()), 1));
                                }
                                if phase == 1 {
                                    // This is a real transport backpressure boundary: the
                                    // server withholds the terminal frame until both
                                    // earlier deltas are durable, while chat() is pending.
                                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                                        loop {
                                            let page=store.read_page(&session_id,&EventCursor::beginning(session_id),None,100).expect("history");
                                            if page.events.iter().filter(|e|e.body.kind()==EventKind::ProviderResponseProgressObserved).count() >= 3 { break; }
                                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                                        }
                                    }).await.expect("wire deltas must be durable before chat returns");
                                    if mode == "completed" { return Some((Ok(second.into_bytes()), 2)); }
                                    if mode == "malformed_sse" { return Some((Ok(b"data: not-json\n\n".to_vec()), 2)); }
                                    if mode == "invalid_utf8" { return Some((Ok(vec![0xff]), 2)); }
                                }
                                None
                            }
                        });
                        axum::response::Response::new(axum::body::Body::from_stream(chunks))
                    }
                }));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("listener");
                let address = listener.local_addr().expect("address");
                let server = ::zeroclaw_spawn::spawn!(async move {
                    axum::serve(listener, app).await.expect("server");
                });
                let options = crate::ModelProviderRuntimeOptions {
                    provider_api_url: Some(format!("http://{address}")),
                    zeroclaw_dir: Some(h._dir.path().to_path_buf()),
                    secrets_encrypt: false,
                    ..Default::default()
                };
                let provider = crate::openai_codex::OpenAiCodexModelProvider::new(
                    "fixture",
                    &options,
                    Some("fixture-key"),
                )
                .expect("provider");
                let messages = [ChatMessage::user("fixture")];
                let result = scope_provider_capture(h.admission.clone(), async {
                    if string_api {
                        ProviderDispatch::from_ref(&provider)
                            .chat_with_history(&messages, "fixture", None)
                            .await
                    } else {
                        ProviderDispatch::from_ref(&provider)
                            .chat(
                                ChatRequest {
                                    thinking_level: None,
                                    messages: &messages,
                                    tools: None,
                                    thinking: None,
                                },
                                "fixture",
                                None,
                            )
                            .await
                            .map(|r| r.text.expect("text"))
                    }
                })
                .await;
                assert_eq!(calls.load(Ordering::SeqCst), 1, "no hidden physical retry");
                let events = h.events();
                let response: ProviderResponsePayload =
                    if matches!(mode, "truncated" | "malformed_sse" | "invalid_utf8") {
                        assert!(zeroclaw_api::session_events::capture::is_capture_stopped(
                            &result.expect_err("uncertain EOF")
                        ));
                        let EventData::InvocationOutcomeUnknown {
                            observed_partial_ref: Some(reference),
                            error_ref: Some(error),
                            ..
                        } = &events.last().expect("unknown").body.data
                        else {
                            panic!("typed unknown")
                        };
                        let diagnostic: ProviderDiagnostic = h.payload(error);
                        assert_eq!(
                            diagnostic.error_key,
                            if mode == "truncated" {
                                "provider_missing_final"
                            } else {
                                "provider_decode_error"
                            }
                        );
                        if mode != "truncated" {
                            assert_eq!(diagnostic.stage, DiagnosticStage::Decode);
                        }
                        h.payload(reference)
                    } else {
                        assert_eq!(result.expect("completed"), "answer fixture");
                        let EventData::ProviderAttemptCompleted { response_ref, .. } =
                            &events.last().expect("complete").body.data
                        else {
                            panic!("one terminal completion")
                        };
                        assert_eq!(
                            events
                                .iter()
                                .filter(|e| e.body.kind() == EventKind::ProviderAttemptCompleted)
                                .count(),
                            1
                        );
                        h.payload(response_ref)
                    };
                let text = response
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ResponseBlock::Text { text_ref } => {
                            Some(String::from_utf8(h.bytes(text_ref)).expect("utf8"))
                        }
                        _ => None,
                    })
                    .collect::<String>();
                assert_eq!(text, "answer fixture", "no doubled accumulated text");
                let reasoning = response
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ResponseBlock::Reasoning { payload_ref, .. } => {
                            Some(String::from_utf8(h.bytes(payload_ref)).expect("utf8"))
                        }
                        _ => None,
                    })
                    .collect::<String>();
                assert!(reasoning.contains("thinking fixture"));
                if mode != "json" {
                    assert!(response.blocks.iter().any(|block| matches!(block, ResponseBlock::Other {type_name,body_ref} if type_name == "response.output_audio.delta" && String::from_utf8(h.bytes(body_ref)).expect("media evidence").contains("AAEC"))), "unsupported media delta remains observable");
                }
                if matches!(mode, "completed" | "json") {
                    assert!(
                        reasoning.contains("opaque-continuation"),
                        "actual opaque replay content"
                    );
                    assert!(response.usage_ref.is_some());
                } else {
                    assert_eq!(response.completion, ContentCompletion::Partial);
                }
                server.abort();
            }
        }
    }
}

#[tokio::test]
async fn native_http_header_and_error_frame_evidence_survives_protocol_adapters() {
    use axum::{Router, routing::post};
    let app = Router::new()
        .route("/http", post(|| async {
            (axum::http::StatusCode::TOO_MANY_REQUESTS,
             [("x-request-id", "fixture-request"), ("retry-after", "7")],
             r#"{"error":{"code":"rate_limit_exceeded","message":"fixture failure"}}"#)
        }))
        .route("/stream", post(|| async {
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"fixture limit\"}}}\n\n"
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = ::zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for endpoint in ["http", "stream"] {
            let h = Harness::new(backend);
            let port = h
                .admission
                .admit(ProviderDispatchIntent {
                    requested_route: None,
                    previous_attempt_event_id: None,
                    tool_round_policy: zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                    thinking: None,
                    provider_ref: "fixture".into(),
                    model: "fixture-model".into(),
                    messages: vec![ChatMessage::user("fixture")],
                    tools: None,
                    temperature: None,
                })
                .await
                .expect("admit");
            let mut recorder = Recorder {
                port,
                blocks: Vec::new(),
                last_progress: None,
                captured_bytes: 0,
                usage_ref: None,
                finish_ref: None,
                served_ref: None,
                adapter_response_observed: false,
                completed: false,
                pending_signed_projection: None,
                pending_position: None,
            };
            let request = reqwest::Client::new().post(format!("http://{address}/{endpoint}"));
            let error = if endpoint == "http" {
                crate::api_error("fixture", request.send().await.expect("response")).await
            } else {
                let (tx, mut rx) = tokio::sync::mpsc::channel(8);
                crate::openai::run_responses_sse(
                    request,
                    &tx,
                    false,
                    crate::StreamIdleBound::from_duration(std::time::Duration::from_secs(5)),
                )
                .await;
                anyhow::Error::new(
                    rx.recv()
                        .await
                        .expect("error frame")
                        .expect_err("explicit service error"),
                )
            };
            assert!(recorder.error(&error).await.expect("durable failure"));
            let events = h.events();
            let EventData::ProviderAttemptFailed { error_ref, .. } =
                &events.last().expect("terminal").body.data
            else {
                panic!("explicit failure must not become unknown")
            };
            let diagnostic: ProviderDiagnostic = h.payload(error_ref);
            if endpoint == "http" {
                assert!(
                    matches!(&diagnostic.protocol_evidence[..], [ProtocolEvidence::Http {
                    status_code:429,provider_error_code:Some(code),provider_request_id:Some(id),retry_after:Some(retry),
                }] if code=="rate_limit_exceeded" && id=="fixture-request" && retry=="7")
                );
            } else {
                assert_eq!(diagnostic.error_key, "provider_context_limit");
                assert_eq!(
                    diagnostic.protocol_evidence,
                    vec![ProtocolEvidence::StreamTermination {
                        evidence: "provider_error_code=context_length_exceeded".into()
                    }]
                );
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn native_anthropic_preserves_complete_and_interrupted_wire_observations() {
    let _proxy_guard = crate::RuntimeProxyTestGuard::acquire().await;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for (completed, forced_nonstream) in [(false, false), (true, false), (true, true)] {
            let h = Harness::new(backend);
            let requests = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
            let recorded = requests.clone();
            let signature = "sk-fixture-signature\n with whitespace ";
            let thinking = "weigh the options\n token=fixture-secret ";
            let signed = serde_json::json!({"thinking":thinking,"signature":signature}).to_string();
            let opaque =
                serde_json::json!({"type":"redacted_thinking","data":"sk-opaque-continuation"});
            let native_response = serde_json::json!({
                "model":"claude-sonnet-4-6",
                "content":[
                    {"type":"thinking","thinking":thinking,"signature":signature},
                    opaque.clone(),
                    {"type":"text","text":"answer"},
                    {"type":"tool_use","id":"call_fixture","name":"fixture","input":{"query":"hello"}},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAEC"}},
                    {"type":"future_content","result":"retained"},
                ],
                "stop_reason":"end_turn",
            });
            let mut frames = vec![
                serde_json::json!({"type":"message_start","message":{"id":"fixture","model":"claude-sonnet-4-6"}}),
                serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
                serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":thinking}}),
                serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":signature,"api_key":"fixture-secret"}}),
            ];
            if completed {
                frames.extend([
                    serde_json::json!({"type":"content_block_stop","index":0}),
                    serde_json::json!({"type":"content_block_start","index":1,"content_block":opaque}),
                    serde_json::json!({"type":"content_block_stop","index":1}),
                    serde_json::json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
                    serde_json::json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"answer"}}),
                    serde_json::json!({"type":"content_block_stop","index":2}),
                    serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                    serde_json::json!({"type":"message_stop"}),
                ]);
            }
            let wire = frames
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect::<String>();
            let app = axum::Router::new().route(
                "/v1/messages",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    let wire = wire.clone();
                    let native_response = native_response.clone();
                    async move {
                        recorded.lock().await.push(body);
                        if !forced_nonstream {
                            axum::response::Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from(wire))
                                .unwrap()
                        } else {
                            axum::response::Response::builder()
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(native_response.to_string()))
                                .unwrap()
                        }
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = ::zeroclaw_spawn::spawn!(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let provider = crate::anthropic::AnthropicModelProvider::builder("fixture")
                .credential(Some("fixture-key"))
                .base_url(&format!("http://{address}"))
                .build();
            let messages = [
                ChatMessage::user("fixture"),
                ChatMessage::assistant_tool_calls(
                    "working",
                    vec![zeroclaw_api::model_provider::ToolCall {
                        id: "incoming-call".into(),
                        name: "fixture".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    Some(format!("{signed}\n{opaque}")),
                ),
                ChatMessage::tool_result(zeroclaw_api::model_provider::ToolResultMessage {
                    tool_call_id: "incoming-call".into(),
                    tool_name: "fixture".into(),
                    content: "done".into(),
                    success: Some(false),
                    attachments: Vec::new(),

                    session_prompt_tool_result: false,
                }),
            ];
            let events = scope_provider_capture(h.admission.clone(), async {
                ProviderDispatch::from_ref(&provider)
                    .stream_chat(
                        ChatRequest {
                            thinking_level: None,
                            messages: &messages,
                            tools: None,
                            thinking: Some(zeroclaw_api::model_provider::NativeThinkingParams {
                                budget_tokens: 2_048,
                                display: if forced_nonstream {
                                    None
                                } else {
                                    Some(zeroclaw_api::model_provider::ThinkingDisplay::Updates)
                                },
                            }),
                        },
                        "claude-sonnet-4-6",
                        None,
                        StreamOptions::new(true),
                    )
                    .collect::<Vec<_>>()
                    .await
            })
            .await;
            assert_eq!(events.iter().all(Result::is_ok), completed);
            let history = h.events();
            let response: ProviderResponsePayload = history
                .iter()
                .find_map(|event| match &event.body.data {
                    EventData::ProviderAttemptCompleted { response_ref, .. } => {
                        Some(h.payload(response_ref))
                    }
                    EventData::InvocationOutcomeUnknown {
                        observed_partial_ref: Some(response_ref),
                        ..
                    } => Some(h.payload(response_ref)),
                    _ => None,
                })
                .expect("durable response");
            if !completed {
                let diagnostic = history
                    .iter()
                    .find_map(|event| match &event.body.data {
                        EventData::InvocationOutcomeUnknown {
                            error_ref: Some(reference),
                            ..
                        } => Some(h.payload::<ProviderDiagnostic>(reference)),
                        _ => None,
                    })
                    .expect("interrupted diagnostic");
                assert_eq!(diagnostic.error_key, "provider_missing_final");
                assert_eq!(diagnostic.stage, DiagnosticStage::ConsumeStream);
            }
            let partial = response.blocks.iter().find_map(|block| match block {
                ResponseBlock::Reasoning {
                    representation_kind,
                    payload_ref,
                    completion: ContentCompletion::Partial,
                    replay_requirement,
                } if representation_kind == "signature_delta"
                    && replay_requirement == "display_only" =>
                {
                    Some(h.payload::<serde_json::Value>(payload_ref))
                }
                _ => None,
            });
            if forced_nonstream {
                assert!(partial.is_none());
            } else {
                let partial = partial.expect("durable partial signature");
                assert_eq!(partial["activity"]["delta"]["signature"], signature);
                assert_eq!(partial["activity"]["delta"]["api_key"], "fixture-secret");
            }
            let readable = response
                .blocks
                .iter()
                .find_map(|block| match block {
                    ResponseBlock::Reasoning {
                        representation_kind,
                        payload_ref,
                        ..
                    } if representation_kind == "human_readable_delta" => {
                        Some(h.bytes(payload_ref))
                    }
                    _ => None,
                })
                .expect("original readable thinking");
            assert_eq!(readable, thinking.as_bytes());
            let finalized = response
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ResponseBlock::Reasoning {
                        representation_kind,
                        payload_ref,
                        completion: ContentCompletion::Complete,
                        ..
                    } if representation_kind == crate::anthropic::SIGNED_REPLAY_REPRESENTATION => {
                        Some(h.bytes(payload_ref))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                finalized,
                if completed {
                    vec![signed.as_bytes().to_vec()]
                } else {
                    vec![]
                }
            );
            assert!(!response.blocks.iter().any(|block| matches!(block,
                ResponseBlock::Reasoning { representation_kind, .. } if representation_kind == "provider_replay"
            )), "compatibility projection must not create a second canonical copy");
            if completed {
                let retained_opaque = response
                    .blocks
                    .iter()
                    .find_map(|block| match block {
                        ResponseBlock::Reasoning {
                            representation_kind,
                            payload_ref,
                            ..
                        } if representation_kind == "redacted_thinking" => {
                            Some(h.bytes(payload_ref))
                        }
                        _ => None,
                    })
                    .expect("opaque continuation");
                assert_eq!(retained_opaque, opaque.to_string().as_bytes());
                if forced_nonstream {
                    let block_kinds: Vec<_> = response
                        .blocks
                        .iter()
                        .filter(|block| !matches!(block, ResponseBlock::Other { type_name, .. } if type_name == "provider.content_metadata"))
                        .map(|block| match block {
                            ResponseBlock::Reasoning { .. } => "reasoning",
                            ResponseBlock::Text { .. } => "text",
                            ResponseBlock::ToolCall { .. } => "tool",
                            ResponseBlock::Media { .. } => "media",
                            ResponseBlock::Other { .. } => "other",
                        })
                        .collect();
                    assert_eq!(
                        block_kinds,
                        [
                            "reasoning",
                            "reasoning",
                            "reasoning",
                            "text",
                            "tool",
                            "media",
                            "other"
                        ]
                    );
                    assert_eq!(
                        events
                            .iter()
                            .filter(|event| matches!(event, Ok(StreamEvent::TextDelta(_))))
                            .count(),
                        1
                    );
                    assert_eq!(
                        events
                            .iter()
                            .filter(|event| matches!(event, Ok(StreamEvent::ToolCall(_))))
                            .count(),
                        1
                    );
                    let media = response
                        .blocks
                        .iter()
                        .find_map(|block| match block {
                            ResponseBlock::Media {
                                received: MediaReceived::Captured { representation_ref },
                                ..
                            } => Some(h.bytes(representation_ref)),
                            _ => None,
                        })
                        .expect("forced nonstream retains received image bytes");
                    assert_eq!(media, [0, 1, 2]);
                    assert!(response.blocks.iter().any(|block| matches!(block,
                        ResponseBlock::Other { type_name, .. } if type_name == "future_content"
                    )));
                    let served = history
                        .iter()
                        .find_map(|event| match &event.body.data {
                            EventData::ProviderAttemptCompleted {
                                served_attribution_ref: Some(reference),
                                ..
                            } => Some(h.payload::<serde_json::Value>(reference)),
                            _ => None,
                        })
                        .expect("served model retains protocol attribution");
                    assert_eq!(served["model"], "claude-sonnet-4-6");
                    let finish: serde_json::Value = h.payload(
                        response
                            .finish_evidence_ref
                            .as_ref()
                            .expect("protocol finish evidence"),
                    );
                    assert_eq!(finish["stop_reason"], "end_turn");
                }
                let continuation = events
                    .into_iter()
                    .filter_map(|event| match event.unwrap() {
                        StreamEvent::ReasoningFinalized(value) => Some(value),
                        _ => None,
                    })
                    .collect::<String>();
                assert_eq!(continuation, format!("{signed}\n{opaque}"));
            }
            let requests = requests.lock().await;
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests[0]["messages"][1]["content"],
                serde_json::json!([
                    {"type":"thinking", "thinking":thinking, "signature":signature},
                    {"type":"redacted_thinking", "data":"sk-opaque-continuation"},
                    {"type":"text", "text":"working"},
                    {"type":"tool_use", "id":"incoming-call", "name":"fixture", "input":{}}
                ])
            );
            assert_eq!(requests[0]["messages"][2]["content"][0]["is_error"], true);
            server.abort();
        }
    }
}

//! Cross-subsystem Agent + RPC transcript fixture test relocated from `zeroclaw-kernel`.

use crate::agent::agent::ProviderSwitchConfig;
use crate::agent::dispatcher::NativeToolDispatcher;
use crate::agent::{Agent, TurnEvent};
use crate::observability::NoopObserver;
use crate::tools::Tool;
use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use zeroclaw_api::model_provider::{ChatMessage, ChatRequest, ModelProvider};
use zeroclaw_config::schema::Config;

type RoundRequests = Arc<
    Mutex<
        Vec<(
            zeroclaw_api::model_provider::ToolRoundPolicy,
            Vec<ChatMessage>,
        )>,
    >,
>;

struct RoundPolicyProvider {
    responses: Mutex<Vec<zeroclaw_providers::ChatResponse>>,
    requests: RoundRequests,
    streaming: bool,
    capable: bool,
}

impl RoundPolicyProvider {
    fn respond(
        &self,
        request: ChatRequest<'_>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> zeroclaw_providers::ChatResponse {
        self.requests
            .lock()
            .push((policy, request.messages.to_vec()));
        self.responses.lock().remove(0)
    }
}

impl zeroclaw_api::attribution::Attributable for RoundPolicyProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }

    fn alias(&self) -> &str {
        "custom.rounds"
    }
}

#[async_trait]
impl ModelProvider for RoundPolicyProvider {
    fn supports_native_tools(&self) -> bool {
        true
    }
    fn supports_single_tool_rounds(&self, _model: &str) -> bool {
        self.capable
    }
    fn supports_streaming(&self) -> bool {
        self.streaming
    }
    fn supports_streaming_tool_events(&self) -> bool {
        self.streaming
    }

    async fn chat_with_system(
        &self,
        _system: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        unreachable!("fixture uses structured requests")
    }

    async fn chat_with_tool_round_policy(
        &self,
        request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> Result<zeroclaw_providers::ChatResponse> {
        Ok(self.respond(request, policy))
    }

    fn stream_chat_with_tool_round_policy(
        &self,
        request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
        _options: zeroclaw_providers::traits::StreamOptions,
        policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    ) -> futures_util::stream::BoxStream<
        'static,
        zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
    > {
        use futures_util::StreamExt;
        use zeroclaw_providers::traits::{StreamChunk, StreamEvent};
        let response = self.respond(request, policy);
        let mut events = vec![Ok(StreamEvent::TextDelta(StreamChunk::delta(
            response.text.unwrap_or_default(),
        )))];
        events.extend(
            response
                .tool_calls
                .into_iter()
                .map(|call| Ok(StreamEvent::ToolCall(call))),
        );
        events.push(Ok(StreamEvent::Usage(response.usage.unwrap())));
        events.push(Ok(StreamEvent::Final));
        futures_util::stream::iter(events).boxed()
    }
}

struct RoundCountingTool(Arc<AtomicUsize>);

impl zeroclaw_api::attribution::Attributable for RoundCountingTool {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
    }
    fn alias(&self) -> &str {
        "echo"
    }
}

#[async_trait]
impl Tool for RoundCountingTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Returns a counted fixture result"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(crate::tools::ToolResult {
            success: true,
            output: format!("result-{n}").into(),
            error: None,
        })
    }
}

fn round_response(text: &str, ids: &[&str], input_tokens: u64) -> zeroclaw_providers::ChatResponse {
    zeroclaw_providers::ChatResponse {
        text: Some(text.into()),
        tool_calls: ids
            .iter()
            .map(|id| zeroclaw_providers::ToolCall {
                id: (*id).into(),
                name: "echo".into(),
                arguments: "{}".into(),
                extra_content: None,
            })
            .collect(),
        usage: Some(zeroclaw_providers::traits::TokenUsage {
            reasoning_tokens: None,
            provider_total_tokens: None,
            provider_cost_usd: None,
            input_tokens: Some(input_tokens),
            output_tokens: Some(5),
            ..Default::default()
        }),
        reasoning_content: None,
        output_blocks: Vec::new(),
    }
}

fn round_agent(
    responses: Vec<zeroclaw_providers::ChatResponse>,
    streaming: bool,
    capable: bool,
    opt_in: Option<bool>,
) -> (Agent, RoundRequests, Arc<AtomicUsize>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let executions = Arc::new(AtomicUsize::new(0));
    let provider: Box<dyn ModelProvider> = Box::new(RoundPolicyProvider {
        responses: Mutex::new(responses),
        requests: Arc::clone(&requests),
        streaming,
        capable: true,
    });
    let provider: Box<dyn ModelProvider> = if capable {
        provider
    } else {
        Box::new(zeroclaw_providers::reliable::ReliableModelProvider::new(
            "rounds",
            vec![
                ("custom.rounds".into(), provider),
                (
                    "custom.unsupported".into(),
                    Box::new(RoundPolicyProvider {
                        responses: Mutex::new(vec![]),
                        requests: Arc::clone(&requests),
                        streaming,
                        capable: false,
                    }),
                ),
            ],
            0,
            1,
        ))
    };
    let mut agent_cfg = zeroclaw_config::schema::AliasedAgentConfig::default();
    agent_cfg.resolved.max_tool_iterations = 3;
    let mut config = Config::default();
    config.agents.insert(
        "round-agent".into(),
        zeroclaw_config::schema::AliasedAgentConfig {
            runtime_profile: "interactive".into(),
            ..Default::default()
        },
    );
    config.runtime_profiles.insert(
        "interactive".into(),
        zeroclaw_config::schema::RuntimeProfileConfig {
            single_tool_rounds: opt_in,
            ..Default::default()
        },
    );
    let agent = Agent::builder()
        .model_provider(provider)
        .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
            vec![Box::new(RoundCountingTool(Arc::clone(&executions)))],
        ))
        .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
        .observer(Arc::new(NoopObserver {}))
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(std::path::PathBuf::from("/tmp"))
        .agent_alias("round-agent".into())
        .model_provider_name("custom.rounds".into())
        .model_name("round-model".into())
        .model_route_resolver(Arc::new(
            zeroclaw_providers::router::ModelRouteResolver::new(
                vec![],
                "custom.rounds".into(),
                "round-model".into(),
            ),
        ))
        .config(agent_cfg)
        .provider_switch_config(ProviderSwitchConfig {
            config: Some(Arc::new(config)),
            live_config: None,
            live: None,
        })
        .build()
        .expect("round agent builds");
    (agent, requests, executions)
}

#[tokio::test]
async fn single_tool_rounds_rpc_transcript_matches_final_renderer_fixture() {
    let fixture_text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/single-tool-rounds.json"
    ));
    // Each published crate is self-contained; workspace tests also pin their copies.
    let zerocode = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/zerocode");
    if zerocode.join("Cargo.toml").is_file() {
        assert_eq!(
            std::fs::read_to_string(zerocode.join("tests/fixtures/single-tool-rounds.json"))
                .unwrap(),
            fixture_text
        );
    }
    let fixture: serde_json::Value = serde_json::from_str(fixture_text).unwrap();
    let notice = crate::i18n::get_required_cli_string("turn-single-tool-rounds-unsupported");
    assert_eq!(fixture["unsupported_notice"], notice);
    for streaming in [false, true] {
        for capable in [true, false] {
            let (mut agent, _, executions) = round_agent(
                vec![
                    round_response("before-first", &["call-one"], 10),
                    round_response("after-first", &["call-two"], 20),
                    round_response("done", &[], 30),
                ],
                streaming,
                capable,
                Some(true),
            );
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            agent
                .turn_streamed("perform two steps", tx, None)
                .await
                .unwrap();
            assert_eq!(executions.load(Ordering::SeqCst), 2);
            // Only transcript events affect this fixture; usage has separate coverage.
            let notifications = std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|event| {
                    matches!(
                        event,
                        TurnEvent::Chunk { .. }
                            | TurnEvent::ToolCall { .. }
                            | TurnEvent::ToolResult { .. }
                    )
                })
                .map(|event| {
                    let encoded = crate::rpc::dispatch::notification_for_turn_event_for_test(
                        "sess-1", &event,
                    )
                    .unwrap();
                    serde_json::from_str::<serde_json::Value>(&encoded).unwrap()
                })
                .collect::<Vec<_>>();
            let mut expected = fixture["updates"].as_array().unwrap().clone();
            if !capable {
                expected.insert(
                    0,
                    serde_json::json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": {"type": "agent_message_chunk", "session_id": "sess-1", "text": format!("{notice}\n\n")}
                    }),
                );
            }
            assert_eq!(
                notifications, expected,
                "streaming={streaming}, capable={capable}"
            );
        }
    }
}

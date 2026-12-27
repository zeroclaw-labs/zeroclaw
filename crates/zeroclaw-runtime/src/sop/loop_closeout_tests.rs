//! Real SOP settlement through the kernel turn loop after a repetition refusal.
use crate::agent::turn::*;
use crate::observability::NoopObserver;
use std::sync::{Arc, Mutex};
use zeroclaw_api::ingress::IngressContext;
use zeroclaw_api::model_provider::{ChatMessage, ChatResponse, ModelProvider, ToolCall};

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
        output_blocks: Vec::new(),
    }
}

#[derive(Default)]
struct ScriptedProvider {
    responses: Mutex<Vec<ChatResponse>>,
    requests: Mutex<Vec<Vec<ChatMessage>>>,
}

impl zeroclaw_api::attribution::Attributable for ScriptedProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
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
        request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        self.requests
            .lock()
            .expect("request log lock")
            .push(request.messages.to_vec());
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
    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
        Ok(crate::tools::ToolResult {
            success: true,
            output: args.to_string().into(),
            error: None,
        })
    }
}

async fn run_loop_review_scenario(
    provider: &ScriptedProvider,
    tools_registry: &crate::tools::scoped::ScopedToolRegistry,
    hooks: Option<&crate::hooks::HookRunner>,
    history: &mut Vec<ChatMessage>,
    knobs: &LoopKnobs,
) -> anyhow::Result<String> {
    run_loop_review_scenario_with_context_budget(provider, tools_registry, hooks, history, knobs, 0)
        .await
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

struct QueueSopForLoopReview {
    engine: Arc<Mutex<crate::sop::SopEngine>>,
    action: crate::sop::types::SopRunAction,
}

impl zeroclaw_api::attribution::Attributable for QueueSopForLoopReview {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
    }
    fn alias(&self) -> &str {
        "queue_sop"
    }
}

#[async_trait::async_trait]
impl crate::tools::Tool for QueueSopForLoopReview {
    fn name(&self) -> &str {
        "queue_sop"
    }
    fn description(&self) -> &str {
        "queue a test SOP action"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
        crate::sop::executor::enqueue_live_action(Arc::clone(&self.engine), None, &self.action);
        Ok(crate::tools::ToolResult {
            success: true,
            output: "queued".into(),
            error: None,
        })
    }
}

#[tokio::test]
async fn loop_closeout_settles_sop_queued_by_a_completed_sibling_tool() {
    crate::install_default_ports();
    let (engine, run_id, action) =
        super::turn_reassembly_tests::start_single_step_with_capability(None, None);
    let mut calls: Vec<_> = (0..4)
        .map(|i| tool_call(&format!("repeat-{i}"), "repeat", serde_json::json!({"n":1})))
        .collect();
    calls.push(tool_call("sop", "queue_sop", serde_json::json!({})));
    let provider = ScriptedProvider {
        responses: Mutex::new(vec![ChatResponse {
            text: None,
            tool_calls: calls,
            usage: None,
            reasoning_content: None,
            output_blocks: Vec::new(),
        }]),
        ..Default::default()
    };
    let tools = registry_with(vec![
        Box::new(EchoTool {
            name: "repeat".into(),
        }),
        Box::new(QueueSopForLoopReview {
            engine: Arc::clone(&engine),
            action,
        }),
    ]);
    let mut history = vec![ChatMessage::system("test"), ChatMessage::user("run")];
    let output = run_loop_review_scenario(
        &provider,
        &tools,
        None,
        &mut history,
        &LoopKnobs {
            dedup_enabled: false,
            ..Default::default()
        },
    )
    .await
    .expect("closeout");
    assert!(output.contains(&crate::i18n::get_required_cli_string("turn-loop-detected")));
    let engine = engine.lock().expect("engine lock");
    let run = engine.get_run(&run_id).expect("retained run");
    assert_eq!(run.status, crate::sop::types::SopRunStatus::Completed);
    assert_eq!(
        run.step_results.len(),
        1,
        "queued SOP step cannot disappear at closeout"
    );
    assert_eq!(
        run.step_results[0].status,
        crate::sop::types::SopStepStatus::Completed
    );
}

#[tokio::test]
async fn a_loop_note_waits_until_a_nested_step_reply_is_no_longer_last() {
    crate::install_default_ports();
    let (engine, _, action) =
        super::turn_reassembly_tests::start_single_step_with_capability(None, None);
    let calls = |tool_calls| ChatResponse {
        text: None,
        tool_calls,
        usage: None,
        reasoning_content: None,
        output_blocks: Vec::new(),
    };
    let mut first: Vec<_> = (0..3)
        .map(|i| tool_call(&format!("repeat-{i}"), "repeat", serde_json::json!({"n":1})))
        .collect();
    first.push(tool_call("sop", "queue_sop", serde_json::json!({})));
    let provider = ScriptedProvider {
        responses: Mutex::new(vec![
            calls(first),
            text_response(),
            calls(vec![tool_call(
                "other",
                "other",
                serde_json::json!({"n":2}),
            )]),
        ]),
        ..Default::default()
    };
    let tools = registry_with(vec![
        Box::new(EchoTool {
            name: "repeat".into(),
        }),
        Box::new(EchoTool {
            name: "other".into(),
        }),
        Box::new(QueueSopForLoopReview {
            engine: Arc::clone(&engine),
            action,
        }),
    ]);
    let mut history = vec![ChatMessage::system("test"), ChatMessage::user("run")];
    run_loop_review_scenario(
        &provider,
        &tools,
        None,
        &mut history,
        &LoopKnobs {
            dedup_enabled: false,
            ..Default::default()
        },
    )
    .await
    .expect("turn completes");

    let requests = provider.requests.lock().expect("request log lock");
    // The parent, the nested step, then the parent twice more.
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2].last().expect("a message").role, "assistant");
    for pair in requests[1..].windows(2) {
        let same = pair[0]
            .iter()
            .zip(&pair[1])
            .all(|(before, after)| before.role == after.role && before.content == after.content);
        assert!(same, "an earlier message changed");
    }
    let notes = |messages: &[ChatMessage]| -> usize {
        messages
            .iter()
            .map(|message| message.content.matches("Loop detection").count())
            .sum()
    };
    let (last, earlier) = requests[3].split_last().expect("a message");
    assert_eq!(last.role, "tool");
    assert_eq!(notes(std::slice::from_ref(last)), 1);
    assert_eq!(
        notes(earlier) + requests[..3].iter().map(|r| notes(r)).sum::<usize>(),
        0
    );
    assert_eq!(notes(&history), 0);
}

fn registry_with(
    tools: Vec<Box<dyn crate::tools::Tool>>,
) -> crate::tools::scoped::ScopedToolRegistry {
    crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(tools)
}

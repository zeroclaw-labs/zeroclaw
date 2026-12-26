//! Cross-subsystem tool-call-loop + SOP integration tests relocated from `zeroclaw-kernel`.

use crate::agent::loop_::*;
use crate::observability::NoopObserver;
use crate::tools::Tool;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use zeroclaw_api::ingress::IngressContext;
use zeroclaw_api::model_provider::{
    ChatMessage, ChatRequest, ChatResponse, ModelProvider, ProviderCapabilities, ToolCall,
};
use zeroclaw_api::tool::Tool as TestTool;

fn test_context_limits(
    context_token_budget: usize,
) -> zeroclaw_config::schema::ResolvedContextLimits {
    zeroclaw_config::schema::ResolvedContextLimits {
        model_context_window: zeroclaw_config::schema::UNCONFIGURED_CONTEXT_WINDOW_FALLBACK,
        context_token_budget,
        model_context_window_source:
            zeroclaw_config::schema::ModelContextWindowSource::CompatibilityFallback,
    }
}

fn extract_sop_started_run_id(content: &str) -> Option<String> {
    content
        .split("SOP run started: ")
        .nth(1)
        .and_then(|rest| rest.lines().next())
        .map(str::to_string)
}

fn sop_started_run_id_from_history(history: &[ChatMessage]) -> Option<String> {
    history.iter().find_map(|msg| {
        if let Some(content) = msg.content.strip_prefix("[Tool results]\n")
            && let Some(run_id) = extract_sop_started_run_id(content)
        {
            return Some(run_id);
        }

        if msg.role == "tool"
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&msg.content)
            && let Some(content) = value.get("content").and_then(|content| content.as_str())
        {
            return extract_sop_started_run_id(content);
        }

        extract_sop_started_run_id(&msg.content)
    })
}

struct ScriptedModelProvider {
    responses: Arc<Mutex<VecDeque<ChatResponse>>>,
    capabilities: ProviderCapabilities,
}

impl ScriptedModelProvider {
    fn from_text_responses(responses: Vec<&str>) -> Self {
        let scripted = responses
            .into_iter()
            .map(|text| ChatResponse {
                text: Some(text.to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            })
            .collect();
        Self {
            responses: Arc::new(Mutex::new(scripted)),
            capabilities: ProviderCapabilities::default(),
        }
    }
}

#[async_trait]
impl ModelProvider for ScriptedModelProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("chat_with_system should not be used in scripted model_provider tests");
    }

    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        let mut responses = self
            .responses
            .lock()
            .expect("responses lock should be valid");
        responses
            .pop_front()
            .ok_or_else(|| anyhow::Error::msg("scripted model_provider exhausted responses"))
    }
}
impl ::zeroclaw_api::attribution::Attributable for ScriptedModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "ScriptedModelProvider"
    }
}

struct CountingTool {
    name: String,
    invocations: Arc<AtomicUsize>,
}
zeroclaw_api::mock_tool_attribution!(CountingTool);

impl CountingTool {
    fn new(name: &str, invocations: Arc<AtomicUsize>) -> Self {
        Self {
            name: name.to_string(),
            invocations,
        }
    }
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Counts executions for loop-stability tests"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "value": { "type": "string" }
            }
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        let value = args
            .get("value")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        Ok(crate::tools::ToolResult {
            success: true,
            output: format!("counted:{value}").into(),
            error: None,
        })
    }
}

/// Records the SOP step scope in force on the task when called.
struct ScopeProbe {
    seen: Arc<std::sync::Mutex<Option<crate::ports::sop::ActiveStepScopeHandle>>>,
}

zeroclaw_api::mock_tool_attribution!(ScopeProbe);

#[async_trait]
impl Tool for ScopeProbe {
    fn name(&self) -> &str {
        "scope_probe"
    }

    fn description(&self) -> &str {
        "Records the active step scope"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
        *self.seen.lock().expect("probe lock") = crate::ports::sop::active_step_scope();
        Ok(crate::tools::ToolResult {
            success: true,
            output: "probed".into(),
            error: None,
        })
    }
}

struct NamedMockTool {
    the_name: &'static str,
}
zeroclaw_api::mock_tool_attribution!(NamedMockTool);

#[async_trait]
impl TestTool for NamedMockTool {
    fn name(&self) -> &str {
        self.the_name
    }
    fn description(&self) -> &str {
        ""
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
        Ok(crate::tools::ToolResult {
            success: true,
            output: crate::tools::ToolOutput::default(),
            error: None,
        })
    }
}

fn mock_tool(name: &'static str) -> Box<dyn TestTool> {
    Box::new(NamedMockTool { the_name: name })
}

#[tokio::test]
async fn run_tool_call_loop_executes_queued_sop_steps_after_sop_execute() {
    crate::install_default_ports();
    let turn_id = uuid::Uuid::new_v4().to_string();
    let model_provider = ScriptedModelProvider::from_text_responses(vec![
        r#"<tool_call>
{"name":"sop_execute","arguments":{"name":"live-sop"}}
</tool_call>"#,
        "step one done",
        "step two done",
        "outer done",
    ]);

    let sop = crate::sop::Sop {
        name: "live-sop".to_string(),
        description: "live sop".to_string(),
        version: "1".to_string(),
        priority: crate::sop::SopPriority::Normal,
        execution_mode: crate::sop::SopExecutionMode::Auto,
        triggers: vec![crate::sop::SopTrigger::Manual],
        steps: vec![
            crate::sop::SopStep {
                number: 1,
                title: "First".to_string(),
                body: "Do the first step".to_string(),
                suggested_tools: Vec::new(),
                requires_confirmation: false,
                kind: crate::sop::SopStepKind::default(),
                schema: None,
                ..crate::sop::SopStep::default()
            },
            crate::sop::SopStep {
                number: 2,
                title: "Second".to_string(),
                body: "Do the second step".to_string(),
                suggested_tools: Vec::new(),
                requires_confirmation: false,
                kind: crate::sop::SopStepKind::default(),
                schema: None,
                ..crate::sop::SopStep::default()
            },
        ],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: false,
        admission_policy: crate::sop::types::SopAdmissionPolicy::Parallel,
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    };
    let mut engine = crate::sop::SopEngine::new(zeroclaw_config::schema::SopConfig::default());
    engine.replace_sops_for_test(vec![sop]);
    let engine = Arc::new(Mutex::new(engine));
    let tools_registry =
        crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
            crate::tools::SopExecuteTool::new(Arc::clone(&engine)),
        )]);

    let mut history = vec![
        ChatMessage::system("test-system"),
        ChatMessage::user("start the live sop"),
    ];
    let observer = NoopObserver;

    let result = run_tool_call_loop(ToolLoop {
        parent_agent_alias: None,
        served_route_sink: None,
        sop_reassembly: None,
        capability_binding: None,
        exec: ResolvedAgentExecution {
            live_sop_interactive: false,
            model_access: ResolvedModelAccess {
                model_provider: &model_provider,
                provider_name: "mock-provider",
                model: "mock-model",
                dispatch_model: "mock-model",
                temperature: Some(0.0),
            },
            tools_registry: &tools_registry,
            observer: &observer,
            silent: true,
            approval: None,
            multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
            config: None,
            max_tool_iterations: 6,
            hooks: None,
            excluded_tools: &[],
            dedup_exempt_tools: &[],
            activated_tools: None,
            model_switch_callback: None,
            pacing: &zeroclaw_config::schema::PacingConfig::default(),
            strict_tool_parsing: false,
            parallel_tools: false,
            max_tool_result_chars: 0,
            keep_tool_context_turns: 2,
            context_limits: test_context_limits(0),
            context_limits_resolver: None,
            receipt_generator: None,
            knobs: &LoopKnobs::default(),
            security: None,
        },
        history: &mut history,
        // Test transcripts start fresh: no prior trim, no crumb.
        history_has_trim_breadcrumb: &mut false,
        injected_memory_preamble: &mut None,
        channel_name: "agent",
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
        agent_alias: Some("test-agent"),
        turn_id: &turn_id,
    })
    .await
    .expect("live SOP execution should complete");

    assert_eq!(result, "outer done");
    let started = sop_started_run_id_from_history(&history)
        .expect("sop_execute tool result should include a run id");
    let engine = engine.lock().unwrap();
    let run = engine
        .get_run(&started)
        .expect("run should remain queryable after completion");
    assert_eq!(run.status, crate::sop::SopRunStatus::Completed);
    assert_eq!(run.step_results.len(), 2);
    assert_eq!(run.step_results[0].output, "step one done");
    assert_eq!(run.step_results[1].output, "step two done");
}

#[tokio::test]
async fn run_tool_call_loop_enforces_sop_step_tool_scope() {
    crate::install_default_ports();
    struct ScopeCaptureProvider {
        inner: ScriptedModelProvider,
        requests: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
    }

    impl zeroclaw_api::attribution::Attributable for ScopeCaptureProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Attributable::role(&self.inner)
        }
        fn alias(&self) -> &str {
            "sop-scope-capture"
        }
    }

    #[async_trait]
    impl ModelProvider for ScopeCaptureProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            self.inner.capabilities()
        }
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("structured requests are used")
        }
        async fn chat(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.requests
                .lock()
                .unwrap()
                .push(request.messages.to_vec());
            self.inner.chat(request, model, temperature).await
        }
    }

    for (native, allow_search, cap, configless) in [
        (false, false, 0, false),
        (true, false, 0, false),
        (false, true, 0, false),
        (true, true, 0, false),
        (false, false, 900, false),
        (false, false, 10_000, false),
        (false, false, 900, true),
    ] {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let mut responses = vec![
            ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "outer-sop".to_string(),
                    name: "sop_execute".to_string(),
                    arguments: r#"{"name":"scoped-sop"}"#.to_string(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            },
            ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "step-denied".to_string(),
                    name: "denied_tool".to_string(),
                    arguments: r#"{"value":"blocked"}"#.to_string(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            },
            ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "step-probe".to_string(),
                    name: "scope_probe".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            },
            ChatResponse {
                text: Some("step recovered".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            },
            ChatResponse {
                text: Some("outer done".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            },
        ];
        if !native {
            for response in &mut responses {
                if !response.tool_calls.is_empty() {
                    let call = &response.tool_calls[0];
                    response.text = Some(format!(
                        "<tool_call>{{\"name\":\"{}\",\"arguments\":{}}}</tool_call>",
                        call.name, call.arguments
                    ));
                    response.tool_calls.clear();
                }
            }
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model_provider = ScopeCaptureProvider {
            inner: ScriptedModelProvider {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                capabilities: ProviderCapabilities {
                    native_tool_calling: native,
                    ..ProviderCapabilities::default()
                },
            },
            requests: Arc::clone(&requests),
        };

        let sop = crate::sop::Sop {
            name: "scoped-sop".to_string(),
            description: "scoped sop".to_string(),
            version: "1".to_string(),
            priority: crate::sop::SopPriority::Normal,
            execution_mode: crate::sop::SopExecutionMode::Auto,
            triggers: vec![crate::sop::SopTrigger::Manual],
            steps: vec![crate::sop::SopStep {
                number: 1,
                title: "Scoped".to_string(),
                body: "Use only allowed tools".to_string(),
                scope: Some(crate::sop::StepToolScope {
                    allow: Some(if allow_search {
                        vec![
                            "allowed_tool".to_string(),
                            "tool_search".to_string(),
                            "scope_probe".to_string(),
                        ]
                    } else {
                        vec!["allowed_tool".to_string(), "scope_probe".to_string()]
                    }),
                    deny: Vec::new(),
                }),
                ..crate::sop::SopStep::default()
            }],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: false,
            admission_policy: crate::sop::types::SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        };
        let mut engine = crate::sop::SopEngine::new(zeroclaw_config::schema::SopConfig {
            step_scope_enforce: true,
            ..zeroclaw_config::schema::SopConfig::default()
        });
        engine.replace_sops_for_test(vec![sop]);
        let engine = Arc::new(Mutex::new(engine));

        let allowed_invocations = Arc::new(AtomicUsize::new(0));
        let seen_scope = Arc::new(Mutex::new(None));
        let denied_invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(crate::tools::SopExecuteTool::new(Arc::clone(&engine))),
            mock_tool("tool_search"),
            Box::new(CountingTool::new(
                "allowed_tool",
                Arc::clone(&allowed_invocations),
            )),
            Box::new(CountingTool::new(
                "denied_tool",
                Arc::clone(&denied_invocations),
            )),
            Box::new(ScopeProbe {
                seen: Arc::clone(&seen_scope),
            }),
        ]);
        let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));
        activated.lock().unwrap().set_deferred_builtin_specs(
            tools_registry
                .iter()
                .filter(|tool| matches!(tool.name(), "allowed_tool" | "denied_tool"))
                .map(|tool| tool.spec())
                .collect(),
        );
        let workspace = tempdir().unwrap();
        let mut config = zeroclaw_config::schema::Config::default();
        config.runtime_profiles.insert(
            "scoped".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                max_system_prompt_chars: Some(cap),
                ..Default::default()
            },
        );
        config.agents.insert(
            "test-agent".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                runtime_profile: zeroclaw_config::providers::RuntimeProfileRef::new("scoped"),
                ..Default::default()
            },
        );
        let parent_prompt = crate::agent::loop_::build_system_prompt_for_turn(
            workspace.path(),
            "mock-model",
            &[],
            "",
            &[],
            None,
            None,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &model_provider,
            &tools_registry,
            &[],
            Some(&activated),
            false,
            zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            false,
            0,
            true,
            true,
            None,
            None,
        )
        .unwrap();

        let parent_prompt = parent_prompt.replacen(
            "## Safety",
            "## Hardware Access\nRetain hardware guidance.\n\n## Safety",
            1,
        );
        let parent_prompt = crate::agent::system_prompt::finalize_system_prompt(parent_prompt, cap);
        let scoped_prompts = Arc::new(crate::agent::turn::ToolProtocolPrompts::with_max_chars(
            parent_prompt.clone(),
            parent_prompt.clone(),
            cap,
        ));
        let mut history = vec![
            ChatMessage::system(&parent_prompt),
            ChatMessage::user("start the scoped sop"),
        ];
        let observer = NoopObserver;

        let multimodal_config = zeroclaw_config::schema::MultimodalConfig::default();
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let knobs = LoopKnobs::default();
        let mut history_has_trim_breadcrumb = false;
        let mut injected_memory_preamble = None;
        let turn = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                live_sop_interactive: false,
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal_config,
                config: (!configless).then_some(&config),
                max_tool_iterations: 6,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: Some(&activated),
                model_switch_callback: None,
                pacing: &pacing,
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &knobs,
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut history_has_trim_breadcrumb,
            injected_memory_preamble: &mut injected_memory_preamble,
            channel_name: "agent",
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
            agent_alias: Some("test-agent"),
            turn_id: &turn_id,
        });
        let result = if configless {
            crate::agent::turn::scope_tool_protocol_prompts(scoped_prompts, turn).await
        } else {
            turn.await
        }
        .expect("scoped SOP execution should complete");

        assert_eq!(result, "outer done");
        assert_eq!(allowed_invocations.load(Ordering::SeqCst), 0);
        assert_eq!(denied_invocations.load(Ordering::SeqCst), 0);
        let denial = if native {
            "Tool not available in this turn: denied_tool"
        } else {
            "[Tool call parse error]"
        };
        assert!(
            history.iter().any(|msg| msg.content.contains(denial)),
            "denied tool call must be rejected before execution: {history:?}"
        );

        // Child-run tools must see the same step boundary on live and
        // headless paths, including the restriction on model selection.
        let seen = seen_scope
            .lock()
            .unwrap()
            .take()
            .expect("a tool inside a live step must see the step scope");
        let excluded = seen.excluded(&["denied_tool".to_string(), "model_switch".to_string()]);
        assert!(
            excluded.iter().any(|t| t == "denied_tool")
                && excluded.iter().any(|t| t == "model_switch"),
            "the visible scope must carry the step's exclusions, got {excluded:?}"
        );

        let started = sop_started_run_id_from_history(&history)
            .expect("sop_execute tool result should include a run id");
        let engine = engine.lock().unwrap();
        let run = engine
            .get_run(&started)
            .expect("run should remain queryable after completion");
        assert_eq!(run.status, crate::sop::SopRunStatus::Completed);
        assert_eq!(run.step_results.len(), 1);
        assert_eq!(run.step_results[0].output, "step recovered");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        let prompt = |index: usize| {
            requests[index]
                .iter()
                .find(|message| message.role == "system")
                .unwrap()
                .content
                .as_str()
        };
        if cap == 0 || cap == 10_000 {
            assert!(prompt(0).contains("<available-deferred-builtin-tools>"));
        }
        for index in [1, 2, 3] {
            if cap > 0 {
                assert!(prompt(index).chars().count() <= cap);
                assert!(
                    prompt(index)
                        .trim_end()
                        .ends_with(crate::agent::prompt::TIMESTAMP_ORIENTATION.trim_end()),
                    "orientation missing: cap={cap}, configless={configless}, request={index}"
                );
                assert_eq!(
                    prompt(index)
                        .matches(crate::agent::prompt::TIMESTAMP_ORIENTATION)
                        .count(),
                    1
                );
            }
            assert_eq!(
                prompt(index).contains("<available-deferred-builtin-tools>"),
                allow_search
            );
            assert!(!prompt(index).contains("denied_tool - "));
            if allow_search {
                assert!(prompt(index).contains("allowed_tool - "));
                assert!(!prompt(index).contains("**allowed_tool**"));
            }
            if cap == 0 || cap == 10_000 {
                assert!(prompt(index).contains("Retain hardware guidance."));
            }
            if !native && !allow_search && (cap == 0 || cap == 10_000) {
                assert_eq!(prompt(index).matches("## Tool Use Protocol").count(), 1);
                assert!(prompt(index).contains("**allowed_tool**"));
                assert!(prompt(index).contains("Parameters:"));
                assert!(!prompt(index).contains("**denied_tool**"));
                assert!(!prompt(index).contains("**tool_search**"));
            }
        }
        assert_eq!(
            prompt(0),
            prompt(4),
            "step fallback must not mutate the parent prompt"
        );
        assert_eq!(history[0].content, prompt(4));
        assert_eq!(activated.lock().unwrap().hidden_builtin_names().len(), 2);
    }
}

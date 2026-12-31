use crate::agent::turn::{
    LoopKnobs, OwnedAgentExecution, SopStepReassembly, ToolProtocolPrompts, drive_live_sop_actions,
    scope_tool_protocol_prompts,
};
use anyhow::Result;
use std::sync::Arc;
use zeroclaw_api::model_provider::{ChatMessage, ModelProvider};
use zeroclaw_providers::ChatResponse;

const PARENT_MARKER: &str = "parent user message";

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
            output_blocks: Vec::new(),
        })
    }
}

/// Seed a step agent's owned execution context directly (the memo cache is
/// caller-owned precisely so tests can drive the REAL nested loop with a
/// scripted child provider — `assemble_owned_execution` binds providers
/// from config and cannot yield a capture double).
fn seeded_owned(
    requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
    tools: Vec<Box<dyn crate::tools::Tool>>,
    mcp_tool_names: std::collections::HashSet<String>,
    tool_filter_groups: Vec<zeroclaw_config::schema::ToolFilterGroup>,
    temperature: Option<f64>,
) -> OwnedAgentExecution {
    let mut agent = zeroclaw_config::schema::AliasedAgentConfig::default();
    agent.resolved.tool_filter_groups = tool_filter_groups;
    agent.resolved.max_tool_iterations = 3;
    OwnedAgentExecution {
        model_provider: Box::new(CaptureProvider { requests }),
        provider_name: "capture".into(),
        model: "capture-model".into(),
        temperature,
        tools_registry: crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(tools),
        approval: crate::approval::ApprovalManager::for_non_interactive(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        ),
        activated_tools: None,
        agent,
        risk_profile: zeroclaw_config::schema::RiskProfileConfig::default(),
        skills: Vec::new(),
        mcp_tool_names,
        mcp_prompt_section: String::new(),
        shell_profile: None,
        execution_admission: None,
        // Test fixture: no config-backed policy, so the default (its
        // `workspace_dir` is ".") stands in and the marker gate fails
        // closed under it.
        security: Arc::new(crate::security::SecurityPolicy::default()),
    }
}

/// Build a single-step SOP whose step delegates to `step_agent`, start it in a
/// fresh engine, and return the shared engine handle plus the first
/// `ExecuteStep` action (already resolved to a cross-agent step).
fn start_single_cross_agent_step(
    step_agent: &str,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    start_single_step_for(Some(step_agent), None, None)
}

fn start_single_step_for(
    step_agent: Option<&str>,
    capability: Option<crate::live_config_authority::AgentExecutionCapability>,
    owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    use crate::sop::types::{
        Sop, SopEvent, SopExecutionMode, SopPriority, SopRunAction, SopStep, SopTrigger,
        SopTriggerSource,
    };
    use zeroclaw_config::schema::SopConfig;

    crate::install_default_ports();
    let sop = Sop {
        name: "cross-agent".to_string(),
        description: "x".to_string(),
        version: "0.1.0".to_string(),
        priority: SopPriority::Normal,
        execution_mode: SopExecutionMode::Auto,
        triggers: vec![SopTrigger::Manual],
        steps: vec![SopStep {
            number: 1,
            title: "delegate".to_string(),
            body: "run".to_string(),
            agent: step_agent.map(str::to_string),
            ..SopStep::default()
        }],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: false,
        admission_policy: Default::default(),
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    };
    let mut engine = crate::sop::SopEngine::new(SopConfig::default());
    if let Some(capability) = capability {
        engine = engine.with_execution_capability(capability);
    }
    engine.set_sops_for_test(vec![sop]);
    let event = SopEvent {
        source: SopTriggerSource::Manual,
        topic: None,
        payload: None,
        timestamp: "2026-07-16T00:00:00Z".to_string(),
    };
    let action = engine
        .start_run_for("cross-agent", event, None, owner)
        .expect("run starts");
    let run_id = match &action {
        SopRunAction::ExecuteStep { run_id, step, .. } => {
            assert_eq!(
                step.agent.as_deref(),
                step_agent,
                "the step must resolve to a cross-agent delegation"
            );
            run_id.clone()
        }
        other => panic!("expected ExecuteStep, got {other:?}"),
    };
    (Arc::new(std::sync::Mutex::new(engine)), run_id, action)
}

#[allow(clippy::too_many_arguments)]
async fn drive_step(
    engine: Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    action: crate::sop::types::SopRunAction,
    parent_provider: &dyn ModelProvider,
    parent_tools: &crate::tools::scoped::ScopedToolRegistry,
    observer: &dyn crate::observability::Observer,
    history: &mut Vec<ChatMessage>,
    new_messages_out: Option<&mut Vec<ChatMessage>>,
    agent_alias: Option<&str>,
    sop_reassembly: Option<SopStepReassembly<'_>>,
    exec_cache: &mut std::collections::HashMap<String, OwnedAgentExecution>,
) {
    use crate::sop::executor::QueuedSopAction;

    let queued = QueuedSopAction {
        engine: Arc::clone(&engine),
        audit: None,
        action,
    };
    let mut history_has_trim_breadcrumb = false;
    drive_live_sop_actions(
        vec![Box::new(queued)],
        history,
        &mut history_has_trim_breadcrumb,
        parent_provider,
        "mock",
        "mock-model",
        "mock-model",
        None,
        parent_tools,
        observer,
        true,
        false,
        None,
        // security: no policy on the test path
        None,
        &zeroclaw_config::schema::MultimodalConfig::default(),
        None,
        5,
        None,
        &[],
        &[],
        None,
        None,
        &zeroclaw_config::schema::PacingConfig::default(),
        false,
        false,
        30_000,
        zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 100_000,
            context_token_budget: 100_000,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
        },
        None,
        &LoopKnobs::default(),
        "cli",
        None,
        &zeroclaw_api::ingress::Transport::Internal,
        None,
        None,
        None,
        None,
        None,
        None,
        new_messages_out,
        None,
        agent_alias,
        None,
        sop_reassembly,
        None,
        exec_cache,
    )
    .await
    .expect("drive returns Ok");
}

fn step1_result(
    engine: &Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    run_id: &str,
) -> crate::sop::types::SopStepResult {
    let guard = engine.lock().expect("engine lock");
    guard
        .get_run(run_id)
        .expect("run present after drive")
        .step_results
        .iter()
        .find(|r| r.step_number == 1)
        .expect("step 1 result recorded")
        .clone()
}

// A distinct step agent must retain its own system prompt even while the
// parent turn has an attachment-bearing protocol pair in task-local scope.
#[tokio::test]
async fn cross_agent_step_never_inherits_attachment_protocol_prompts() {
    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    let config = zeroclaw_config::schema::Config::default();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut exec_cache = std::collections::HashMap::new();
    exec_cache.insert(
        "stepper".into(),
        seeded_owned(
            requests.clone(),
            Vec::new(),
            std::collections::HashSet::new(),
            Vec::new(),
            Some(0.42),
        ),
    );
    let parent =
        "PARENT_SYSTEM_MARKER\n\n## Session Prompts\n- id: \"task\"; content: \"SOP_CANARY\"\n";
    let mut history = vec![
        ChatMessage::system(parent),
        ChatMessage::user(PARENT_MARKER),
    ];
    let mut new_out = Vec::new();
    let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    scope_tool_protocol_prompts(
        Arc::new(ToolProtocolPrompts::with_required_prompts_for_test(
            parent.into(),
            parent.into(),
        )),
        drive_step(
            engine.clone(),
            action,
            &CaptureProvider {
                requests: Arc::default(),
            },
            &tools,
            &crate::observability::NoopObserver {},
            &mut history,
            Some(&mut new_out),
            Some("outer"),
            Some(SopStepReassembly {
                config: &config,
                capabilities: None,
                live_config: None,
                memory_owner: None,
            }),
            &mut exec_cache,
        ),
    )
    .await;
    let captured = requests.lock().unwrap();
    assert!(!captured.is_empty());
    for (messages, _, _) in captured.iter() {
        assert!(
            messages.iter().all(|m| !m.content.contains("SOP_CANARY")
                && !m.content.contains("PARENT_SYSTEM_MARKER"))
        );
        assert_eq!(messages.first().map(|m| m.role.as_str()), Some("system"));
        assert_eq!(messages.last().map(|m| m.role.as_str()), Some("user"));
    }
    assert_eq!(history[0].content, parent);
    assert_eq!(
        history
            .last()
            .map(|m| (m.role.as_str(), m.content.as_str())),
        Some(("assistant", "child-done"))
    );
    assert_eq!(
        new_out.last().map(|m| m.content.as_str()),
        Some("child-done")
    );
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Completed
    );
}

// A same-agent SOP step is still the current primary transcript, rather
// than a new recipient; its existing replay and prompt-tool exclusion stay.
#[tokio::test]
async fn same_agent_step_keeps_attachment_turn_transcript() {
    let (engine, run_id, action) = start_single_cross_agent_step("outer");
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = CaptureProvider {
        requests: requests.clone(),
    };
    let parent = "PARENT_SYSTEM_MARKER\n\n## Session Prompts\n- id: \"task\"; content: \"SAME_AGENT_CANARY\"\n";
    let mut history = vec![ChatMessage::system(parent)];
    let mut new_out = Vec::new();
    let mut cache = std::collections::HashMap::new();
    let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    scope_tool_protocol_prompts(
        Arc::new(ToolProtocolPrompts::with_required_prompts_for_test(
            parent.into(),
            parent.into(),
        )),
        drive_step(
            engine.clone(),
            action,
            &provider,
            &tools,
            &crate::observability::NoopObserver {},
            &mut history,
            Some(&mut new_out),
            Some("outer"),
            None,
            &mut cache,
        ),
    )
    .await;
    let captured = requests.lock().unwrap();
    assert!(!captured.is_empty());
    for (messages, offered_tools, _) in captured.iter() {
        assert_eq!(messages[0].content, parent);
        assert!(
            offered_tools
                .iter()
                .all(|name| !name.starts_with("session_prompt_"))
        );
    }
    assert!(cache.is_empty());
    assert_eq!(history[0].content, parent);
    assert_eq!(
        history.last().map(|m| m.content.as_str()),
        Some("child-done")
    );
    assert_eq!(
        new_out.last().map(|m| m.content.as_str()),
        Some("child-done")
    );
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Completed
    );
}

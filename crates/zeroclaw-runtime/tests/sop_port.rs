//! Keep this test in its own process. Registration is intentionally one-shot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use zeroclaw_api::attribution::{Attributable, Role, ToolKind};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{
    BrowserConfig, Config, HttpRequestConfig, RiskProfileConfig, WebFetchConfig,
};
use zeroclaw_memory::Memory;
use zeroclaw_runtime::live_config_authority::AgentExecutionCapability;
use zeroclaw_runtime::platform::NativeRuntime;
use zeroclaw_runtime::ports::sop::{
    BoxedLiveSopAction, LiveSopDirective, LiveStepOutcome, NoopSopRuntimePort, SopAuditHandle,
    SopEngineHandle, SopRuntimePort, SopToolBuildRequest, drain_live_actions, drain_step_calls,
    enqueue_live_action_boxed, new_live_action_queue, new_step_call_sink, record_step_tool_call,
    register_sop_port, scope_live_action_queue, scope_step_call_sink, sop_port,
    step_capture_active,
};
use zeroclaw_runtime::tools::all_tools_with_runtime;

struct SentinelSopTool;

impl Attributable for SentinelSopTool {
    fn role(&self) -> Role {
        Role::Tool(ToolKind::SopList)
    }

    fn alias(&self) -> &str {
        "sop_list"
    }
}

#[async_trait]
impl Tool for SentinelSopTool {
    fn name(&self) -> &str {
        "sop_list"
    }

    fn description(&self) -> &str {
        "sentinel SOP tool registered by RecordingSopPort"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
        Ok(ToolResult {
            success: true,
            output: ToolOutput::text("sentinel-sop-ok"),
            error: None,
        })
    }
}

struct RecordingSopPort {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SopRuntimePort for RecordingSopPort {
    fn build_sop_engine(
        &self,
        _config: &Config,
        _memory: Arc<dyn Memory>,
        _execution_capability: Option<AgentExecutionCapability>,
    ) -> Option<(SopEngineHandle, SopAuditHandle)> {
        self.calls.lock().unwrap().push("build_sop_engine".into());
        Some((
            SopEngineHandle::new(Arc::new("custom-engine".to_string())),
            SopAuditHandle::new(Arc::new("custom-audit".to_string())),
        ))
    }

    fn register_sop_tools(
        &self,
        request: SopToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    ) {
        let tag = request
            .sop_engine
            .downcast_arc::<String>()
            .map(|s| (*s).clone())
            .unwrap_or_default();
        self.calls
            .lock()
            .unwrap()
            .push(format!("register_sop_tools:{}:{tag}", request.agent_alias));
        if should_register("sop_list") {
            push_tool(Arc::new(SentinelSopTool));
        }
    }

    fn poll_live_action(
        &self,
        _action: BoxedLiveSopAction,
        agent_alias: Option<&str>,
        _deterministic_steps_driven: &mut usize,
    ) -> Result<LiveSopDirective> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("poll_live_action:{}", agent_alias.unwrap_or("")));
        Ok(LiveSopDirective::Done)
    }

    async fn complete_live_step(
        &self,
        _continuation: BoxedLiveSopAction,
        outcome: LiveStepOutcome,
    ) -> Result<BoxedLiveSopAction> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("complete_live_step:{}", outcome.success));
        Ok(Box::new(()))
    }
}

#[tokio::test]
async fn sop_port_registration_is_first_wins_and_routes_tool_registration() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    assert!(
        register_sop_port(Arc::new(RecordingSopPort {
            calls: Arc::clone(&calls),
        })),
        "first registration must succeed"
    );
    assert!(
        !register_sop_port(Arc::new(NoopSopRuntimePort)),
        "a second registration must not replace the first"
    );

    let tmp = tempfile::TempDir::new().expect("temp dir");
    let cfg = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let mem: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("test"));

    let (engine, audit) = sop_port()
        .build_sop_engine(&cfg, Arc::clone(&mem), None)
        .expect("custom SOP port builds handles");
    assert_eq!(
        engine
            .downcast_arc::<String>()
            .as_deref()
            .map(String::as_str),
        Some("custom-engine")
    );
    assert_eq!(
        audit
            .downcast_arc::<String>()
            .as_deref()
            .map(String::as_str),
        Some("custom-audit")
    );

    let security = Arc::new(SecurityPolicy {
        workspace_dir: tmp.path().to_path_buf(),
        ..SecurityPolicy::default()
    });
    let built = all_tools_with_runtime(
        Arc::new(cfg.clone()),
        &security,
        &RiskProfileConfig::default(),
        "alpha",
        Arc::new(NativeRuntime::new()),
        Arc::clone(&mem),
        None,
        None,
        &BrowserConfig::default(),
        &HttpRequestConfig::default(),
        &WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
        Some(engine),
        Some(audit),
        None,
    )
    .expect("tool registry builds through custom SOP port");

    let sop_list = built
        .tools
        .iter()
        .find(|t| t.name() == "sop_list")
        .expect("sentinel sop_list tool must be registered");
    assert_eq!(
        sop_list.description(),
        "sentinel SOP tool registered by RecordingSopPort"
    );

    let queue = new_live_action_queue();
    let sink = new_step_call_sink();
    scope_live_action_queue(
        Arc::clone(&queue),
        scope_step_call_sink(Arc::clone(&sink), async {
            assert!(step_capture_active());
            record_step_tool_call(
                "sop_list",
                &serde_json::json!({}),
                true,
                "sentinel-sop-ok".into(),
                None,
                None,
                5,
            );
            enqueue_live_action_boxed(Box::new("queued-action"));
        }),
    )
    .await;
    assert_eq!(drain_step_calls(&sink).len(), 1);
    let actions = drain_live_actions(&queue);
    assert_eq!(actions.len(), 1);
    let mut driven = 0;
    let directive = sop_port()
        .poll_live_action(
            actions.into_iter().next().unwrap(),
            Some("alpha"),
            &mut driven,
        )
        .expect("poll succeeds");
    assert!(matches!(directive, LiveSopDirective::Done));

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "build_sop_engine",
            "register_sop_tools:alpha:custom-engine",
            "poll_live_action:alpha",
        ]
    );
}

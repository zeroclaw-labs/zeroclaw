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
use zeroclaw_runtime::composition::CapabilitySlot;
use zeroclaw_runtime::platform::NativeRuntime;
use zeroclaw_runtime::ports::cron::{
    CronRuntimePort, CronToolBuildRequest, NoopCronRuntimePort, register_cron_port,
};
use zeroclaw_runtime::tools::all_tools_with_runtime;

struct SentinelCronTool(&'static str);

impl Attributable for SentinelCronTool {
    fn role(&self) -> Role {
        Role::Tool(ToolKind::Plugin)
    }

    fn alias(&self) -> &str {
        self.0
    }
}

#[async_trait]
impl Tool for SentinelCronTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &str {
        "sentinel cron tool registered by RecordingCronPort"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
        Ok(ToolResult {
            success: true,
            output: ToolOutput::text("sentinel-cron-ok"),
            error: None,
        })
    }
}

struct RecordingCronPort {
    calls: Arc<Mutex<Vec<String>>>,
}

impl CronRuntimePort for RecordingCronPort {
    fn register_cron_tools(
        &self,
        request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
        _push_capability_slot: &mut dyn FnMut(CapabilitySlot),
    ) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("register_cron_tools:{}", request.agent_alias));
        if should_register("cron_list") {
            push_tool(Arc::new(SentinelCronTool("cron_list")));
        }
    }

    fn register_schedule_tool(
        &self,
        request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    ) {
        self.calls.lock().unwrap().push(format!(
            "register_schedule_tool:{}:{}",
            request.agent_alias, request.has_shell_access
        ));
        if request.has_shell_access && should_register("schedule") {
            push_tool(Arc::new(SentinelCronTool("schedule")));
        }
    }
}

#[test]
fn cron_port_registration_is_first_wins_and_routes_tool_registration() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    assert!(
        register_cron_port(Arc::new(RecordingCronPort {
            calls: Arc::clone(&calls),
        })),
        "first registration must succeed"
    );
    assert!(
        !register_cron_port(Arc::new(NoopCronRuntimePort)),
        "a second registration must not replace the first"
    );

    let tmp = tempfile::TempDir::new().expect("temp dir");
    let cfg = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let mem: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("test"));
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
        mem,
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
        None,
        None,
        None,
    )
    .expect("tool registry builds through custom cron port");

    let cron_list = built
        .tools
        .iter()
        .find(|t| t.name() == "cron_list")
        .expect("sentinel cron_list tool must be registered");
    assert_eq!(
        cron_list.description(),
        "sentinel cron tool registered by RecordingCronPort"
    );
    assert!(
        built.tools.iter().any(|t| t.name() == "schedule"),
        "sentinel schedule tool must be registered when shell access is available"
    );
    assert!(
        !built.tools.iter().any(|t| t.name() == "cron_add"),
        "unregistered cron tools must stay absent when custom port omits them"
    );

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "register_cron_tools:alpha",
            "register_schedule_tool:alpha:true",
        ]
    );
}

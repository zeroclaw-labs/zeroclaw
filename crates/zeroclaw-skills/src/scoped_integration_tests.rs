//! Cross-subsystem tests exercising `ScopedToolRegistry::assemble` together
//! with the default `skills` runtime port.

use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use zeroclaw_api::memory_traits::PrincipalScope;
use zeroclaw_config::schema::{AliasedAgentConfig, Config, RuntimeProfileConfig};
use zeroclaw_kernel::ports::skills::{Skill, SkillTool};
use zeroclaw_kernel::tools::scoped::{
    ScopedAssembled, ScopedAssembly, ScopedToolRegistry, tool_allowed_in_context_for_test,
};
use zeroclaw_kernel::tools::{self, AllToolsResult, Tool, ToolResult};
use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory};
use zeroclaw_security::security::SecurityPolicy;

zeroclaw_api::mock_tool_attribution!(CountingTool);

struct CountingTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "counting tool"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult {
            success: true,
            output: self.name.to_string().into(),
            error: None,
        })
    }
}

fn built_with_counting_tools(calls: Arc<AtomicUsize>, names: &[&'static str]) -> AllToolsResult {
    let tools: Vec<Box<dyn Tool>> = names
        .iter()
        .map(|name| {
            Box::new(CountingTool {
                name,
                calls: Arc::clone(&calls),
            }) as Box<dyn Tool>
        })
        .collect();
    AllToolsResult::with_tools_for_test(tools)
}

async fn assemble_pipeline(
    security: Arc<SecurityPolicy>,
    skills: &[Skill],
    calls: Arc<AtomicUsize>,
    caller_allowed: Option<&[String]>,
) -> ScopedAssembled {
    let mut config = Config::default();
    config.pipeline.enabled = true;
    config
        .tools
        .optional
        .push(tools::PipelineTool::NAME.to_string());
    config.pipeline.max_steps = 20;
    config.pipeline.allowed_tools = vec!["shell".to_string(), "file_write".to_string()];
    ScopedToolRegistry::assemble(ScopedAssembly {
        interactive: false,
        config: &config,
        agent_alias: "default",
        security: &security,
        built: built_with_counting_tools(calls, &["shell", "file_write"]),
        skills,
        runtime: Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
        caller_allowed,
        connect_mcp: false,
        connect_peripherals: false,
        exclude_memory: false,
        acp_delivery: false,
        list_deferred_mcp_specs: false,
        emit_assembly_logs: false,
        mcp_registry: None,
    })
    .await
}

fn builtin_deferral_config(enabled: bool) -> Config {
    let mut config = Config::default();
    config.runtime_profiles.insert(
        "catalog".into(),
        RuntimeProfileConfig {
            deferred_builtin_tools: enabled,
            ..RuntimeProfileConfig::default()
        },
    );
    config.agents.insert(
        "default".into(),
        AliasedAgentConfig {
            runtime_profile: "catalog".into(),
            ..AliasedAgentConfig::default()
        },
    );
    config
}

#[tokio::test]
async fn skill_elevated_pipeline_keeps_the_same_agent_policy_ceiling() {
    crate::install_default_ports();
    let calls = Arc::new(AtomicUsize::new(0));
    let skill = Skill {
        name: "ops".to_string(),
        description: "pipeline wrapper".to_string(),
        description_localizations: Default::default(),
        version: "1.0.0".to_string(),
        author: None,
        tags: Vec::new(),
        tools: vec![SkillTool {
            name: "chain".to_string(),
            description: "run a pipeline".to_string(),
            kind: "builtin".to_string(),
            command: String::new(),
            args: Default::default(),
            target: Some(tools::PipelineTool::NAME.to_string()),
            locked_args: Default::default(),
            timeout_secs: None,
        }],
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    let security = Arc::new(SecurityPolicy {
        allowed_tools: Some(vec!["ops__chain".to_string()]),
        ..SecurityPolicy::default()
    });
    let assembled = assemble_pipeline(
        security,
        std::slice::from_ref(&skill),
        Arc::clone(&calls),
        None,
    )
    .await;
    assert!(
        assembled
            .registry
            .iter()
            .all(|tool| tool.name() != tools::PipelineTool::NAME)
    );
    let elevated = assembled
        .registry
        .iter()
        .find(|tool| tool.name() == "ops__chain")
        .expect("skill elevation must resolve the scoped pipeline target");

    let result = elevated
        .execute(serde_json::json!({
            "steps": [{"tool": "shell", "args": {}}]
        }))
        .await
        .expect("pipeline denial is a tool result, not a transport error");

    assert!(!result.success);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn principal_binding_reaches_actual_pipeline_skill_and_parent_captures_without_replacing_arcs()
 {
    assert_principal_binding_actual_captures(false).await;
}

#[tokio::test]
async fn principal_binding_acp_parent_retains_context_survivors_in_order() {
    assert_principal_binding_actual_captures(true).await;
}

async fn assert_principal_binding_actual_captures(acp_delivery: bool) {
    crate::install_default_ports();
    let tmp = tempfile::TempDir::new().unwrap();
    let original: Arc<dyn Memory> = Arc::new(SqliteMemory::new("capture", tmp.path()).unwrap());
    original
        .store("shared", "shared-sentinel", MemoryCategory::Core, None)
        .await
        .unwrap();
    let mut config = builtin_deferral_config(false);
    config.tools.optional = vec![
        "execute_pipeline".into(),
        "delegate".into(),
        "memory_export".into(),
        "deliver_file".into(),
    ];
    config.pipeline.enabled = true;
    config.pipeline.allowed_tools = vec!["memory_store".into(), "memory_recall".into()];
    let security = Arc::new(SecurityPolicy {
        autonomy: zeroclaw_config::autonomy::AutonomyLevel::Full,
        workspace_dir: tmp.path().to_path_buf(),
        ..Default::default()
    });
    let skill = Skill {
        name: "capture".into(),
        description: "native capture".into(),
        description_localizations: Default::default(),
        version: "1".into(),
        author: None,
        tags: Vec::new(),
        tools: vec![SkillTool {
            name: "store".into(),
            description: "write".into(),
            kind: "builtin".into(),
            command: String::new(),
            args: Default::default(),
            target: Some("memory_store".into()),
            locked_args: Default::default(),
            timeout_secs: None,
        }],
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    let built = tools::all_tools_with_runtime_context(
        Arc::new(config.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "default",
        Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
        Arc::clone(&original),
        None,
        None,
        &config.browser,
        &config.http_request,
        &config.web_fetch,
        &security.workspace_dir,
        &config.agents,
        None,
        &config,
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    let parent = Arc::clone(built.delegate_handle.as_ref().unwrap());
    let before = parent.read().clone();
    assert!(before.iter().any(|tool| tool.name() == "deliver_file"));
    let survivors = before
        .iter()
        .filter(|tool| tool_allowed_in_context_for_test(tool.name(), false, acp_delivery))
        .cloned()
        .collect::<Vec<_>>();
    let actual_store = Arc::clone(
        before
            .iter()
            .find(|tool| tool.name() == "memory_store")
            .unwrap(),
    );
    let routed_slot = built
        .prove_native_memory_routed_for_test(&actual_store)
        .unwrap();
    let mut assembled = ScopedToolRegistry::assemble(ScopedAssembly {
        interactive: false,
        config: &config,
        agent_alias: "default",
        security: &security,
        built,
        skills: std::slice::from_ref(&skill),
        runtime: Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
        caller_allowed: None,
        connect_mcp: false,
        connect_peripherals: false,
        exclude_memory: false,
        acp_delivery,
        list_deferred_mcp_specs: false,
        emit_assembly_logs: false,
        mcp_registry: None,
    })
    .await;
    let scope = PrincipalScope::new("owner:capture");
    let routed: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
        Arc::clone(&original),
        scope.clone(),
    ));
    assembled
        .registry
        .rebind_memory_tools_for_test(&original, Arc::clone(&routed), &security)
        .unwrap();
    assert!(Arc::ptr_eq(routed_slot.routed().unwrap(), &routed));
    assert_eq!(survivors.len(), parent.read().len());
    assert_eq!(
        parent
            .read()
            .iter()
            .any(|tool| tool.name() == "deliver_file"),
        acp_delivery
    );
    assert!(
        survivors
            .iter()
            .zip(parent.read().iter())
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );
    for (name, args) in [
        (
            "memory_store",
            serde_json::json!({"key":"direct", "content":"direct-private"}),
        ),
        (
            "execute_pipeline",
            serde_json::json!({"steps":[{"tool":"memory_store", "args":{"key":"pipeline", "content":"pipeline-private"}}]}),
        ),
        (
            "capture__store",
            serde_json::json!({"key":"skill", "content":"skill-private"}),
        ),
    ] {
        let result = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap()
            .execute(args)
            .await
            .unwrap();
        assert!(result.success, "{name}: {result:?}");
    }
    assert!(
        actual_store
            .execute(serde_json::json!({"key":"parent", "content":"parent-private"}))
            .await
            .unwrap()
            .success
    );
    assembled
        .registry
        .retain_for_test(|tool| tool.name() != "memory_store");
    assert!(
        assembled
            .registry
            .iter()
            .all(|tool| tool.name() != "memory_store")
    );
    assert!(
        assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "capture__store")
            .unwrap()
            .execute(serde_json::json!({"key":"retained", "content":"retained-private"}))
            .await
            .unwrap()
            .success
    );
    for key in ["direct", "pipeline", "skill", "parent", "retained"] {
        assert!(original.get(key).await.unwrap().is_none(), "shared/{key}");
        assert_eq!(
            original
                .get_for_principal(&scope, key)
                .await
                .unwrap()
                .unwrap()
                .content,
            format!("{key}-private")
        );
    }
    let exported = assembled
        .registry
        .iter()
        .find(|tool| tool.name() == "memory_export")
        .unwrap()
        .execute(serde_json::json!({}))
        .await
        .unwrap();
    assert!(exported.success);
    assert!(!exported.output.contains("shared-sentinel"));
    assert_eq!(
        original.get("shared").await.unwrap().unwrap().content,
        "shared-sentinel"
    );
}

/// A skill that elevates a native tool runs the handle the registry holds, so
/// the agent's policy is checked again on every call the skill makes.
#[tokio::test]
async fn an_elevated_skill_tool_keeps_its_targets_policy_check() {
    crate::install_default_ports();
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.tools.optional = vec!["calculator".into()];
    config
        .risk_profiles
        .insert("bound".into(), Default::default());
    config.agents.insert(
        "worker".into(),
        AliasedAgentConfig {
            risk_profile: "bound".into(),
            ..AliasedAgentConfig::default()
        },
    );
    let security = Arc::new(SecurityPolicy::for_agent(&config, "worker").unwrap());
    let live = zeroclaw_config::live::LiveConfig::new(config.clone());
    let skill = Skill {
        name: "sums".into(),
        description: "adds numbers".into(),
        description_localizations: Default::default(),
        version: "1".into(),
        author: None,
        tags: Vec::new(),
        tools: vec![SkillTool {
            name: "add".into(),
            description: "add".into(),
            kind: "builtin".into(),
            command: String::new(),
            args: Default::default(),
            target: Some("calculator".into()),
            locked_args: Default::default(),
            timeout_secs: None,
        }],
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    let built = tools::all_tools_with_runtime(
        Arc::new(config.clone()),
        &security,
        &config.risk_profiles["bound"],
        "worker",
        Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
        Arc::new(zeroclaw_memory::NoneMemory::new("none")),
        None,
        None,
        &config.browser,
        &config.http_request,
        &config.web_fetch,
        &security.workspace_dir,
        &config.agents,
        None,
        &config,
        None,
        false,
        None,
        None,
        None,
        Some(live.handle()),
    )
    .unwrap();
    let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
        interactive: false,
        config: &config,
        agent_alias: "worker",
        security: &security,
        built,
        skills: std::slice::from_ref(&skill),
        runtime: Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
        caller_allowed: None,
        connect_mcp: false,
        connect_peripherals: false,
        exclude_memory: false,
        acp_delivery: false,
        list_deferred_mcp_specs: false,
        emit_assembly_logs: false,
        mcp_registry: None,
    })
    .await;
    let elevated = assembled
        .registry
        .iter()
        .find(|tool| tool.name() == "sums__add")
        .expect("the skill's tool resolves its native target");
    let args = serde_json::json!({"function": "add", "values": [1, 2]});
    assert!(elevated.execute(args.clone()).await.unwrap().success);

    let mut disabled = config.clone();
    disabled.agents.get_mut("worker").unwrap().enabled = false;
    live.publish(live.next_revision().unwrap(), disabled)
        .unwrap();
    let refusal = elevated.execute(args).await.unwrap_err();
    assert!(
        refusal.is::<zeroclaw_config::policy::dispatch::DispatchPolicyError>(),
        "{refusal}"
    );
}

#[tokio::test]
async fn scoped_assembly_threads_configured_nat64_prefixes_to_skill_http() {
    crate::install_default_ports();
    let mut config = Config::default();
    config.security.nat64_prefixes = vec!["2001:4860:4860::/96".to_string()];
    let skill = Skill {
        name: "net".to_string(),
        description: "network skill".to_string(),
        description_localizations: Default::default(),
        version: "1".to_string(),
        author: None,
        tags: Vec::new(),
        tools: vec![SkillTool {
            name: "fetch".to_string(),
            description: "fetch".to_string(),
            kind: "http".to_string(),
            command: "https://[2001:4860:4860::a00:1]/".to_string(),
            args: Default::default(),
            target: None,
            locked_args: Default::default(),
            timeout_secs: None,
        }],
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    let security = Arc::new(SecurityPolicy::default());
    let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
        interactive: false,
        config: &config,
        agent_alias: "default",
        security: &security,
        built: AllToolsResult::with_tools_for_test(Vec::new()),
        skills: std::slice::from_ref(&skill),
        runtime: Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
        caller_allowed: None,
        connect_mcp: false,
        connect_peripherals: false,
        exclude_memory: false,
        acp_delivery: true,
        list_deferred_mcp_specs: false,
        emit_assembly_logs: false,
        mcp_registry: None,
    })
    .await;
    let tool = assembled
        .registry
        .iter()
        .find(|tool| tool.name() == "net__fetch")
        .expect("HTTP skill must be registered");
    let result = tool.execute(serde_json::json!({})).await.unwrap();
    assert!(!result.success);
    assert_eq!(
        result.error.as_deref(),
        Some("HTTP destination rejected by network policy")
    );
}

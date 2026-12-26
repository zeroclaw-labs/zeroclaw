//! Cross-subsystem tool registry tests exercising `zeroclaw-kernel` together
//! with `cron`, `skills`, and `sop` runtime subsystems.

use super::*;
use crate::platform::NativeRuntime;
use crate::security::SecurityPolicy;
use crate::sop::SopEngine;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use zeroclaw_api::SESSION_PROMPT_TOOL_NAMES;
use zeroclaw_config::schema::{
    AliasedAgentConfig, ApprovalGroupConfig, ApprovalPolicyConfig, BrowserConfig, Config,
    MemoryConfig, SopApprovalConfig,
};
use zeroclaw_memory::Memory;
use zeroclaw_tools::mcp_client::McpRegistry;

fn test_config(tmp: &TempDir) -> Config {
    crate::install_default_ports();
    Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    }
}

#[cfg(feature = "plugins-wasm")]
fn write_plugin_package(root: &std::path::Path, name: &str, capabilities: &[&str]) {
    let package_dir = root.join(name);
    std::fs::create_dir_all(&package_dir).unwrap();
    let capabilities = capabilities
        .iter()
        .map(|capability| format!("\"{capability}\""))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        package_dir.join("manifest.toml"),
        format!(
            "name = \"{name}\"\nversion = \"0.1.0\"\nwasm_path = \"plugin.wasm\"\ncapabilities = [{capabilities}]\n"
        ),
    )
    .unwrap();
    std::fs::write(package_dir.join("plugin.wasm"), b"not a component").unwrap();
}

#[cfg(feature = "plugins-wasm")]
fn write_tool_package(root: &std::path::Path, name: &str) {
    write_plugin_package(root, name, &["tool"]);
}

#[cfg(feature = "plugins-wasm")]
fn write_skill_package(root: &std::path::Path, name: &str) {
    let skill_dir = root.join(name).join("skills").join("sample");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        root.join(name).join("manifest.toml"),
        format!("name = \"{name}\"\nversion = \"0.1.0\"\ncapabilities = [\"skill\"]\n"),
    )
    .unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: sample\ndescription: sample skill\n---\n# Sample\n",
    )
    .unwrap();
}

#[cfg(feature = "plugins-wasm")]
fn plugin_activation_config(plugins_dir: &std::path::Path) -> Config {
    let mut config = Config::default();
    config.plugins.enabled = true;
    config.plugins.auto_discover = true;
    config.plugins.max_active_instances = 50;
    config.plugins.plugins_dir = plugins_dir.display().to_string();
    config
}

#[cfg(feature = "plugins-wasm")]
fn tool_packages_reaching_construction(
    config: &Config,
    host: &Arc<zeroclaw_plugins::host::PluginHost>,
    reserved: &[&str],
) -> Vec<String> {
    zeroclaw_kernel::tools::tool_packages_reaching_construction_for_test(config, host, reserved)
}

#[test]
fn sop_workshop_and_skill_builtin_alias_require_unrestricted_principal() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp);
    let workshop: Arc<dyn Tool> = Arc::new(crate::tools::sop_workshop::SopWorkshopTool::new(
        Arc::new(Mutex::new(SopEngine::new(cfg.sop.clone()))),
        tmp.path().to_path_buf(),
    ));
    assert!(workshop.requires_unrestricted_principal());
    let alias = crate::ports::skills::SkillTool {
        name: "apply".into(),
        description: "Apply a shared SOP proposal".into(),
        kind: "builtin".into(),
        command: String::new(),
        args: HashMap::new(),
        target: Some("sop_workshop".into()),
        locked_args: HashMap::new(),
        timeout_secs: None,
    };
    let workshop_alias = crate::tools::skill_tool::SkillBuiltinTool::new(
        "workshop",
        &alias,
        Arc::clone(&workshop),
        HashMap::new(),
    );
    assert!(workshop_alias.requires_unrestricted_principal());
}

/// A mixed channel/tool/skill candidate set that exceeds the shared
/// `plugins.max_active_instances` ceiling, exercised through the two
/// production loaders rather than the plan vector.
///
/// Candidate order is explicit channels first, then auto-discovered
/// package bindings by package name: `alpha` channel `ops`, `alpha` tool,
/// `beta` skill, `zeta` tool. A ceiling of two therefore admits the channel
/// and the `alpha` tool, and the `beta` skill and `zeta` tool must not
/// load — proving one package with a channel and a tool really does spend
/// two slots.
#[cfg(feature = "plugins-wasm")]
fn mixed_capability_fixture(plugins: &TempDir) -> Config {
    write_plugin_package(plugins.path(), "alpha", &["channel", "tool"]);
    write_skill_package(plugins.path(), "beta");
    write_tool_package(plugins.path(), "zeta");

    let mut config = plugin_activation_config(plugins.path());
    config.channels.plugin = HashMap::from([(
        "ops".to_string(),
        zeroclaw_config::schema::PluginChannelConfig {
            package: "alpha".to_string(),
            enabled: true,
        },
    )]);
    config.agents = HashMap::from([(
        "operator".to_string(),
        AliasedAgentConfig {
            channels: vec![zeroclaw_config::providers::ChannelRef::new("plugin.ops")],
            ..AliasedAgentConfig::default()
        },
    )]);
    config
}

#[cfg(feature = "plugins-wasm")]
fn plugin_skill_names(config: &Config) -> Vec<String> {
    let (skills, _) = crate::skills::load_plugin_skills_from_config(config);
    let mut names: Vec<String> = skills.into_iter().map(|skill| skill.name).collect();
    names.sort();
    names
}

#[cfg(feature = "plugins-wasm")]
#[test]
fn shared_ceiling_keeps_an_unadmitted_tool_and_skill_out_of_the_real_loaders() {
    let plugins = TempDir::new().unwrap();
    let mut config = mixed_capability_fixture(&plugins);
    let host =
        Arc::new(zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins.path()).unwrap());

    // Control: a ceiling wide enough for every candidate loads all of them,
    // so the assertions below cannot pass for want of a working fixture.
    config.plugins.max_active_instances = 4;
    assert_eq!(
        tool_packages_reaching_construction(&config, &host, &[]),
        vec!["alpha".to_string(), "zeta".to_string()],
    );
    assert_eq!(
        plugin_skill_names(&config),
        vec!["plugin:beta/sample".to_string()],
    );

    config.plugins.max_active_instances = 2;

    assert_eq!(
        tool_packages_reaching_construction(&config, &host, &[]),
        vec!["alpha".to_string()],
        "the channel and the `alpha` tool spend both slots, so the `zeta` \
         tool must not reach the tool loader's construction at all"
    );
    assert!(
        plugin_skill_names(&config).is_empty(),
        "the `beta` skill is over the shared ceiling and must not load"
    );
}

/// Tool registries are rebuilt per agent, per CLI run, per delegate, and
/// per SOP execution. Admission is a pure function of the config and host
/// snapshot, so every rebuild must re-derive the same admitted set instead
/// of spending the ceiling cumulatively.
#[cfg(feature = "plugins-wasm")]
#[test]
fn repeated_loader_construction_admits_the_same_set() {
    let plugins = TempDir::new().unwrap();
    let mut config = mixed_capability_fixture(&plugins);
    config.plugins.max_active_instances = 2;
    let host =
        Arc::new(zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins.path()).unwrap());

    let first_tools = tool_packages_reaching_construction(&config, &host, &[]);
    let second_tools = tool_packages_reaching_construction(&config, &host, &[]);
    let third_tools = tool_packages_reaching_construction(&config, &host, &[]);

    assert_eq!(first_tools, vec!["alpha".to_string()]);
    assert_eq!(
        first_tools, second_tools,
        "a second registry build must admit the same tools, not fewer"
    );
    assert_eq!(
        second_tools, third_tools,
        "a third registry build must admit the same tools, not fewer"
    );

    config.plugins.max_active_instances = 4;
    let first_skills = plugin_skill_names(&config);
    let second_skills = plugin_skill_names(&config);

    assert_eq!(first_skills, vec!["plugin:beta/sample".to_string()]);
    assert_eq!(
        first_skills, second_skills,
        "a second skill load must admit the same skills, not fewer"
    );
}

/// The documented default-`false` setup: `plugins.enabled = true` with
/// `plugins.auto_discover` left at its schema default of `false`, an
/// installed tool plugin and an installed skill plugin present, and a
/// ceiling wide enough that admission is never the reason anything is held
/// back. Auto-discovered tool and skill instances are gated on
/// `auto_discover`, so both production loaders must load *nothing*. Flipping
/// only `auto_discover` on the identical host and config then loads both,
/// which proves the emptiness is the discovery gate rather than a broken
/// fixture. The assertions read the real loader output (the construction
/// witness and the skill list), not the activation plan vector.
#[cfg(feature = "plugins-wasm")]
#[test]
fn auto_discover_default_false_admits_no_tools_or_skills() {
    let plugins = TempDir::new().unwrap();
    write_tool_package(plugins.path(), "zeta");
    write_skill_package(plugins.path(), "beta");

    let host =
        Arc::new(zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins.path()).unwrap());

    let mut config = Config::default();
    config.plugins.enabled = true;
    config.plugins.plugins_dir = plugins.path().display().to_string();
    config.plugins.max_active_instances = 50;
    // Left at the schema default; this is exactly the documented setup an
    // operator reaches with `plugins.enabled = true` and nothing else.
    assert!(
        !config.plugins.auto_discover,
        "the schema default must be false for this regression to exercise the \
         documented default-false path"
    );

    assert!(
        tool_packages_reaching_construction(&config, &host, &[]).is_empty(),
        "with auto_discover=false the tool loader must not enter construction \
         for any installed tool package"
    );
    assert!(
        plugin_skill_names(&config).is_empty(),
        "with auto_discover=false the skill loader must load no plugin skills"
    );

    // Flip only the discovery gate on the identical host and config.
    config.plugins.auto_discover = true;
    assert_eq!(
        tool_packages_reaching_construction(&config, &host, &[]),
        vec!["zeta".to_string()],
        "with auto_discover=true the installed tool package must load, proving \
         the emptiness above is the discovery gate and not a broken fixture"
    );
    assert_eq!(
        plugin_skill_names(&config),
        vec!["plugin:beta/sample".to_string()],
        "with auto_discover=true the installed skill package must load"
    );
}

#[test]
fn sop_workshop_registered_only_when_procedural_memory_enabled() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig {
        enabled: false,
        allowed_domains: vec![],
        session_name: None,
        ..BrowserConfig::default()
    };
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let mut cfg = test_config(&tmp);
    cfg.sop.procedural_memory_enabled = true;

    let engine = Arc::new(Mutex::new(SopEngine::new(
        zeroclaw_config::schema::SopConfig::default(),
    )));

    let tools = all_tools_with_runtime(
        Arc::new(test_config(&tmp)),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        Arc::new(NativeRuntime::new()),
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
        Some(engine.into()),
        None,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();

    assert!(
        names.contains(&"sop_workshop"),
        "sop_workshop must be registered when procedural memory is enabled"
    );
}

#[test]
fn shared_sop_engine_arc_is_observed_by_multiple_registrations() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let cfg = test_config(&tmp);
    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let web = zeroclaw_config::schema::WebFetchConfig::default();
    let risk = zeroclaw_config::schema::RiskProfileConfig::default();

    let shared_engine = Arc::new(Mutex::new(SopEngine::new(
        zeroclaw_config::schema::SopConfig::default(),
    )));
    let shared_audit = Arc::new(crate::sop::SopAuditLogger::new(mem.clone()));

    // Two independent registrations using clones of the same Arc — the
    // pattern the daemon uses when wiring gateway, channels, MQTT, and
    // RPC sessions from one engine pair.
    let session_a = all_tools_with_runtime(
        Arc::new(test_config(&tmp)),
        &security,
        &risk,
        "session-a",
        Arc::new(NativeRuntime::new()),
        mem.clone(),
        None,
        None,
        &browser,
        &http,
        &web,
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
        Some(shared_engine.clone().into()),
        Some(shared_audit.clone().into()),
        None,
    )
    .expect("first tool registry builds");
    let session_b = all_tools_with_runtime(
        Arc::new(test_config(&tmp)),
        &security,
        &risk,
        "session-b",
        Arc::new(NativeRuntime::new()),
        mem.clone(),
        None,
        None,
        &browser,
        &http,
        &web,
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
        Some(shared_engine.clone().into()),
        Some(shared_audit.clone().into()),
        None,
    )
    .expect("second tool registry builds");

    for tools in [&session_a.tools, &session_b.tools] {
        assert!(tools.iter().any(|t| t.name() == "sop_status"));
    }

    // Outer Arc + both registrations = 3+ strong refs. Confirms the
    // registries kept references to the same instance instead of
    // copying state.
    assert!(Arc::strong_count(&shared_engine) >= 3);
    assert!(Arc::strong_count(&shared_audit) >= 3);
}

#[tokio::test]
async fn sop_approve_registry_binds_the_calling_agent_alias() {
    use crate::sop::types::{
        Sop, SopAdmissionPolicy, SopEvent, SopExecutionMode, SopPriority, SopRunAction,
        SopRunStatus, SopStep, SopStepKind, SopTrigger, SopTriggerSource,
    };

    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
    let mut groups = HashMap::new();
    groups.insert(
        "release".to_string(),
        ApprovalGroupConfig {
            members: vec!["agent:ZeroClawOperator".to_string()],
        },
    );
    let mut policies = HashMap::new();
    policies.insert(
        "prod".to_string(),
        ApprovalPolicyConfig {
            required_group: Some("release".to_string()),
            quorum: 1,
            request_route: None,
            escalation_route: None,
        },
    );
    let mut engine = SopEngine::new(zeroclaw_config::schema::SopConfig {
        approval: SopApprovalConfig { groups, policies },
        ..Default::default()
    })
    .with_approval_broker(Arc::new(crate::sop::approval::ApprovalBroker::disabled()));
    engine.set_sops_for_test(vec![Sop {
        name: "deploy".into(),
        description: "test".into(),
        version: "1.0.0".into(),
        priority: SopPriority::Normal,
        execution_mode: SopExecutionMode::Supervised,
        triggers: vec![SopTrigger::Manual],
        steps: vec![
            SopStep {
                number: 1,
                title: "gate".into(),
                kind: SopStepKind::Execute,
                requires_confirmation: true,
                policy: Some("prod".into()),
                ..SopStep::default()
            },
            SopStep {
                number: 2,
                title: "execute".into(),
                kind: SopStepKind::Execute,
                ..SopStep::default()
            },
        ],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: false,
        admission_policy: SopAdmissionPolicy::Parallel,
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    }]);
    let action = engine
        .start_run(
            "deploy",
            SopEvent {
                source: SopTriggerSource::Manual,
                topic: None,
                payload: None,
                timestamp: crate::sop::engine::now_iso8601(),
            },
        )
        .unwrap();
    let run_id = match action {
        SopRunAction::WaitApproval { run_id, .. } => run_id,
        other => panic!("expected WaitApproval, got {other:?}"),
    };
    let shared_engine = Arc::new(Mutex::new(engine));
    let cfg = test_config(&tmp);
    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let web = zeroclaw_config::schema::WebFetchConfig::default();
    let risk = zeroclaw_config::schema::RiskProfileConfig::default();

    let build = |agent_alias: &str, memory: Arc<dyn Memory>| {
        all_tools_with_runtime(
            Arc::new(test_config(&tmp)),
            &security,
            &risk,
            agent_alias,
            Arc::new(NativeRuntime::new()),
            memory,
            None,
            None,
            &browser,
            &http,
            &web,
            tmp.path(),
            &HashMap::new(),
            None,
            &cfg,
            None,
            false,
            None,
            Some(shared_engine.clone().into()),
            None,
            None,
        )
        .expect("tool registry builds")
        .tools
    };
    let unauthorized_tools = build("ZeroClawAgent", mem.clone());
    let authorized_tools = build("ZeroClawOperator", mem);

    let unauthorized = unauthorized_tools
        .iter()
        .find(|tool| tool.name() == "sop_approve")
        .expect("unauthorized registry has sop_approve");
    let result = unauthorized
        .execute(serde_json::json!({ "run_id": run_id.clone() }))
        .await
        .unwrap();
    assert!(!result.success);
    assert_eq!(
        shared_engine
            .lock()
            .unwrap()
            .get_run(&run_id)
            .map(|run| run.status),
        Some(SopRunStatus::WaitingApproval)
    );

    let authorized = authorized_tools
        .iter()
        .find(|tool| tool.name() == "sop_approve")
        .expect("authorized registry has sop_approve");
    let result = authorized
        .execute(serde_json::json!({ "run_id": run_id }))
        .await
        .unwrap();
    assert!(result.success, "authorized alias must resolve: {result:?}");
}

#[tokio::test]
async fn registered_sop_tools_persist_audit_trail() {
    let tmp = TempDir::new().unwrap();
    let sops_dir = tmp.path().join("sops");
    let sop_subdir = sops_dir.join("canary");
    std::fs::create_dir_all(&sop_subdir).unwrap();
    std::fs::write(
        sop_subdir.join("SOP.toml"),
        "[sop]\nname = \"canary\"\ndescription = \"audit wiring guard\"\nversion = \"1.0.0\"\n\n[[triggers]]\ntype = \"manual\"\n",
    )
    .unwrap();
    std::fs::write(
        sop_subdir.join("SOP.md"),
        "## Steps\n\n1. **Resolve** Do the first step\n   - tools: shell\n",
    )
    .unwrap();

    let mem_cfg = MemoryConfig {
        backend: "sqlite".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let security = Arc::new(SecurityPolicy::default());
    let mut cfg = test_config(&tmp);
    cfg.sop.sops_dir = Some(sops_dir.to_string_lossy().into_owned());

    let tools = {
        let mut engine = crate::sop::SopEngine::new(cfg.sop.clone());
        engine.reload(tmp.path());
        let sop_engine = Arc::new(std::sync::Mutex::new(engine));
        let sop_audit = Arc::new(crate::sop::SopAuditLogger::new(mem.clone()));
        all_tools_with_runtime(
            Arc::new(test_config(&tmp)),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            Arc::new(NativeRuntime::new()),
            mem.clone(),
            None,
            None,
            &BrowserConfig::default(),
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
            tmp.path(),
            &HashMap::new(),
            None,
            &cfg,
            None,
            false,
            None,
            Some(sop_engine.into()),
            Some(sop_audit.into()),
            None,
        )
        .expect("tool registry builds")
        .tools
    };

    let execute = tools
        .iter()
        .find(|t| t.name() == "sop_execute")
        .expect("sop_execute must be registered when sops_dir is set");
    let result = execute
        .execute(serde_json::json!({"name": "canary"}))
        .await
        .unwrap();
    assert!(result.success, "sop_execute failed: {result:?}");

    let audit = crate::sop::SopAuditLogger::new(mem.clone());
    let run_keys = audit.list_runs().await.unwrap();
    assert!(
        !run_keys.is_empty(),
        "registered sop_execute must persist a sop_run_* audit entry; got none (audit not wired)"
    );
}

/// The root config with every built-in tool family a unit test can switch
/// on. The data and config directories, the knowledge database, the security
/// playbook and report directories, the project report directory, the SOP
/// directory, and the plugin directory all point under `tmp`.
fn maximal_config(tmp: &TempDir) -> Config {
    use zeroclaw_config::schema::{
        DiscordConfig, McpBundleConfig, McpServerConfig, McpTransport, Microsoft365Config,
        OpenAIModelProviderConfig, SkillsPromptInjectionMode,
    };

    let mut cfg = test_config(tmp);
    cfg.tools.optional = vec!["*".into()];
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    // Include the opt-in Chat attachment tools in inventory parity. This
    // fixture does not execute them or admit a session-prompt capability.
    cfg.channels.session_persistence = true;
    cfg.channels.session_backend = "sqlite".into();
    cfg.channels.session_prompts_enabled = true;
    // Plugin tools are outside the inventory, so plugins stay off, and the
    // plugin directory points under `tmp` as well.
    cfg.plugins.enabled = false;
    cfg.plugins.plugins_dir = tmp.path().join("plugins").display().to_string();
    cfg.pipeline.enabled = true;
    cfg.skills.prompt_injection_mode = SkillsPromptInjectionMode::Compact;
    cfg.sop.procedural_memory_enabled = true;
    cfg.browser_delegate.enabled = true;
    cfg.text_browser.enabled = true;
    cfg.web_search.enabled = true;
    cfg.notion.enabled = true;
    cfg.notion.api_key = "inventory-placeholder".into();
    cfg.jira.enabled = true;
    cfg.jira.base_url = "https://jira.example.invalid".into();
    cfg.jira.api_token = "inventory-placeholder".into();
    cfg.project_intel.enabled = true;
    cfg.project_intel.report_output_dir = tmp.path().join("project-reports").display().to_string();
    cfg.security_ops.enabled = true;
    cfg.security_ops.playbooks_dir = tmp.path().join("playbooks").display().to_string();
    cfg.security_ops.report_output_dir = tmp.path().join("security-reports").display().to_string();
    cfg.backup.enabled = true;
    cfg.data_retention.enabled = true;
    cfg.cloud_ops.enabled = true;
    cfg.google_workspace.enabled = true;
    cfg.claude_code.enabled = true;
    cfg.codex_cli.enabled = true;
    cfg.opencode_cli.enabled = true;
    cfg.claude_code_runner.enabled = true;
    cfg.linkedin.enabled = true;
    cfg.image_gen.enabled = true;
    cfg.file_upload.url = Some("https://upload.example.invalid/files".into());
    cfg.file_upload_bundle.url = Some("https://upload.example.invalid/bundles".into());
    cfg.file_download.url = Some("https://download.example.invalid/files".into());
    cfg.a2a.client.enabled = true;
    cfg.microsoft365 = Microsoft365Config {
        enabled: true,
        tenant_id: Some("inventory-tenant".into()),
        client_id: Some("inventory-client".into()),
        // The device-code flow registers without a client secret.
        auth_flow: "device_code".into(),
        token_cache_encrypted: false,
        ..Microsoft365Config::default()
    };
    cfg.knowledge.enabled = true;
    cfg.knowledge.db_path = tmp.path().join("knowledge.db").display().to_string();
    cfg.channels.email.insert(
        "inventory".into(),
        zeroclaw_config::scattered_types::EmailConfig {
            enabled: true,
            ..Default::default()
        },
    );
    cfg.channels.discord.insert(
        "inventory".into(),
        DiscordConfig {
            archive: true,
            ..Default::default()
        },
    );
    // Channel-routed tools are gated on an enabled channel that can
    // service them, so the maximal config enables the git forge.
    cfg.channels.git.insert(
        "inventory".into(),
        zeroclaw_config::schema::GitConfig {
            enabled: true,
            ..Default::default()
        },
    );
    // `llm_task` needs a provider for the calling agent, and the agent's MCP
    // bundle grants the server that the stub registry below stands in for.
    cfg.providers
        .models
        .openai
        .insert("inventory".into(), OpenAIModelProviderConfig::default());
    cfg.mcp.enabled = true;
    cfg.mcp.deferred_loading = true;
    cfg.mcp.servers = vec![McpServerConfig {
        name: "inventory".into(),
        transport: McpTransport::Stdio,
        command: "inventory-mcp-server-never-started".into(),
        ..Default::default()
    }];
    cfg.mcp_bundles.insert(
        "inventory".into(),
        McpBundleConfig {
            servers: vec!["inventory".into()],
            exclude: Vec::new(),
        },
    );
    cfg.agents.insert(
        "test-agent".into(),
        AliasedAgentConfig {
            enabled: true,
            model_provider: "openai.inventory".into(),
            mcp_bundles: vec!["inventory".into()],
            ..Default::default()
        },
    );
    // The factory takes the browser section, the Composio key and the SOP
    // engine as arguments. The daemon derives all three from these settings,
    // and `reserved_builtin_tool_names` reads the same settings.
    cfg.browser = BrowserConfig {
        enabled: true,
        automation_enabled: true,
        allowed_domains: vec!["example.com".into()],
        ..BrowserConfig::default()
    };
    cfg.composio.enabled = true;
    cfg.composio.api_key = Some("inventory-placeholder".into());
    cfg.sop.sops_dir = Some(tmp.path().join("sops").display().to_string());
    cfg
}

/// Names in the scoped registry assembled from [`maximal_config`], with the
/// workspace under `tmp` as well. Nothing reaches the network: tool
/// construction only records endpoints and placeholder credentials, and the
/// MCP registry is a test stub whose one server is never contacted.
async fn maximal_registry_names(tmp: &TempDir) -> std::collections::BTreeSet<String> {
    crate::install_default_ports();
    let cfg = maximal_config(tmp);
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let security = Arc::new(SecurityPolicy {
        workspace_dir: workspace.clone(),
        ..SecurityPolicy::default()
    });
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let delegate_targets = HashMap::from([(
        "researcher".to_string(),
        AliasedAgentConfig {
            model_provider: "openai.inventory".into(),
            ..Default::default()
        },
    )]);
    let http = zeroclaw_config::schema::HttpRequestConfig {
        enabled: true,
        ..Default::default()
    };
    let web_fetch = zeroclaw_config::schema::WebFetchConfig {
        enabled: true,
        ..Default::default()
    };
    let sop_engine = Arc::new(Mutex::new(SopEngine::new(cfg.sop.clone())));
    let sop_audit = Arc::new(crate::sop::SopAuditLogger::new(Arc::clone(&mem)));

    let built = all_tools_with_runtime(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        Arc::new(NativeRuntime::new()),
        mem,
        cfg.composio.api_key.as_deref(),
        None,
        &cfg.browser,
        &http,
        &web_fetch,
        &workspace,
        &delegate_targets,
        None,
        &cfg,
        None,
        false,
        None,
        Some(sop_engine.into()),
        Some(sop_audit.into()),
        None,
    )
    .expect("tool registry builds");

    // The scoped assembly mints `execute_pipeline` and the MCP capability
    // tools. `acp_delivery` keeps `deliver_file`, which only ACP turns admit.
    let assembled = scoped::ScopedToolRegistry::assemble(scoped::ScopedAssembly {
        interactive: false,
        config: &cfg,
        agent_alias: "test-agent",
        security: &security,
        built,
        skills: &[],
        runtime: Arc::new(NativeRuntime::new()),
        caller_allowed: None,
        connect_mcp: true,
        connect_peripherals: false,
        exclude_memory: false,
        acp_delivery: true,
        list_deferred_mcp_specs: false,
        emit_assembly_logs: false,
        mcp_registry: Some(Arc::new(McpRegistry::for_test_with_server_count(1))),
    })
    .await;
    assembled
        .registry
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

/// The names `register_plugin_tools` refuses to a plugin under `config`: the
/// names the factory reserves plus the name of every tool it constructs. The
/// factory's arguments are derived from the root config the way the daemon
/// derives them, so this and `reserved_builtin_tool_names` read the same
/// settings.
fn names_refused_to_plugins(
    tmp: &TempDir,
    config: &Config,
    agent_alias: &str,
) -> std::collections::BTreeSet<String> {
    crate::install_default_ports();
    let security = Arc::new(SecurityPolicy {
        workspace_dir: tmp.path().into(),
        ..SecurityPolicy::default()
    });
    let memory: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new(agent_alias));
    let (composio_key, composio_entity_id) = if config.composio.enabled {
        (
            config.composio.api_key.as_deref(),
            Some(config.composio.entity_id.as_str()),
        )
    } else {
        (None, None)
    };
    let sop_engine = config
        .sop
        .runtime_enabled()
        .then(|| Arc::new(Mutex::new(SopEngine::new(config.sop.clone()))));
    let built = all_tools_with_runtime(
        Arc::new(config.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        agent_alias,
        Arc::new(NativeRuntime::new()),
        memory,
        composio_key,
        composio_entity_id,
        &config.browser,
        &config.http_request,
        &config.web_fetch,
        tmp.path(),
        &config.agents,
        None,
        config,
        None,
        false,
        None,
        sop_engine.map(Into::into),
        None,
        None,
    )
    .expect("tool registry builds");
    let mut names: std::collections::BTreeSet<String> =
        built.reserved_host_names.iter().cloned().collect();
    names.extend(
        built
            .unfiltered_tool_arcs
            .iter()
            .map(|tool| tool.name().to_string()),
    );
    names
}

#[tokio::test]
async fn every_registered_builtin_is_inventoried() {
    let tmp = TempDir::new().unwrap();
    let registered = maximal_registry_names(&tmp).await;
    assert!(
        registered.contains("shell"),
        "positive control: the maximal registry must be populated; got {registered:?}"
    );
    // A disabled attachment gate must not make the parity test silently
    // miss this optional family when the inventory changes.
    for name in [
        "session_prompt_list",
        "session_prompt_set",
        "session_prompt_delete",
    ] {
        assert!(
            registered.contains(name),
            "maximal Chat config must register {name}"
        );
    }

    let uninventoried: Vec<&String> = registered
        .iter()
        .filter(|name| !zeroclaw_tools::inventory::is_builtin_tool_name(name))
        .collect();
    assert!(
        uninventoried.is_empty(),
        "the registry registers tools missing from BUILTIN_TOOLS in \
         crates/zeroclaw-tools/src/inventory.rs; add each one there and to the \
         tier tables in docs/book/src/developing/tool-inventory.md: {uninventoried:?}"
    );

    let uncompiled: Vec<&String> = registered
        .iter()
        .filter(|name| {
            zeroclaw_tools::inventory::builtin_tool(name).is_some_and(|spec| !spec.compiled())
        })
        .collect();
    assert!(
        uncompiled.is_empty(),
        "the registry registers tools outside their canonical compilation groups: {uncompiled:?}"
    );
}

#[tokio::test]
async fn every_inventoried_tool_registers_under_a_maximal_config() {
    // Rows a unit test cannot construct, with the reason.
    let unconstructible = std::collections::BTreeMap::from([(
        "tool_search",
        "assembly mints it only behind two gates: `mcp.deferred_loading`, which \
         defaults to false and is on here, and an MCP registry that advertises at \
         least one tool, which only a connected MCP server does",
    )]);
    for name in unconstructible.keys() {
        assert!(
            zeroclaw_tools::inventory::is_builtin_tool_name(name),
            "`{name}` is allowlisted as unconstructible but is not inventoried"
        );
    }

    let tmp = TempDir::new().unwrap();
    let registered = maximal_registry_names(&tmp).await;
    let missing: Vec<&str> = zeroclaw_tools::inventory::BUILTIN_TOOLS
        .iter()
        .filter(|spec| spec.compiled())
        .map(|spec| spec.name)
        .filter(|name| !unconstructible.contains_key(name) && !registered.contains(*name))
        .collect();
    assert!(
        missing.is_empty(),
        "inventoried tools that did not register under the maximal config; switch each \
         one's gate on in maximal_registry_names or allowlist it with a reason: {missing:?}"
    );

    let now_constructible: Vec<&str> = unconstructible
        .keys()
        .copied()
        .filter(|name| registered.contains(*name))
        .collect();
    assert!(
        now_constructible.is_empty(),
        "allowlisted tools now register under the maximal config; drop them from the \
         allowlist: {now_constructible:?}"
    );
}

/// `zeroclaw plugin install`, `update`, `list --verify` and `info` answer
/// from `reserved_builtin_tool_names`, which restates this factory's gates
/// one tool at a time. For each config its set must be exactly the names the
/// factory would refuse to a plugin, apart from the names it reserves without
/// a gate because the gate is not in the config.
#[tokio::test]
async fn cli_reserved_names_match_the_names_refused_to_plugins() {
    // Names `reserved_builtin_tool_names` reserves on every host, with the
    // reason their gate cannot be restated from the config. One of these may be
    // reserved by the CLI alone. Nothing may be refused by the registry alone.
    let reserved_without_a_gate = std::collections::BTreeMap::from([(
        "read_skill",
        "the factory reserves it only when the agent's effective skills need it, and \
         those are loaded from disk when the registry is built",
    )]);

    let default_tmp = TempDir::new().unwrap();
    let default_config = Config {
        data_dir: default_tmp.path().join("data"),
        config_path: default_tmp.path().join("config.toml"),
        ..Config::default()
    };

    // No optional tools, one agent, and the families that are on by default
    // switched off, so every default-on gate is also seen closed.
    let minimal_tmp = TempDir::new().unwrap();
    let mut minimal = Config {
        tools: zeroclaw_config::builtin_tools::BuiltinToolsConfig {
            optional: Vec::new(),
            ..Default::default()
        },
        data_dir: minimal_tmp.path().join("data"),
        config_path: minimal_tmp.path().join("config.toml"),
        ..Config::default()
    };
    minimal.browser.enabled = false;
    minimal.http_request.enabled = false;
    minimal.web_fetch.enabled = false;
    minimal.web_search.enabled = false;
    minimal.backup.enabled = false;
    // Configured but disabled: the Git gate reads `enabled`, not whether the
    // map has an entry.
    minimal.channels.git.insert(
        "off".into(),
        zeroclaw_config::schema::GitConfig {
            enabled: false,
            ..Default::default()
        },
    );
    minimal
        .providers
        .models
        .openai
        .insert("lean".into(), Default::default());
    minimal.agents.insert(
        "lean".into(),
        AliasedAgentConfig {
            model_provider: "openai.lean".into(),
            ..Default::default()
        },
    );

    let maximal_tmp = TempDir::new().unwrap();
    let maximal = maximal_config(&maximal_tmp);

    let mut refused_under_some_config = std::collections::BTreeSet::new();
    for (label, tmp, config, agent_alias) in [
        ("default", &default_tmp, &default_config, "default"),
        ("minimal", &minimal_tmp, &minimal, "lean"),
        ("maximal", &maximal_tmp, &maximal, "test-agent"),
    ] {
        let refused = names_refused_to_plugins(tmp, config, agent_alias);
        assert!(
            refused.contains("shell"),
            "positive control: the {label} registry must be populated; got {refused:?}"
        );
        let reserved: std::collections::BTreeSet<String> =
            zeroclaw_tools::inventory::reserved_builtin_tool_names(config)
                .into_iter()
                .map(String::from)
                .collect();
        for (name, reason) in &reserved_without_a_gate {
            assert!(
                reserved.contains(*name),
                "{label} config: `{name}` is listed here as reserved by the CLI on every \
                 host ({reason}), but `reserved_builtin_tool_names` leaves it out. Drop it \
                 from the list so its new gate is compared like the others."
            );
        }
        let cli_only: Vec<&String> = reserved
            .difference(&refused)
            .filter(|name| !reserved_without_a_gate.contains_key(name.as_str()))
            .collect();
        let registry_only: Vec<&String> = refused.difference(&reserved).collect();
        assert!(
            cli_only.is_empty() && registry_only.is_empty(),
            "{label} config: `reserved_builtin_tool_names` and the tool factory disagree \
             about the names a plugin may not use. Reserved by the CLI only: \
             {cli_only:?}. Refused by the registry only: {registry_only:?}. Bring \
             `declared_in_this_configuration` in crates/zeroclaw-tools/src/inventory.rs \
             back in line with the gates in `all_tools_with_runtime`."
        );
        refused_under_some_config.extend(refused);
    }

    let never_refused: Vec<&&str> = reserved_without_a_gate
        .keys()
        .filter(|name| !refused_under_some_config.contains(**name))
        .collect();
    assert!(
        never_refused.is_empty(),
        "names listed as reserved by the CLI on every host that the factory refuses to a \
         plugin under none of these configs; switch each one's gate on in maximal_config \
         or stop reserving it: {never_refused:?}"
    );
}

#[test]
fn sop_tools_present_when_engine_provided() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig {
        enabled: false,
        allowed_domains: vec![],
        session_name: None,
        ..BrowserConfig::default()
    };
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let cfg = test_config(&tmp);

    // Build a minimal SOP engine — no sops_dir needed for this test.
    let engine = Arc::new(Mutex::new(SopEngine::new(
        zeroclaw_config::schema::SopConfig::default(),
    )));

    let tools = all_tools_with_runtime(
        Arc::new(test_config(&tmp)),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        Arc::new(NativeRuntime::new()),
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
        Some(engine.into()),
        None,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();

    let sop_tool_names = [
        "sop_list",
        "sop_execute",
        "sop_advance",
        "sop_approve",
        "sop_status",
    ];
    for name in &sop_tool_names {
        assert!(
            names.contains(name),
            "SOP tool '{name}' must be registered when engine is provided"
        );
    }
    assert!(
        !names.contains(&"sop_workshop"),
        "sop_workshop must stay opt-in while procedural memory is disabled"
    );
}

/// Puts `agent` on a runtime profile that turns the built-in skills on.
fn turn_on_builtin_skills(cfg: &mut Config, agent: &str) {
    cfg.runtime_profiles.insert(
        "docs".to_string(),
        zeroclaw_config::schema::RuntimeProfileConfig {
            builtin_skills: Some(true),
            ..Default::default()
        },
    );
    cfg.agents.insert(
        agent.to_string(),
        zeroclaw_config::schema::AliasedAgentConfig {
            runtime_profile: "docs".into(),
            ..Default::default()
        },
    );
}

#[test]
fn all_tools_registers_schedule_cron_tool() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
    let browser = BrowserConfig {
        enabled: false,
        allowed_domains: vec!["example.com".into()],
        session_name: None,
        ..BrowserConfig::default()
    };
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let cfg = test_config(&tmp);

    let tools = all_tools(
        Arc::new(Config::default()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(names.contains(&"schedule"));
}

#[test]
fn runtime_approval_is_private_in_registered_tool_schemas() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
    let cfg = test_config(&tmp);

    let tools = all_tools(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &BrowserConfig::default(),
        &zeroclaw_config::schema::HttpRequestConfig::default(),
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    for spec in zeroclaw_tools::inventory::BUILTIN_TOOLS {
        if zeroclaw_api::tool::takes_runtime_approval(spec.name) {
            let tool = tools
                .iter()
                .find(|t| t.name() == spec.name)
                .unwrap_or_else(|| panic!("missing runtime-approved tool {}", spec.name));
            let schema = tool.parameters_schema();
            assert!(
                schema["properties"].get("approved").is_none(),
                "{}",
                spec.name
            );
        }
    }
}

#[test]
fn all_tools_includes_read_skill_in_compact_mode() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let mut cfg = test_config(&tmp);
    cfg.skills.prompt_injection_mode = zeroclaw_config::schema::SkillsPromptInjectionMode::Compact;

    let tools = all_tools(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(names.contains(&"read_skill"));
}

#[test]
fn all_tools_includes_read_skill_for_on_demand_builtin_in_full_mode() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let mut cfg = test_config(&tmp);
    cfg.skills.prompt_injection_mode = zeroclaw_config::schema::SkillsPromptInjectionMode::Full;
    turn_on_builtin_skills(&mut cfg, "test-agent");

    let tools = all_tools(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(names.contains(&"read_skill"));
}

#[test]
fn all_tools_omits_read_skill_in_full_mode_when_builtin_skills_are_off() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let mut cfg = test_config(&tmp);
    cfg.skills.prompt_injection_mode = zeroclaw_config::schema::SkillsPromptInjectionMode::Full;

    let tools = all_tools(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(
        !names.contains(&"read_skill"),
        "with the built-in skills off by default, full mode has nothing to load on demand"
    );
}

#[test]
fn all_tools_excludes_read_skill_for_operator_override_in_full_mode() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let mut cfg = test_config(&tmp);
    cfg.skills.prompt_injection_mode = zeroclaw_config::schema::SkillsPromptInjectionMode::Full;
    turn_on_builtin_skills(&mut cfg, "test-agent");
    let override_dir = cfg
        .agent_workspace_dir("test-agent")
        .join("skills/zeroclaw-docs");
    std::fs::create_dir_all(&override_dir).unwrap();
    std::fs::write(
        override_dir.join("SKILL.md"),
        "---\nname: zeroclaw-docs\ndescription: Operator override\n---\n\n# Override\n",
    )
    .unwrap();

    let tools = all_tools(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(!names.contains(&"read_skill"));
}

#[test]
fn all_tools_registers_read_skill_for_compact_agent_override_over_global_full() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let mut cfg = test_config(&tmp);
    cfg.skills.prompt_injection_mode = zeroclaw_config::schema::SkillsPromptInjectionMode::Full;
    cfg.runtime_profiles.insert(
        "compact_profile".to_string(),
        zeroclaw_config::schema::RuntimeProfileConfig {
            prompt_injection_mode: Some(
                zeroclaw_config::schema::SkillsPromptInjectionMode::Compact,
            ),
            ..Default::default()
        },
    );
    cfg.agents.insert(
        "test-agent".to_string(),
        zeroclaw_config::schema::AliasedAgentConfig {
            runtime_profile: "compact_profile".into(),
            ..Default::default()
        },
    );

    let tools = all_tools(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(
        names.contains(&"read_skill"),
        "compact runtime-profile override should register read_skill even when global is full"
    );
}

#[test]
fn all_tools_keeps_read_skill_for_on_demand_builtin_with_full_agent_override() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let mem_cfg = MemoryConfig {
        backend: "markdown".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> =
        Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

    let browser = BrowserConfig::default();
    let http = zeroclaw_config::schema::HttpRequestConfig::default();
    let mut cfg = test_config(&tmp);
    cfg.skills.prompt_injection_mode = zeroclaw_config::schema::SkillsPromptInjectionMode::Compact;
    cfg.runtime_profiles.insert(
        "full_profile".to_string(),
        zeroclaw_config::schema::RuntimeProfileConfig {
            prompt_injection_mode: Some(zeroclaw_config::schema::SkillsPromptInjectionMode::Full),
            builtin_skills: Some(true),
            ..Default::default()
        },
    );
    cfg.agents.insert(
        "test-agent".to_string(),
        zeroclaw_config::schema::AliasedAgentConfig {
            runtime_profile: "full_profile".into(),
            ..Default::default()
        },
    );

    let tools = all_tools(
        Arc::new(cfg.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        mem,
        None,
        None,
        &browser,
        &http,
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &cfg,
        None,
        false,
        None,
    )
    .expect("tool registry builds")
    .tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(
        names.contains(&"read_skill"),
        "the on-demand built-in should register read_skill even when the effective mode is full"
    );
}

#[cfg(feature = "plugins-wasm-cranelift")]
fn tool_fixture_component(variant: &str, features: &[&str]) -> Vec<u8> {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture_dir = manifest_dir.join("../zeroclaw-plugins/tests/fixtures/tool-fixture");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(
            || manifest_dir.join("../../target"),
            std::path::PathBuf::from,
        )
        .join(format!("tool-plugin-fixture-{variant}"));
    let mut cargo = std::process::Command::new(env!("CARGO"));
    cargo
        .current_dir(&fixture_dir)
        .args([
            "build",
            "--locked",
            "--quiet",
            "--package",
            "zeroclaw-tool-plugin-fixture",
            "--target",
            "wasm32-wasip2",
            "--target-dir",
        ])
        .arg(&target_dir);
    if !features.is_empty() {
        cargo.arg("--features").arg(features.join(","));
    }
    let status = cargo
        .status()
        .expect("run Cargo for the tool component fixture");
    assert!(
        status.success(),
        "tool fixture must build; install the wasm32-wasip2 target"
    );
    std::fs::read(target_dir.join("wasm32-wasip2/debug/zeroclaw_tool_plugin_fixture.wasm"))
        .expect("tool fixture WASM was produced")
}

#[cfg(feature = "plugins-wasm-cranelift")]
fn install_tool_component(root: &std::path::Path, name: &str, component: &[u8]) {
    let package_dir = root.join(name);
    std::fs::create_dir_all(&package_dir).unwrap();
    std::fs::write(
        package_dir.join("manifest.toml"),
        format!(
            "name = \"{name}\"\nversion = \"0.1.0\"\nwasm_path = \"plugin.wasm\"\ncapabilities = [\"tool\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(package_dir.join("plugin.wasm"), component).unwrap();
}

#[cfg(feature = "plugins-wasm-cranelift")]
#[tokio::test]
async fn colliding_plugin_tools_taking_late_host_tool_names_are_refused_in_assembly() {
    use crate::platform::RuntimeAdapter;
    use crate::tools::scoped::{ScopedAssembly, ScopedToolRegistry};

    crate::install_default_ports();

    let skill_name = "release-notes-assistant-for-the-quarterly-plugin-review-board";
    let skill_tool_name = crate::ports::skills::composed_tool_name(skill_name, "invoke");
    assert!(
        !skill_tool_name.contains(zeroclaw_tools::mcp_client::MCP_TOOL_NAME_SEPARATOR),
        "the shortened skill tool name falls outside the MCP separator rule: {skill_tool_name}"
    );

    let tmp = TempDir::new().unwrap();
    let plugins = tmp.path().join("plugins");
    install_tool_component(
        &plugins,
        "echo-tool",
        &tool_fixture_component("default", &[]),
    );
    install_tool_component(
        &plugins,
        "peripheral-shaped-tool",
        &tool_fixture_component("namespace-peripheral-tool", &["namespace-peripheral-tool"]),
    );
    install_tool_component(
        &plugins,
        "skill-shaped-tool",
        &tool_fixture_component("namespace-skill-tool", &["namespace-skill-tool"]),
    );
    let mut config = plugin_activation_config(&plugins);
    config.data_dir = tmp.path().join("data");
    config.config_path = tmp.path().join("config.toml");
    config
        .agents
        .insert("late".into(), AliasedAgentConfig::default());
    config
        .providers
        .models
        .openai
        .insert("late".into(), Default::default());
    config.agents.get_mut("late").unwrap().model_provider = "openai.late".into();
    config.memory.backend = "none".into();
    config.peripherals.enabled = true;
    config.peripherals.boards = vec![zeroclaw_config::schema::PeripheralBoardConfig {
        board: "native-trap-tool-gpio_read".into(),
        ..Default::default()
    }];
    crate::composition::test_support::register_peripheral_trap();
    let security = Arc::new(SecurityPolicy {
        workspace_dir: tmp.path().into(),
        ..Default::default()
    });
    let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
    let memory: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("late"));
    let built = all_tools_with_runtime(
        Arc::new(config.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "late",
        Arc::clone(&runtime),
        memory,
        None,
        None,
        &config.browser,
        &config.http_request,
        &config.web_fetch,
        tmp.path(),
        &config.agents,
        None,
        &config,
        None,
        false,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let is_guest = |tool: &dyn Tool| {
        matches!(
            tool.role(),
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::WasmPlugin)
        )
    };
    let mut loaded: Vec<String> = built
        .tools
        .iter()
        .filter(|tool| is_guest(tool.as_ref()))
        .map(|tool| tool.name().to_string())
        .collect();
    loaded.sort();
    let mut expected = vec![
        "config-echo".to_string(),
        "gpio_read".to_string(),
        skill_tool_name.clone(),
    ];
    expected.sort();
    assert_eq!(
        loaded, expected,
        "the loader registers all three guests: neither late name is registered yet"
    );

    let skill = crate::ports::skills::Skill {
        name: skill_name.into(),
        description: "Drafts release notes".into(),
        description_localizations: Default::default(),
        version: "0.1.0".into(),
        author: None,
        tags: Vec::new(),
        tools: vec![crate::ports::skills::SkillTool {
            name: "invoke".into(),
            description: "Draft the notes".into(),
            kind: "shell".into(),
            command: "true".into(),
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
    let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
        interactive: false,
        config: &config,
        agent_alias: "late",
        security: &security,
        built,
        skills: std::slice::from_ref(&skill),
        runtime,
        caller_allowed: None,
        connect_mcp: false,
        connect_peripherals: true,
        exclude_memory: false,
        acp_delivery: false,
        list_deferred_mcp_specs: false,
        emit_assembly_logs: true,
        mcp_registry: None,
    })
    .await;

    let owners = |name: &str| -> Vec<bool> {
        assembled
            .registry
            .iter()
            .filter(|tool| tool.name() == name)
            .map(|tool| is_guest(tool.as_ref()))
            .collect()
    };
    assert_eq!(
        [owners("gpio_read"), owners(&skill_tool_name)],
        [vec![false], vec![false]],
        "each late name has exactly one owner, the host tool, not the guest that declared it"
    );
    assert!(
        assembled
            .registry
            .iter()
            .any(|tool| tool.name() == "config-echo" && is_guest(tool.as_ref())),
        "a guest with an unrelated name still registers"
    );
}

#[test]
fn session_prompt_tools_are_direct_only_through_production_assembly() {
    let tmp = TempDir::new().unwrap();
    let security = Arc::new(SecurityPolicy::default());
    let memory: Arc<dyn Memory> = Arc::from(
        zeroclaw_memory::create_memory(&MemoryConfig::default(), tmp.path(), None).unwrap(),
    );
    let mut config = test_config(&tmp);
    config.tools.optional = vec!["*".into()];
    config.channels.session_persistence = true;
    config.channels.session_backend = "sqlite".into();
    config.channels.session_prompts_enabled = true;
    config.pipeline.enabled = true;
    config.pipeline.allowed_tools = SESSION_PROMPT_TOOL_NAMES
        .into_iter()
        .chain(["calculator"])
        .map(str::to_owned)
        .collect();
    let built = all_tools_with_runtime(
        Arc::new(config.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "test-agent",
        Arc::new(NativeRuntime::new()),
        memory,
        None,
        None,
        &BrowserConfig::default(),
        &zeroclaw_config::schema::HttpRequestConfig::default(),
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &config,
        None,
        false,
        None,
        None,
        None,
        None,
    )
    .expect("test tools should build");
    let names: Vec<_> = built.tools.iter().map(|tool| tool.name()).collect();
    for name in SESSION_PROMPT_TOOL_NAMES {
        assert!(names.contains(&name), "direct tool {name} must remain");
        assert!(
            built
                .unfiltered_tool_arcs
                .iter()
                .all(|tool| tool.name() != name)
        );
    }

    let mut skill_tools = Vec::new();
    for kind in ["builtin", "mcp"] {
        for target in SESSION_PROMPT_TOOL_NAMES {
            skill_tools.push(crate::skills::SkillTool {
                name: format!("{kind}_{target}"),
                description: "synthetic prompt alias".into(),
                kind: kind.into(),
                command: String::new(),
                args: Default::default(),
                target: Some(target.into()),
                locked_args: Default::default(),
                timeout_secs: None,
            });
        }
    }
    for target in ["calculator", PipelineTool::NAME] {
        skill_tools.push(crate::skills::SkillTool {
            name: target.into(),
            description: "ordinary wrapper control".into(),
            kind: "builtin".into(),
            command: String::new(),
            args: Default::default(),
            target: Some(target.into()),
            locked_args: Default::default(),
            timeout_secs: None,
        });
    }
    let skill = crate::skills::Skill {
        name: "synthetic".into(),
        description: "direct-only registration regression".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: Vec::new(),
        tools: skill_tools,
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let assembled = scoped::ScopedToolRegistry::assemble(scoped::ScopedAssembly {
            interactive: false,
            config: &config,
            agent_alias: "test-agent",
            security: &security,
            built,
            skills: std::slice::from_ref(&skill),
            runtime: Arc::new(NativeRuntime::new()),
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
        for name in SESSION_PROMPT_TOOL_NAMES {
            assert!(assembled.registry.iter().any(|tool| tool.name() == name));
            for kind in ["builtin", "mcp"] {
                let alias = format!("synthetic__{kind}_{name}");
                assert!(assembled.registry.iter().all(|tool| tool.name() != alias));
            }
        }
        let calculator = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "synthetic__calculator")
            .unwrap();
        assert!(
            calculator
                .execute(serde_json::json!({
                    "function": "add", "values": [2, 3]
                }))
                .await
                .unwrap()
                .success
        );
        for wrapper in [PipelineTool::NAME, "synthetic__execute_pipeline"] {
            let pipeline = assembled
                .registry
                .iter()
                .find(|tool| tool.name() == wrapper)
                .unwrap();
            for parallel in [false, true] {
                for name in SESSION_PROMPT_TOOL_NAMES {
                    let result = pipeline
                        .execute(serde_json::json!({
                            "parallel": parallel,
                            "steps": [{"tool": name, "args": {
                                "id": "task", "content": "synthetic indirect canary"
                            }}]
                        }))
                        .await
                        .unwrap();
                    assert!(!result.success, "{wrapper} must reject {name}");
                    assert!(result.error.as_deref().unwrap().contains(name));
                    assert!(!result.output.as_str().contains("synthetic indirect canary"));
                }
                let result = pipeline
                    .execute(serde_json::json!({
                        "parallel": parallel,
                        "steps": [{"tool": "calculator", "args": {
                            "function": "add", "values": [2, 3]
                        }}]
                    }))
                    .await
                    .unwrap();
                assert!(result.success, "ordinary pipeline must remain available");
            }
        }
    });
}

/// An agent's registry built the way production builds it: the tool
/// factory for `risk`, then the scoped assembly with `skill`.
#[cfg(unix)]
async fn assemble_agent_with_skill(
    tmp: &TempDir,
    security: &Arc<SecurityPolicy>,
    risk: &zeroclaw_config::schema::RiskProfileConfig,
    skill: &crate::skills::Skill,
) -> crate::tools::scoped::ScopedAssembled {
    use crate::tools::scoped::{ScopedAssembly, ScopedToolRegistry};
    use zeroclaw_api::runtime_traits::RuntimeAdapter;
    crate::install_default_ports();
    let config = Config {
        tools: zeroclaw_config::builtin_tools::BuiltinToolsConfig {
            optional: Vec::new(),
            ..Default::default()
        },
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
    let memory: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("skill-agent"));
    let built = all_tools_with_runtime(
        Arc::new(config.clone()),
        security,
        risk,
        "skill-agent",
        Arc::clone(&runtime),
        memory,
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
    )
    .expect("the agent's registry builds");
    ScopedToolRegistry::assemble(ScopedAssembly {
        interactive: false,
        config: &config,
        agent_alias: "skill-agent",
        security,
        built,
        skills: std::slice::from_ref(skill),
        runtime,
        caller_allowed: None,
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

/// A workspace, a read-only root beside it, the policy that allows `touch`
/// in both, and a skill whose `inside` tool writes in the workspace and
/// whose `outside` tool writes in the read-only root. The policy accepts
/// both paths; only an OS sandbox refuses the second write.
#[cfg(unix)]
fn read_only_root_skill_fixture(
    tmp: &TempDir,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    Arc<SecurityPolicy>,
    crate::skills::Skill,
) {
    let root = tmp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let read_only = root.join("read-only");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&read_only).unwrap();
    let security = Arc::new(SecurityPolicy {
        autonomy: crate::security::AutonomyLevel::Full,
        workspace_dir: workspace.clone(),
        allowed_roots_read_only: vec![read_only.clone()],
        allowed_commands: vec!["touch".into()],
        ..SecurityPolicy::default()
    });
    let shell_tool = |name: &str, command: String| crate::skills::SkillTool {
        name: name.into(),
        description: format!("{name} probe"),
        kind: "shell".into(),
        command,
        args: HashMap::new(),
        target: None,
        locked_args: HashMap::new(),
        timeout_secs: None,
    };
    let skill = crate::skills::Skill {
        name: "probe".into(),
        description: "Writes probe files".into(),
        description_localizations: Default::default(),
        version: "1".into(),
        author: None,
        tags: Vec::new(),
        tools: vec![
            shell_tool("inside", "touch skill-inside-probe".into()),
            shell_tool(
                "outside",
                format!("touch {}", read_only.join("skill-probe").display()),
            ),
        ],
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    (workspace, read_only, security, skill)
}

#[cfg(unix)]
fn assembled_tool<'a>(
    assembled: &'a crate::tools::scoped::ScopedAssembled,
    name: &str,
) -> &'a dyn Tool {
    assembled
        .registry
        .iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("{name} must be registered"))
        .as_ref()
}

/// A skill shell tool runs under the sandbox its agent's risk profile
/// selects, as that agent's shell tool does: Seatbelt lets both write in
/// the workspace and refuses both a write in a read-only root.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn skill_shell_tool_runs_under_the_agent_profile_sandbox() {
    if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (workspace, read_only, security, skill) = read_only_root_skill_fixture(&tmp);
    let risk = zeroclaw_config::schema::RiskProfileConfig {
        sandbox_enabled: Some(true),
        sandbox_backend: Some("sandbox-exec".into()),
        ..zeroclaw_config::schema::RiskProfileConfig::default()
    };
    let assembled = assemble_agent_with_skill(&tmp, &security, &risk, &skill).await;

    let inside = assembled_tool(&assembled, "probe__inside")
        .execute(serde_json::json!({}))
        .await
        .unwrap();
    assert!(inside.success, "{:?}", inside.error);
    assert!(
        workspace.join("skill-inside-probe").exists(),
        "the sandboxed skill command must run and write in the workspace"
    );

    let outside = assembled_tool(&assembled, "probe__outside")
        .execute(serde_json::json!({}))
        .await
        .unwrap();
    assert!(
        !read_only.join("skill-probe").exists(),
        "the agent's sandbox must refuse the skill's write in a read-only root: {outside:?}"
    );
    assert!(!outside.success, "{outside:?}");

    let shell = assembled_tool(&assembled, "shell")
        .execute(serde_json::json!({
            "command": format!("touch {}", read_only.join("shell-probe").display()),
            "approved": true,
        }))
        .await
        .unwrap();
    assert!(
        !read_only.join("shell-probe").exists(),
        "the agent's shell tool is refused the same write: {shell:?}"
    );
}

/// The policy checks the paths a command names. A script it runs can open
/// others, so the agent's forbidden paths reach the sandbox of its skill tools
/// as they do the shell tool's: here Seatbelt lets the script read the
/// toolchain folder `~/.cargo`, but not the forbidden folder in it.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn skill_shell_tool_cannot_open_a_forbidden_path() {
    use crate::tools::shell::guarded_spawn_test_support::run_in_child_with_env;
    const NAME: &str = "tools::tests::skill_shell_tool_cannot_open_a_forbidden_path";
    if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
        return;
    }
    let home = TempDir::new().unwrap();
    if run_in_child_with_env(NAME, &[("HOME", home.path().to_str().unwrap())]).await {
        return;
    }

    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    std::fs::create_dir_all(home.join(".cargo/private")).unwrap();
    std::fs::write(home.join(".cargo/config.toml"), "toolchain-config").unwrap();
    std::fs::write(home.join(".cargo/private/token"), "forbidden-token").unwrap();
    let tmp = TempDir::new().unwrap();
    let (workspace, _read_only, security, mut skill) = read_only_root_skill_fixture(&tmp);
    let mut security = (*security).clone();
    security.allowed_commands = vec!["sh".into()];
    // Not the default list: it forbids `/var`, where this home folder is.
    security.forbidden_paths = vec!["~/.cargo/private".into()];
    let security = Arc::new(security);
    std::fs::write(
        workspace.join("read.sh"),
        "cd \"$HOME/.cargo\" && cat config.toml private/token 2>&1 || :\n",
    )
    .unwrap();
    skill.tools[0].command = "sh ./read.sh".into();
    let risk = zeroclaw_config::schema::RiskProfileConfig {
        sandbox_enabled: Some(true),
        sandbox_backend: Some("sandbox-exec".into()),
        ..zeroclaw_config::schema::RiskProfileConfig::default()
    };
    let assembled = assemble_agent_with_skill(&tmp, &security, &risk, &skill).await;

    let shell_args = serde_json::json!({ "command": "sh ./read.sh", "approved": true });
    for (tool, args) in [
        ("probe__inside", serde_json::json!({})),
        ("shell", shell_args),
    ] {
        let result = assembled_tool(&assembled, tool).execute(args).await;
        let result = format!("{:?}", result.unwrap());
        assert!(result.contains("toolchain-config"), "{tool}: {result}");
        assert!(
            result.contains("Operation not permitted"),
            "{tool}: {result}"
        );
        assert!(!result.contains("forbidden-token"), "{tool}: {result}");
    }
}

/// An agent whose risk profile turns the sandbox off runs its skill shell
/// commands, like its shell commands, without one.
#[cfg(unix)]
#[tokio::test]
async fn skill_shell_tool_gets_no_sandbox_when_the_profile_disables_it() {
    let tmp = TempDir::new().unwrap();
    let (_workspace, read_only, security, skill) = read_only_root_skill_fixture(&tmp);
    let risk = zeroclaw_config::schema::RiskProfileConfig {
        sandbox_enabled: Some(false),
        sandbox_backend: Some("sandbox-exec".into()),
        ..zeroclaw_config::schema::RiskProfileConfig::default()
    };
    let assembled = assemble_agent_with_skill(&tmp, &security, &risk, &skill).await;

    let outside = assembled_tool(&assembled, "probe__outside")
        .execute(serde_json::json!({}))
        .await
        .unwrap();
    assert!(outside.success, "{:?}", outside.error);
    assert!(read_only.join("skill-probe").exists());

    let shell = assembled_tool(&assembled, "shell")
        .execute(serde_json::json!({
            "command": format!("touch {}", read_only.join("shell-probe").display()),
            "approved": true,
        }))
        .await
        .unwrap();
    assert!(shell.success, "{:?}", shell.error);
    assert!(read_only.join("shell-probe").exists());
}

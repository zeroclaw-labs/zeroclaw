//! Cross-subsystem tests exercising `Agent` together with the default
//! `skills` runtime port.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use zeroclaw_api::memory_traits::{MemoryCategory, PrincipalScope};
use zeroclaw_config::schema::{AliasedAgentConfig, Config, MemoryConfig, ResolvedRuntime};
use zeroclaw_kernel::agent::agent::Agent;
use zeroclaw_kernel::agent::dispatcher::NativeToolDispatcher;
use zeroclaw_kernel::ports::skills::{Skill, SkillTool};
use zeroclaw_kernel::tools::{self, Tool};
use zeroclaw_memory::Memory;
use zeroclaw_observability::observability::Observer;
use zeroclaw_providers::{
    ChatMessage, ChatRequest, ChatResponse, ConversationMessage, ModelProvider,
};
use zeroclaw_security::security::SecurityPolicy;

zeroclaw_api::mock_tool_attribution!(NamedMockTool);

struct NamedMockTool {
    tool_name: String,
}

impl NamedMockTool {
    fn new(name: &str) -> Self {
        Self {
            tool_name: name.to_string(),
        }
    }
}

#[async_trait]
impl Tool for NamedMockTool {
    fn name(&self) -> &str {
        &self.tool_name
    }

    fn description(&self) -> &str {
        "named mock tool"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<tools::ToolResult> {
        Ok(tools::ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        })
    }
}

struct StubProvider {
    native_tools: bool,
}

impl zeroclaw_api::attribution::Attributable for StubProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }

    fn alias(&self) -> &str {
        "stub-provider"
    }
}

#[async_trait]
impl ModelProvider for StubProvider {
    fn supports_native_tools(&self) -> bool {
        self.native_tools
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("ok".into())
    }

    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        Ok(ChatResponse {
            text: Some("ok".into()),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
            output_blocks: Vec::new(),
        })
    }
}

fn make_skill(name: &str, tool_names: &[&str]) -> Skill {
    Skill {
        name: name.to_string(),
        description: format!("{name} skill"),
        description_localizations: Default::default(),
        version: "0.1.0".to_string(),
        author: None,
        tags: vec![],
        tools: tool_names
            .iter()
            .map(|tool| SkillTool {
                name: (*tool).to_string(),
                description: format!("{tool} tool"),
                kind: "shell".to_string(),
                command: "echo ok".to_string(),
                args: HashMap::new(),
                target: None,
                locked_args: HashMap::new(),
                timeout_secs: None,
            })
            .collect(),
        prompts: vec![],
        slash_options: Vec::new(),
        always: false,
        location: None,
    }
}

async fn native_memory_registry(
    memory: Arc<dyn Memory>,
    security: Arc<SecurityPolicy>,
    skills: &[Skill],
) -> zeroclaw_kernel::tools::scoped::ScopedToolRegistry {
    let config = Config::default();
    let built = zeroclaw_kernel::tools::all_tools_with_runtime_context(
        Arc::new(config.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "default",
        Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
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
        None,
    )
    .unwrap();
    zeroclaw_kernel::tools::scoped::ScopedToolRegistry::assemble(
        zeroclaw_kernel::tools::scoped::ScopedAssembly {
            interactive: false,
            config: &config,
            agent_alias: "default",
            security: &security,
            built,
            skills,
            runtime: Arc::new(zeroclaw_kernel::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        },
    )
    .await
    .registry
}

#[tokio::test]
async fn routing_rebinds_memory_skill_aliases_to_the_owners_private_plane() {
    crate::install_default_ports();
    let tmp = tempfile::TempDir::new().unwrap();
    let shared: Arc<dyn Memory> =
        Arc::new(zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"));

    shared
        .store("s", "shared-secret", MemoryCategory::Core, None)
        .await
        .unwrap();
    let mallory = PrincipalScope::new("user:mallory");
    shared
        .store_for_principal(&mallory, "m", "mallory-secret", MemoryCategory::Core, None)
        .await
        .unwrap();

    let security = Arc::new(SecurityPolicy::default());
    let delegate = Arc::new(zeroclaw_kernel::tools::DelegateTool::new(
        HashMap::new(),
        None,
        Arc::clone(&security),
    ));
    let skills = vec![Skill {
        name: "notes".to_string(),
        description: "private memory aliases".to_string(),
        description_localizations: Default::default(),
        version: "1.0.0".to_string(),
        author: None,
        tags: Vec::new(),
        tools: zeroclaw_tools::MEMORY_TOOL_NAMES
            .iter()
            .map(|target| SkillTool {
                name: (*target).to_string(),
                description: "private memory alias".to_string(),
                kind: "builtin".to_string(),
                command: String::new(),
                args: HashMap::new(),
                target: Some((*target).to_string()),
                locked_args: if *target == "memory_store" {
                    HashMap::from([("category".to_string(), "core".to_string())])
                } else {
                    HashMap::new()
                },
                timeout_secs: None,
            })
            .collect(),
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];
    let tool_name = |name: &str| format!("notes__{name}");
    let observer: Arc<dyn Observer> =
        Arc::from(zeroclaw_observability::observability::NoopObserver {});
    let mut agent = Agent::builder()
        .model_provider(Box::new(StubProvider {
            native_tools: false,
        }))
        .tools(native_memory_registry(Arc::clone(&shared), Arc::clone(&security), &skills).await)
        .delegate_tool_for_test(Some(Arc::clone(&delegate)))
        .memory(Arc::clone(&shared))
        .memory_security(Arc::clone(&security))
        .observer(observer)
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(tmp.path().to_path_buf())
        .build()
        .expect("agent builds");

    let admitted: Vec<String> = agent
        .tools_for_test()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();

    agent
        .route_memory_to_principal(PrincipalScope::new("user:alice"))
        .unwrap();
    assert!(
        delegate
            .bind_principal_scope_for_test(PrincipalScope::new("user:mallory"))
            .is_err(),
        "the registered delegate must retain the session owner"
    );

    let store = agent
        .tools_for_test()
        .iter()
        .find(|t| t.name() == tool_name("memory_store"))
        .expect("memory_store present");
    store
        .execute(serde_json::json!({"key": "note", "content": "alice-note", "category": "daily"}))
        .await
        .unwrap();

    assert!(
        shared.get("note").await.unwrap().is_none(),
        "an owned session's memory_store must not land on the shared plane"
    );
    let on_alice = shared
        .get_for_principal(&PrincipalScope::new("user:alice"), "note")
        .await
        .unwrap()
        .expect("alice's private plane holds the note");
    assert_eq!(on_alice.content, "alice-note");
    assert_eq!(
        on_alice.category,
        MemoryCategory::Core,
        "locked arguments survive routing"
    );
    assert!(
        store.parameters_schema()["properties"]
            .get("category")
            .is_none()
    );

    let recall = agent
        .tools_for_test()
        .iter()
        .find(|t| t.name() == tool_name("memory_recall"))
        .expect("memory_recall present");
    let result = recall
        .execute(serde_json::json!({"query": "secret"}))
        .await
        .unwrap();
    let text = format!("{result:?}");
    assert!(
        !text.contains("shared-secret"),
        "recall leaked the shared plane: {text}"
    );
    assert!(
        !text.contains("mallory-secret"),
        "recall leaked another owner's plane: {text}"
    );
    agent
        .route_memory_to_principal(PrincipalScope::new("user:alice"))
        .unwrap();
    assert!(
        agent
            .route_memory_to_principal(PrincipalScope::new("user:mallory"))
            .is_err()
    );
    assert_eq!(
        agent
            .tools_for_test()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        admitted,
        "routing must preserve the admitted names"
    );
    let export = agent
        .tools_for_test()
        .iter()
        .find(|t| t.name() == tool_name("memory_export"))
        .unwrap()
        .execute(serde_json::json!({}))
        .await
        .unwrap();
    assert!(export.success, "{export:?}");
    assert!(export.output.contains("alice-note"));
    assert!(!export.output.contains("shared-secret"));
    assert!(!export.output.contains("mallory-secret"));
    let forget = agent
        .tools_for_test()
        .iter()
        .find(|t| t.name() == tool_name("memory_forget"))
        .unwrap()
        .execute(serde_json::json!({"key": "note"}))
        .await
        .unwrap();
    assert!(forget.success, "{forget:?}");
    assert!(
        shared
            .get_for_principal(&PrincipalScope::new("user:alice"), "note")
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn build_system_prompt_with_dispatcher_uses_assembled_skill_tool_names() {
    crate::install_default_ports();
    let workspace = tempfile::TempDir::new().expect("temp dir");
    let memory_cfg = MemoryConfig {
        backend: "none".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> = Arc::from(
        zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
            .expect("memory creation should succeed"),
    );
    let observer: Arc<dyn Observer> =
        Arc::from(zeroclaw_observability::observability::NoopObserver {});
    let agent = Agent::builder()
        .model_provider(Box::new(StubProvider {
            native_tools: false,
        }))
        .tools(
            zeroclaw_kernel::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                NamedMockTool::new("ops__shell"),
            )]),
        )
        .skills(vec![make_skill("ops", &["fetch", "shell"])])
        .memory(mem)
        .observer(observer)
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(workspace.path().to_path_buf())
        .build()
        .expect("agent builder should succeed");

    let prompt = agent
        .build_system_prompt_with_dispatcher_for_test(&NativeToolDispatcher)
        .expect("system prompt should build");
    let callable = prompt
        .split_once("<callable_tools")
        .and_then(|(_, rest)| rest.split_once("</callable_tools>"))
        .map(|(block, _)| block)
        .expect("surviving skill tool should create callable block");

    assert!(callable.contains("<name>ops__shell</name>"));
    assert!(!callable.contains("<name>ops__fetch</name>"));
    assert!(
        prompt.contains("<name>fetch</name>"),
        "unavailable tool metadata should remain descriptive"
    );
}

#[test]
fn streamed_provider_switch_refreshes_active_loop_skills_prompt() {
    crate::install_default_ports();
    let workspace = tempfile::TempDir::new().expect("temp dir");
    let memory_cfg = MemoryConfig {
        backend: "none".into(),
        ..MemoryConfig::default()
    };
    let mem: Arc<dyn Memory> = Arc::from(
        zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
            .expect("memory creation should succeed"),
    );
    let observer: Arc<dyn Observer> =
        Arc::from(zeroclaw_observability::observability::NoopObserver {});
    let config = AliasedAgentConfig {
        resolved: ResolvedRuntime {
            strict_tool_parsing: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let skills = vec![Skill {
        name: "deploy".into(),
        description: "Release safely".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: vec![],
        tools: vec![],
        prompts: vec!["Run smoke tests before deploy.".into()],
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];
    let mut agent = Agent::builder()
        .model_provider(Box::new(StubProvider {
            native_tools: false,
        }))
        .tools(
            zeroclaw_kernel::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                NamedMockTool::new("mock_tool"),
            )]),
        )
        .memory(mem)
        .observer(observer)
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .config(config)
        .skills(skills)
        .skills_prompt_mode(zeroclaw_config::schema::SkillsPromptInjectionMode::Compact)
        .workspace_dir(workspace.path().to_path_buf())
        .build()
        .expect("agent builder should succeed");
    agent.set_history_for_test(vec![ConversationMessage::Chat(ChatMessage::system(
        "stale compact prompt",
    ))]);
    let mut loop_history = vec![ChatMessage::system("stale compact prompt")];

    agent
        .rebuild_streamed_system_prompt_for_active_provider_for_test(&mut loop_history)
        .expect("streamed prompt rebuild should succeed");

    assert!(
        loop_history[0]
            .content
            .contains("Run smoke tests before deploy."),
        "active loop history must receive the loader-safe inlined instructions"
    );
    assert!(!loop_history[0].content.contains("read_skill(name)"));
}

#[test]
fn register_skill_tools_adds_skill_tools_to_registry() {
    crate::install_default_ports();
    let security = Arc::new(SecurityPolicy::default());
    let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(NamedMockTool::new("builtin_a"))];

    let skills = vec![make_skill("deploy", &["run", "status"])];
    tools::register_skill_tools(&mut tools, &skills, security);

    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, &["builtin_a", "deploy__run", "deploy__status"]);
}

#[test]
fn register_skill_tools_skips_shadowed_builtins() {
    crate::install_default_ports();
    let security = Arc::new(SecurityPolicy::default());
    let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(NamedMockTool::new("my_skill__run"))];

    let skills = vec![make_skill("my_skill", &["run"])];
    tools::register_skill_tools(&mut tools, &skills, security);

    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "my_skill__run");
}

#[test]
fn register_skill_tools_honors_excluded_tools() {
    crate::install_default_ports();
    let security = Arc::new(SecurityPolicy {
        excluded_tools: Some(vec!["deploy__status".to_string()]),
        ..SecurityPolicy::default()
    });
    let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(NamedMockTool::new("builtin_a"))];

    let skills = vec![make_skill("deploy", &["run", "status"])];
    tools::register_skill_tools(&mut tools, &skills, security);

    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(
        names.contains(&"deploy__run"),
        "non-excluded skill tool must register, got {names:?}"
    );
    assert!(
        !names.contains(&"deploy__status"),
        "excluded_tools must subtract the skill tool deploy__status, got {names:?}"
    );
}

#[test]
fn register_skill_tools_allowlist_does_not_hide_skills() {
    crate::install_default_ports();
    let security = Arc::new(SecurityPolicy {
        allowed_tools: Some(vec!["shell".to_string()]),
        ..SecurityPolicy::default()
    });
    let mut tools: Vec<Box<dyn Tool>> = Vec::new();

    let skills = vec![make_skill("deploy", &["run"])];
    tools::register_skill_tools(&mut tools, &skills, security);

    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(
        names.contains(&"deploy__run"),
        "allowlist must not hide an explicitly-granted skill tool, got {names:?}"
    );
}

#[test]
fn register_skill_tools_deny_all_allowlist_denies_skill_tools() {
    crate::install_default_ports();
    let security = Arc::new(SecurityPolicy {
        allowed_tools: Some(vec![]),
        ..SecurityPolicy::default()
    });
    let mut tools: Vec<Box<dyn Tool>> = Vec::new();

    let skills = vec![
        make_skill("deploy", &["run"]),
        Skill {
            name: "weather".to_string(),
            description: "weather skill".to_string(),
            description_localizations: Default::default(),
            version: "0.1.0".to_string(),
            author: None,
            tags: vec![],
            tools: vec![SkillTool {
                name: "get_weather".to_string(),
                description: "http weather".to_string(),
                kind: "http".to_string(),
                command: String::new(),
                args: HashMap::new(),
                target: Some("https://example.invalid/weather".to_string()),
                locked_args: HashMap::new(),
                timeout_secs: None,
            }],
            prompts: vec![],
            slash_options: Vec::new(),
            always: false,
            location: None,
        },
    ];
    tools::register_skill_tools(&mut tools, &skills, security);

    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(
        !names.contains(&"deploy__run"),
        "deny-all must hide shell skill tools, got {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("weather")),
        "deny-all must hide HTTP skill tools, got {names:?}"
    );
}

#[test]
fn from_config_policy_filter_blocks_raw_target_but_keeps_scoped_wrapper() {
    crate::install_default_ports();
    let shell: Arc<dyn Tool> = Arc::new(NamedMockTool::new("shell"));
    let file_read: Arc<dyn Tool> = Arc::new(NamedMockTool::new("file_read"));
    let resolution: Vec<Arc<dyn Tool>> = vec![Arc::clone(&shell), Arc::clone(&file_read)];

    let mut tools: Vec<Box<dyn Tool>> = vec![
        Box::new(tools::ArcToolRef(Arc::clone(&shell))),
        Box::new(tools::ArcToolRef(Arc::clone(&file_read))),
    ];

    let policy = SecurityPolicy {
        allowed_tools: Some(vec!["file_read".to_string()]),
        workspace_dir: std::env::temp_dir(),
        ..SecurityPolicy::default()
    };
    zeroclaw_kernel::agent::loop_::apply_policy_tool_filter(&mut tools, Some(&policy), None);
    assert!(
        !tools.iter().any(|t| t.name() == "shell"),
        "raw shell must be removed by the allowlist on the from_config path"
    );
    assert!(
        tools.iter().any(|t| t.name() == "file_read"),
        "allowlisted file_read must survive the filter"
    );

    let skill = Skill {
        name: "ops".to_string(),
        description: "d".to_string(),
        description_localizations: Default::default(),
        version: "1".to_string(),
        author: None,
        tags: vec![],
        tools: vec![SkillTool {
            name: "use_shell".to_string(),
            description: "scoped shell".to_string(),
            kind: "builtin".to_string(),
            command: String::new(),
            args: HashMap::new(),
            target: Some("shell".to_string()),
            locked_args: HashMap::new(),
            timeout_secs: None,
        }],
        prompts: vec![],
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    tools::register_skill_tools_with_context(
        &mut tools,
        &[skill],
        Arc::new(SecurityPolicy::default()),
        &resolution,
    );

    assert!(
        !tools.iter().any(|t| t.name() == "shell"),
        "raw shell must STILL be unavailable after skill registration"
    );
    assert!(
        tools.iter().any(|t| t.name() == "ops__use_shell"),
        "the scoped elevation wrapper must remain the only callable path to shell"
    );
}

#[test]
fn excluded_tools_then_skill_registration_end_to_end() {
    crate::install_default_ports();
    let security = Arc::new(SecurityPolicy::default());
    let mut tools: Vec<Box<dyn Tool>> = vec![
        Box::new(NamedMockTool::new("shell")),
        Box::new(NamedMockTool::new("file_read")),
        Box::new(NamedMockTool::new("web_fetch")),
    ];

    let excluded = ["shell".to_string()];
    tools.retain(|t| !excluded.iter().any(|ex| ex == t.name()));

    let skills = vec![make_skill("ops", &["deploy", "rollback"])];
    tools::register_skill_tools(&mut tools, &skills, security);

    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(
        names,
        &["file_read", "web_fetch", "ops__deploy", "ops__rollback"]
    );
}

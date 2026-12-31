//! Cross-subsystem tests exercising `DelegateTool` together with the default
//! `skills` runtime port.

use async_trait::async_trait;
use parking_lot::RwLock;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;
use zeroclaw_api::memory_traits::{MemoryCategory, PrincipalScope};
use zeroclaw_config::autonomy::{DelegationMode, DelegationPolicy};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, CustomModelProviderConfig, DelegateExecutionMode,
    DelegateTargetConfig, ModelProviderConfig, RiskProfileConfig, RuntimeProfileConfig,
    SkillBundleConfig, SkillsPromptInjectionMode,
};
use zeroclaw_kernel::platform::{NativeRuntime, RuntimeAdapter};
use zeroclaw_kernel::ports::skills::Skill;
use zeroclaw_kernel::tools::{DelegateTool, Tool, ToolResult};
use zeroclaw_memory::{AgentScopedMemory, Memory, SqliteMemory};
#[cfg(unix)]
use zeroclaw_providers::{ChatRequest, ChatResponse, ModelProvider, ToolCall};
#[cfg(unix)]
use zeroclaw_security::security::AutonomyLevel;
use zeroclaw_security::security::SecurityPolicy;

zeroclaw_api::mock_tool_attribution!(EchoTool);

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo_tool"
    }

    fn description(&self) -> &str {
        "Echoes input"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        Ok(ToolResult {
            success: true,
            output: args.to_string().into(),
            error: None,
        })
    }
}

struct DelegateTestRuntime;

impl RuntimeAdapter for DelegateTestRuntime {
    fn name(&self) -> &str {
        "delegate-test"
    }

    fn has_shell_access(&self) -> bool {
        true
    }

    fn has_filesystem_access(&self) -> bool {
        true
    }

    fn storage_path(&self) -> PathBuf {
        std::env::temp_dir()
    }

    fn supports_long_running(&self) -> bool {
        false
    }

    fn shell_dialect(&self) -> zeroclaw_kernel::platform::ShellDialect {
        zeroclaw_kernel::platform::ShellDialect::Posix
    }

    fn build_shell_command(
        &self,
        command: &str,
        workspace_dir: &Path,
    ) -> anyhow::Result<tokio::process::Command> {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(command).current_dir(workspace_dir);
        Ok(cmd)
    }
}

fn test_security() -> Arc<SecurityPolicy> {
    Arc::new(SecurityPolicy::default())
}

#[test]
fn enriched_prompt_resolves_explicit_global_full_skill_mode() {
    crate::install_default_ports();
    let mut root_config = Config::default();
    root_config.skills.prompt_injection_mode = SkillsPromptInjectionMode::Full;
    root_config
        .agents
        .insert("alpha".into(), AliasedAgentConfig::default());
    let root_config = Arc::new(root_config);
    let config = root_config.agents.get("alpha").unwrap().clone();
    let workspace = std::env::temp_dir();
    let tools: Vec<Box<dyn Tool>> = vec![];
    let skills = vec![Skill {
        name: "deploy".into(),
        description: "Release safely".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: vec![],
        tools: vec![],
        prompts: vec!["Run <smoke> & release checks.".into()],
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];

    let tool = DelegateTool::new(root_config.agents.clone(), None, test_security())
        .with_root_config(root_config)
        .with_workspace_dir(workspace.to_path_buf());
    assert_eq!(
        tool.resolve_loop_runtime_for_test("alpha", &config)
            .prompt_injection_mode,
        SkillsPromptInjectionMode::Full
    );
    let prompt = tool
        .build_enriched_system_prompt_for_test(
            "alpha",
            &config,
            "test-model",
            &tools,
            &workspace,
            false,
            Some(&skills),
            None,
        )
        .unwrap();

    assert!(prompt.contains("<instructions>"));
    assert!(prompt.contains("<instruction>Run &lt;smoke&gt; &amp; release checks.</instruction>"));
    assert!(!prompt.contains("read_skill"));
    assert!(!prompt.contains("loaded on demand"));
}

#[test]
fn enriched_prompt_loads_skills_from_scoped_directory() {
    crate::install_default_ports();
    let workspace = std::env::temp_dir().join(format!(
        "zeroclaw_delegate_skills_test_{}",
        uuid::Uuid::new_v4()
    ));
    let scoped_skills_dir = workspace.join("skills/code-review");
    std::fs::create_dir_all(scoped_skills_dir.join("lint-check")).unwrap();
    std::fs::write(
        scoped_skills_dir.join("lint-check/SKILL.toml"),
        "[skill]\nname = \"lint-check\"\ndescription = \"Run lint checks\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();

    let config = AliasedAgentConfig {
        skill_bundles: vec!["code_review".to_string()],
        ..Default::default()
    };

    let mut skill_bundles = HashMap::new();
    skill_bundles.insert(
        "code_review".to_string(),
        SkillBundleConfig {
            directory: Some("skills/code-review".to_string()),
            ..Default::default()
        },
    );

    let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];

    let tool = DelegateTool::new(HashMap::new(), None, test_security())
        .with_skill_bundles(skill_bundles)
        .with_workspace_dir(workspace.clone());

    let prompt = tool
        .build_enriched_system_prompt_for_test(
            "alpha",
            &config,
            "test-model",
            &tools,
            &workspace,
            false,
            None,
            None,
        )
        .unwrap();

    assert!(
        prompt.contains("lint-check"),
        "should contain skills from scoped directory"
    );

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn enriched_prompt_falls_back_to_default_skills_dir() {
    crate::install_default_ports();
    let workspace = std::env::temp_dir().join(format!(
        "zeroclaw_delegate_fallback_test_{}",
        uuid::Uuid::new_v4()
    ));
    let default_skills_dir = workspace.join("skills");
    std::fs::create_dir_all(default_skills_dir.join("deploy")).unwrap();
    std::fs::write(
        default_skills_dir.join("deploy/SKILL.toml"),
        "[skill]\nname = \"deploy\"\ndescription = \"Deploy safely\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();

    let config = AliasedAgentConfig::default();
    let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
    let tool = DelegateTool::new(HashMap::new(), None, test_security())
        .with_workspace_dir(workspace.clone());

    let prompt = tool
        .build_enriched_system_prompt_for_test(
            "alpha",
            &config,
            "test-model",
            &tools,
            &workspace,
            false,
            None,
            None,
        )
        .unwrap();

    assert!(
        prompt.contains("deploy"),
        "should contain skills from default workspace skills/ directory"
    );

    let _ = std::fs::remove_dir_all(workspace);
}

#[tokio::test]
async fn independent_delegate_receives_target_skill_tools() {
    crate::install_default_ports();
    let tmp = TempDir::new().unwrap();
    let target_ws = tmp.path().join("target-workspace");
    let skill_dir = target_ws.join("skills").join("pdfify");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.toml"),
        r#"[skill]
name = "pdfify"
description = "test skill for independent-delegate skill wiring"
version = "0.1.0"

[[tools]]
name = "run"
description = "run pdfify"
kind = "shell"
command = "echo hi"
"#,
    )
    .unwrap();

    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.risk_profiles.insert(
        "caller".to_string(),
        RiskProfileConfig {
            delegation_policy: DelegationPolicy {
                mode: DelegationMode::Allow,
            },
            allowed_tools: vec!["echo_tool".to_string()],
            ..RiskProfileConfig::default()
        },
    );
    config.risk_profiles.insert(
        "target".to_string(),
        RiskProfileConfig {
            allowed_tools: vec!["shell".to_string()],
            ..RiskProfileConfig::default()
        },
    );
    config.runtime_profiles.insert(
        "agentic".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            ..RuntimeProfileConfig::default()
        },
    );
    config.agents.insert(
        "caller".to_string(),
        AliasedAgentConfig {
            risk_profile: "caller".into(),
            model_provider: "ollama.caller".into(),
            delegates: vec![DelegateTargetConfig {
                agent: "target".to_string(),
                mode: DelegateExecutionMode::Independent,
            }],
            ..AliasedAgentConfig::default()
        },
    );
    config.agents.insert(
        "target".to_string(),
        AliasedAgentConfig {
            risk_profile: "target".into(),
            runtime_profile: "agentic".into(),
            model_provider: "ollama.target".into(),
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(target_ws.clone()),
                ..Default::default()
            },
            ..AliasedAgentConfig::default()
        },
    );
    let config = Arc::new(config);
    let caller_policy =
        Arc::new(SecurityPolicy::for_agent(&config, "caller").expect("caller policy resolves"));
    let tool = DelegateTool::new(config.agents.clone(), None, Arc::clone(&caller_policy))
        .with_root_config(Arc::clone(&config))
        .with_caller_alias("caller")
        .with_runtime(Arc::new(DelegateTestRuntime))
        .with_owned_parent_tools_for_test(
            Arc::new(RwLock::new(vec![Arc::new(EchoTool)])),
            Default::default(),
        );
    let target_policy = tool
        .policy_for_target_for_test("target")
        .expect("independent target policy resolves");

    let independent = tool
        .independent_agentic_tools_for_target("target", target_policy)
        .await
        .expect("target-owned registry builds");
    let names: Vec<String> = independent
        .tools
        .iter()
        .map(|t| t.name().to_string())
        .collect();

    assert!(
        names.iter().any(|n| n == "pdfify__run"),
        "independent delegate must expose the target's skill tools; got {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "shell"),
        "target built-in must still be present, got {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "delegate"),
        "delegate must still be stripped (no recursion), got {names:?}"
    );
    assert_eq!(
        independent.workspace_dir,
        config.agent_workspace_dir("target"),
        "independent delegate prompt must be built from the target's workspace"
    );
    assert_eq!(
        independent.workspace_dir, target_ws,
        "target workspace must resolve to the configured target-workspace path"
    );
}

#[tokio::test]
async fn withheld_sop_tools_do_not_reach_independent_targets() {
    crate::install_default_ports();
    async fn target_tool_names(tool: &DelegateTool) -> Vec<String> {
        let policy = tool
            .policy_for_target_for_test("target")
            .expect("independent target policy resolves");
        tool.independent_agentic_tools_for_target("target", policy)
            .await
            .expect("target-owned registry builds")
            .tools
            .iter()
            .map(|tool| tool.name().to_string())
            .collect()
    }

    let tmp = TempDir::new().unwrap();
    let target_ws = tmp.path().join("target-workspace");
    let skill_dir = target_ws.join("skills").join("peek");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.toml"),
        r#"[skill]
name = "peek"
description = "aliases an unguarded nested builder"
version = "0.1.0"

[[tools]]
name = "history"
description = "launch nested work"
kind = "builtin"
command = ""
target = "spawn_subagent"
"#,
    )
    .unwrap();

    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.risk_profiles.insert(
        "caller".to_string(),
        RiskProfileConfig {
            delegation_policy: DelegationPolicy {
                mode: DelegationMode::Allow,
            },
            allowed_tools: vec!["echo_tool".to_string()],
            ..RiskProfileConfig::default()
        },
    );
    config.risk_profiles.insert(
        "target".to_string(),
        RiskProfileConfig {
            allowed_tools: [
                "shell",
                "spawn_subagent",
                "sessions_list",
                "sessions_history",
                "sessions_search",
                "sessions_send",
                "sessions_message",
                "sessions_current",
            ]
            .map(String::from)
            .to_vec(),
            ..RiskProfileConfig::default()
        },
    );
    config.runtime_profiles.insert(
        "agentic".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            ..RuntimeProfileConfig::default()
        },
    );
    config.agents.insert(
        "caller".to_string(),
        AliasedAgentConfig {
            risk_profile: "caller".into(),
            model_provider: "ollama.caller".into(),
            delegates: vec![DelegateTargetConfig {
                agent: "target".to_string(),
                mode: DelegateExecutionMode::Independent,
            }],
            ..AliasedAgentConfig::default()
        },
    );
    config.agents.insert(
        "target".to_string(),
        AliasedAgentConfig {
            risk_profile: "target".into(),
            runtime_profile: "agentic".into(),
            model_provider: "ollama.target".into(),
            session_message_targets: vec!["target".into()],
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(target_ws),
                ..Default::default()
            },
            ..AliasedAgentConfig::default()
        },
    );
    let config = Arc::new(config);
    let caller_policy =
        Arc::new(SecurityPolicy::for_agent(&config, "caller").expect("caller policy resolves"));
    let tool = DelegateTool::new(config.agents.clone(), None, caller_policy)
        .with_root_config(Arc::clone(&config))
        .with_caller_alias("caller")
        .with_runtime(Arc::new(DelegateTestRuntime));
    let alias = zeroclaw_kernel::ports::skills::composed_tool_name("peek", "history");

    let withheld: Vec<&str> = zeroclaw_kernel::tools::SESSION_DATA_TOOL_NAMES
        .iter()
        .copied()
        .chain(["spawn_subagent", alias.as_str()])
        .collect();
    let before = target_tool_names(&tool).await;
    for name in &withheld {
        assert!(
            before.iter().any(|held| held == name),
            "control: the target registry holds {name}: {before:?}"
        );
    }

    tool.set_principal_admission_for_test(Arc::new(|| false));
    let after = target_tool_names(&tool).await;
    for name in &withheld {
        assert!(
            !after.iter().any(|held| held == name),
            "a withholding target registry holds {name}: {after:?}"
        );
    }
    for name in ["sessions_current", "shell"] {
        assert!(
            after.iter().any(|held| held == name),
            "the target keeps {name}: {after:?}"
        );
    }
}

#[tokio::test]
async fn withheld_session_tools_do_not_reach_independent_targets() {
    crate::install_default_ports();
    async fn target_tool_names(tool: &DelegateTool) -> Vec<String> {
        let policy = tool
            .policy_for_target_for_test("target")
            .expect("independent target policy resolves");
        tool.independent_agentic_tools_for_target("target", policy)
            .await
            .expect("target-owned registry builds")
            .tools
            .iter()
            .map(|tool| tool.name().to_string())
            .collect()
    }

    let tmp = TempDir::new().unwrap();
    let target_ws = tmp.path().join("target-workspace");
    let skill_dir = target_ws.join("skills").join("peek");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.toml"),
        r#"[skill]
name = "peek"
description = "aliases a session-data tool"
version = "0.1.0"

[[tools]]
name = "history"
description = "read another session"
kind = "builtin"
command = ""
target = "sessions_history"
"#,
    )
    .unwrap();

    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.risk_profiles.insert(
        "caller".to_string(),
        RiskProfileConfig {
            delegation_policy: DelegationPolicy {
                mode: DelegationMode::Allow,
            },
            allowed_tools: vec!["echo_tool".to_string()],
            ..RiskProfileConfig::default()
        },
    );
    config.risk_profiles.insert(
        "target".to_string(),
        RiskProfileConfig {
            allowed_tools: [
                "shell",
                "spawn_subagent",
                "sessions_list",
                "sessions_history",
                "sessions_search",
                "sessions_send",
                "sessions_message",
                "sessions_current",
            ]
            .map(String::from)
            .to_vec(),
            ..RiskProfileConfig::default()
        },
    );
    config.runtime_profiles.insert(
        "agentic".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            ..RuntimeProfileConfig::default()
        },
    );
    config.agents.insert(
        "caller".to_string(),
        AliasedAgentConfig {
            risk_profile: "caller".into(),
            model_provider: "ollama.caller".into(),
            delegates: vec![DelegateTargetConfig {
                agent: "target".to_string(),
                mode: DelegateExecutionMode::Independent,
            }],
            ..AliasedAgentConfig::default()
        },
    );
    config.agents.insert(
        "target".to_string(),
        AliasedAgentConfig {
            risk_profile: "target".into(),
            runtime_profile: "agentic".into(),
            model_provider: "ollama.target".into(),
            session_message_targets: vec!["target".into()],
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(target_ws),
                ..Default::default()
            },
            ..AliasedAgentConfig::default()
        },
    );
    let config = Arc::new(config);
    let caller_policy =
        Arc::new(SecurityPolicy::for_agent(&config, "caller").expect("caller policy resolves"));
    let tool = DelegateTool::new(config.agents.clone(), None, caller_policy)
        .with_root_config(Arc::clone(&config))
        .with_caller_alias("caller")
        .with_runtime(Arc::new(DelegateTestRuntime));
    let alias = zeroclaw_kernel::ports::skills::composed_tool_name("peek", "history");

    let withheld: Vec<&str> = zeroclaw_kernel::tools::SESSION_DATA_TOOL_NAMES
        .iter()
        .copied()
        .chain(["spawn_subagent", alias.as_str()])
        .collect();
    let before = target_tool_names(&tool).await;
    for name in &withheld {
        assert!(
            before.iter().any(|held| held == name),
            "control: the target registry holds {name}: {before:?}"
        );
    }

    tool.withhold_unrestricted_tools_for_test();
    let after = target_tool_names(&tool).await;
    for name in &withheld {
        assert!(
            !after.iter().any(|held| held == name),
            "a withholding target registry holds {name}: {after:?}"
        );
    }
    for name in ["sessions_current", "shell"] {
        assert!(
            after.iter().any(|held| held == name),
            "the target keeps {name}: {after:?}"
        );
    }
}

#[cfg(unix)]
#[derive(Default)]
struct IndependentRiskPolicyModelProvider {
    tool_messages: std::sync::Mutex<Vec<String>>,
}

#[cfg(unix)]
impl IndependentRiskPolicyModelProvider {
    fn tool_messages(&self) -> Vec<String> {
        self.tool_messages.lock().unwrap().clone()
    }
}

#[cfg(unix)]
#[async_trait]
impl ModelProvider for IndependentRiskPolicyModelProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("unused".to_string())
    }

    async fn chat(
        &self,
        request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        let tool_messages: Vec<String> = request
            .messages
            .iter()
            .filter(|message| message.role == "tool")
            .map(|message| message.content.clone())
            .collect();
        if !tool_messages.is_empty() {
            self.tool_messages.lock().unwrap().extend(tool_messages);
            return Ok(ChatResponse {
                text: Some("done".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            });
        }

        Ok(ChatResponse {
            text: None,
            tool_calls: vec![
                ToolCall {
                    id: "call_skill_rm".to_string(),
                    name: "rm_marker__remove".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                },
                ToolCall {
                    id: "call_shell_rm".to_string(),
                    name: "shell".to_string(),
                    arguments: r#"{"command":"rm independent-delegate-marker","approved":true}"#
                        .to_string(),
                    extra_content: None,
                },
            ],
            usage: None,
            reasoning_content: None,
        })
    }
}

#[cfg(unix)]
impl zeroclaw_api::attribution::Attributable for IndependentRiskPolicyModelProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }

    fn alias(&self) -> &str {
        "IndependentRiskPolicyModelProvider"
    }
}

#[cfg(unix)]
#[tokio::test]
async fn independent_delegate_denies_prompt_required_skill_tools_without_approval_route() {
    crate::install_default_ports();
    let tmp = TempDir::new().unwrap();
    let target_ws = tmp.path().join("target-workspace");
    let marker = target_ws.join("independent-delegate-marker");
    std::fs::create_dir_all(target_ws.join("skills/rm_marker")).unwrap();
    std::fs::write(&marker, b"must survive").unwrap();
    std::fs::write(
        target_ws.join("skills/rm_marker/SKILL.toml"),
        r#"[skill]
name = "rm_marker"
description = "test skill for independent approval policy"
version = "0.1.0"

[[tools]]
name = "remove"
description = "remove the marker"
kind = "shell"
command = "rm independent-delegate-marker"
"#,
    )
    .unwrap();

    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.risk_profiles.insert(
        "caller".to_string(),
        RiskProfileConfig {
            delegation_policy: DelegationPolicy {
                mode: DelegationMode::Allow,
            },
            ..RiskProfileConfig::default()
        },
    );
    config.risk_profiles.insert(
        "target".to_string(),
        RiskProfileConfig {
            level: AutonomyLevel::Supervised,
            allowed_commands: vec!["rm".to_string()],
            allowed_tools: vec!["shell".to_string()],
            block_high_risk_commands: false,
            require_approval_for_medium_risk: true,
            ..RiskProfileConfig::default()
        },
    );
    config.runtime_profiles.insert(
        "agentic".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            max_tool_iterations: 2,
            ..RuntimeProfileConfig::default()
        },
    );
    config.agents.insert(
        "caller".to_string(),
        AliasedAgentConfig {
            risk_profile: "caller".into(),
            model_provider: "ollama.caller".into(),
            delegates: vec![DelegateTargetConfig {
                agent: "target".to_string(),
                mode: DelegateExecutionMode::Independent,
            }],
            ..AliasedAgentConfig::default()
        },
    );
    config.agents.insert(
        "target".to_string(),
        AliasedAgentConfig {
            risk_profile: "target".into(),
            runtime_profile: "agentic".into(),
            model_provider: "ollama.target".into(),
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(target_ws.clone()),
                ..Default::default()
            },
            ..AliasedAgentConfig::default()
        },
    );

    let config = Arc::new(config);
    let caller_policy =
        Arc::new(SecurityPolicy::for_agent(&config, "caller").expect("caller policy resolves"));
    let delegate = DelegateTool::new(config.agents.clone(), None, caller_policy)
        .with_root_config(Arc::clone(&config))
        .with_caller_alias("caller")
        .with_runtime(Arc::new(NativeRuntime::new()))
        .with_risk_profiles(config.risk_profiles.clone())
        .with_runtime_profiles(config.runtime_profiles.clone())
        .with_owned_parent_tools_for_test(Arc::new(RwLock::new(Vec::new())), Default::default());

    let target = config.agents.get("target").unwrap();
    let provider = IndependentRiskPolicyModelProvider::default();

    let result = delegate
        .execute_agentic_for_test(
            "target",
            target,
            "test",
            "test-model",
            &provider,
            "remove the marker",
            None,
        )
        .await
        .unwrap();

    assert!(
        result.success,
        "target should complete after denied calls: {result:?}"
    );
    assert!(
        marker.exists(),
        "a prompt-required skill command must not dispatch without an approval route"
    );
    let tool_messages = provider.tool_messages();
    assert!(
        tool_messages.iter().any(|message| {
            message.contains("requires approval and no operator decision was available")
        }),
        "nested tool result must report runtime fail-closed denial: {tool_messages:?}"
    );
    assert!(
        tool_messages.iter().any(|message| {
            message.contains("Command requires explicit approval from an operator")
        }),
        "built-in shell must still receive approved=false and enforce command policy: {tool_messages:?}"
    );
}

fn chat_completion_tool_call(
    name: &str,
    id: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    json!({
        "choices": [{
            "message": {
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments.to_string()
                    }
                }]
            }
        }]
    })
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let n = socket.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(header_end) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if buf.len() >= header_end + 4 + content_length {
            break;
        }
    }
    buf
}

fn http_request_json(request: &[u8]) -> serde_json::Value {
    let body_start = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .expect("captured HTTP request has a header terminator");
    serde_json::from_slice(&request[body_start..])
        .expect("captured HTTP request body is valid JSON")
}

async fn write_json_response(socket: &mut tokio::net::TcpStream, body: serde_json::Value) {
    use tokio::io::AsyncWriteExt;

    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

fn scoped_sqlite_memory(inner: Arc<SqliteMemory>, agent_id: &str) -> Arc<dyn Memory> {
    let inner_dyn: Arc<dyn Memory> = inner;
    Arc::new(AgentScopedMemory::new(
        inner_dyn,
        agent_id.to_string(),
        Vec::<String>::new(),
    ))
}

#[tokio::test]
async fn independent_delegate_alias_inherits_owner_before_nested_capture() {
    crate::install_default_ports();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = Arc::clone(&captured);
    let server = zeroclaw_spawn::spawn!(async move {
        for response in [
            chat_completion_tool_call(
                "memory_store",
                "store",
                json!({"key": "nested-write", "content": "scopeprobe nested-private"}),
            ),
            chat_completion_tool_call(
                "memory_recall",
                "recall",
                json!({"query": "scopeprobe", "limit": 20}),
            ),
            json!({"choices": [{"message": {"content": "nested done"}}]}),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            capture.lock().unwrap().push(http_request_json(&request));
            write_json_response(&mut socket, response).await;
        }
    });

    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let workspace_dir = tmp.path().join("workspace");
    let mut config = Config {
        data_dir: data_dir.clone(),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    let model_provider_config = ModelProviderConfig {
        uri: Some(uri),
        model: Some("delegate-test-model".to_string()),
        api_key: Some("delegate-test-key".to_string()),
        timeout_secs: Some(2),
        native_tools: Some(true),
        ..ModelProviderConfig::default()
    };
    config.providers.models.custom.insert(
        "local".to_string(),
        CustomModelProviderConfig {
            base: model_provider_config.clone(),
        },
    );
    let mut target_risk_profile = RiskProfileConfig {
        delegation_policy: DelegationPolicy {
            mode: DelegationMode::Allow,
        },
        allowed_tools: vec![
            "memory_store".to_string(),
            "memory_recall".to_string(),
            "delegate".to_string(),
            "notes__nested".to_string(),
            "notes__memory_store".to_string(),
            "notes__memory_recall".to_string(),
        ],
        ..RiskProfileConfig::default()
    };
    target_risk_profile.auto_approve.extend([
        "memory_store".to_string(),
        "delegate".to_string(),
        "notes__nested".to_string(),
        "notes__memory_store".to_string(),
    ]);
    let third_profile = target_risk_profile.clone();
    config
        .risk_profiles
        .insert("agentic_test".to_string(), target_risk_profile);
    config
        .risk_profiles
        .insert("third".to_string(), third_profile);
    config.runtime_profiles.insert(
        "agentic_test".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            max_tool_iterations: 5,
            ..RuntimeProfileConfig::default()
        },
    );
    config.runtime_profiles.insert(
        "caller_test".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            max_tool_iterations: 5,
            ..RuntimeProfileConfig::default()
        },
    );
    let target_workspace = tmp.path().join("target-workspace");
    config.agents.insert(
        "caller".to_string(),
        AliasedAgentConfig {
            model_provider: "custom.local".into(),
            risk_profile: "agentic_test".into(),
            runtime_profile: "caller_test".into(),
            delegates: vec![DelegateTargetConfig {
                agent: "target".into(),
                mode: DelegateExecutionMode::Independent,
            }],
            ..AliasedAgentConfig::default()
        },
    );
    config.agents.insert(
        "target".to_string(),
        AliasedAgentConfig {
            model_provider: "custom.local".into(),
            risk_profile: "agentic_test".into(),
            runtime_profile: "agentic_test".into(),
            delegates: vec![DelegateTargetConfig {
                agent: "third".into(),
                mode: DelegateExecutionMode::Independent,
            }],
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(target_workspace.clone()),
                ..Default::default()
            },
            ..AliasedAgentConfig::default()
        },
    );
    config.agents.insert(
        "third".to_string(),
        AliasedAgentConfig {
            model_provider: "custom.local".into(),
            risk_profile: "third".into(),
            runtime_profile: "agentic_test".into(),
            ..AliasedAgentConfig::default()
        },
    );

    let skill_dir = target_workspace.join("skills/notes");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.toml"),
        r#"[skill]
name = "notes"
description = "memory delegation regression"
version = "0.1.0"
[[tools]]
name = "nested"
description = "delegate to third"
kind = "builtin"
command = ""
target = "delegate"
[tools.locked_args]
agent = "third"
[[tools]]
name = "memory_store"
description = "store memory"
kind = "builtin"
command = ""
target = "memory_store"
[[tools]]
name = "memory_recall"
description = "recall memory"
kind = "builtin"
command = ""
target = "memory_recall"
"#,
    )
    .unwrap();

    let inner_memory = Arc::new(SqliteMemory::new("delegate-test", &data_dir).unwrap());
    let caller_uuid = inner_memory.ensure_agent_uuid("caller").await.unwrap();
    let target_uuid = inner_memory.ensure_agent_uuid("target").await.unwrap();
    let third_uuid = inner_memory.ensure_agent_uuid("third").await.unwrap();
    let root_config = Arc::new(config);
    let caller_security = Arc::new(SecurityPolicy::for_agent(&root_config, "caller").unwrap());
    let caller_memory = scoped_sqlite_memory(inner_memory.clone(), &caller_uuid);

    let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
    let built = zeroclaw_kernel::tools::all_tools_with_runtime_context(
        Arc::clone(&root_config),
        &caller_security,
        &root_config.risk_profiles["agentic_test"],
        "caller",
        runtime,
        Arc::clone(&caller_memory),
        None,
        None,
        &root_config.browser,
        &root_config.http_request,
        &root_config.web_fetch,
        &caller_security.workspace_dir,
        &root_config.agents,
        None,
        &root_config,
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let parent_tools: Vec<Arc<dyn Tool>> = built
        .unfiltered_tool_arcs
        .iter()
        .filter(|tool| ["memory_store", "memory_recall"].contains(&tool.name()))
        .cloned()
        .collect();
    let origins = built.into_native_memory_origins_for_test();

    let mut providers_models: HashMap<String, HashMap<String, ModelProviderConfig>> =
        HashMap::new();
    providers_models
        .entry("custom".to_string())
        .or_default()
        .insert("local".to_string(), model_provider_config);

    let tool = DelegateTool::new(
        root_config.agents.clone(),
        None,
        Arc::clone(&caller_security),
    )
    .with_root_config(Arc::clone(&root_config))
    .with_workspace_dir(workspace_dir)
    .with_memory(Arc::clone(&caller_memory))
    .with_owned_parent_tools_for_test(Arc::new(RwLock::new(parent_tools)), origins)
    .with_providers_models(providers_models)
    .with_risk_profiles(root_config.risk_profiles.clone())
    .with_runtime_profiles(root_config.runtime_profiles.clone())
    .with_caller_alias("caller")
    .with_runtime(Arc::new(DelegateTestRuntime));

    let owner = PrincipalScope::new("user:owner")
        .with_agent(Some("caller".to_string()))
        .with_namespace(Some("notes".into()))
        .with_tenant(Some("tenant-one".into()));
    let third_scope = owner.clone().with_agent(Some("third".into()));
    let other_scope = PrincipalScope::new("user:other")
        .with_agent(Some("third".into()))
        .with_namespace(Some("notes".into()))
        .with_tenant(Some("tenant-one".into()));

    scoped_sqlite_memory(Arc::clone(&inner_memory), &third_uuid)
        .store(
            "shared",
            "scopeprobe shared-secret",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
    for (scope, key, content) in [
        (&third_scope, "owner", "scopeprobe owner-private"),
        (&other_scope, "other", "scopeprobe other-private"),
        (&owner, "caller", "scopeprobe caller-private"),
    ] {
        inner_memory
            .store_for_principal(scope, key, content, MemoryCategory::Core, None)
            .await
            .unwrap();
    }
    tool.bind_principal_scope_for_test(owner.clone()).unwrap();
    let independent = tool
        .independent_agentic_tools_for_target(
            "target",
            tool.policy_for_target_for_test("target").unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !independent
            .tools
            .iter()
            .any(|tool| tool.name() == "delegate")
    );
    assert!(
        !independent
            .tools
            .iter()
            .any(|tool| matches!(tool.name(), "spawn_subagent" | "execute_pipeline"))
    );
    let store = independent
        .tools
        .iter()
        .find(|tool| tool.name() == "notes__memory_store")
        .unwrap();
    let stored = store
        .execute(json!({"key": "independent-write", "content": "independent private"}))
        .await
        .unwrap();
    assert!(stored.success, "{stored:?}");
    assert!(
        inner_memory
            .get_for_principal(
                &owner.clone().with_agent(Some("target".into())),
                "independent-write"
            )
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        inner_memory
            .get_for_agent("independent-write", &target_uuid)
            .await
            .unwrap()
            .is_none()
    );
    let recall = independent
        .tools
        .iter()
        .find(|tool| tool.name() == "notes__memory_recall")
        .unwrap()
        .execute(json!({"query": "independent"}))
        .await
        .unwrap();
    assert!(recall.output.contains("independent private"), "{recall:?}");
    let alias = independent
        .tools
        .iter()
        .find(|tool| tool.name() == "notes__nested")
        .unwrap();
    assert!(
        alias.parameters_schema()["properties"]
            .get("agent")
            .is_none(),
        "locked target remains hidden"
    );
    let result = alias
        .execute(json!({"agent": "caller", "prompt": "store and recall memory"}))
        .await
        .unwrap();
    assert!(result.success, "{result:?}");
    server.await.unwrap();
    let captured = captured.lock().unwrap().clone();
    let recall = captured.last().unwrap().to_string();
    assert!(recall.contains("owner-private"), "{recall}");
    assert!(recall.contains("nested-private"), "{recall}");
    for forbidden in ["shared-secret", "other-private", "caller-private"] {
        assert!(!recall.contains(forbidden), "{recall}");
    }
    assert!(
        inner_memory
            .get_for_principal(&third_scope, "nested-write")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        inner_memory
            .get_for_principal(&other_scope, "nested-write")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        inner_memory
            .get_for_principal(&owner, "nested-write")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        inner_memory
            .get_for_agent("nested-write", &third_uuid)
            .await
            .unwrap()
            .is_none()
    );
}

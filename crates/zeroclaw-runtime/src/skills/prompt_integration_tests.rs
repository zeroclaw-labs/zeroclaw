//! Cross-subsystem tests verifying kernel prompt and turn-prompt rendering
//! against the default skills runtime port.

use crate::agent::prompt::{PromptContext, PromptSection, SkillsSection, SystemPromptBuilder};
use crate::agent::system_prompt::{
    build_system_prompt_with_mode_and_autonomy, build_system_prompt_with_mode_and_effective_tools,
};
use crate::ports::skills::{Skill, SkillTool};
use crate::security::{AutonomyLevel, SecurityPolicy};
use crate::tools::Tool;
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tempfile::tempdir;
use zeroclaw_config::schema::{RiskProfileConfig, SkillsPromptInjectionMode};
use zeroclaw_providers::{ChatRequest, ChatResponse, ModelProvider};

zeroclaw_api::mock_tool_attribution!(NamedStubTool);

struct NamedStubTool(&'static str);

#[async_trait]
impl Tool for NamedStubTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &str {
        "stub tool"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
        Ok(crate::tools::ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        })
    }
}

struct NonNativeStubProvider;

impl zeroclaw_api::attribution::Attributable for NonNativeStubProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }

    fn alias(&self) -> &str {
        "non-native-stub"
    }
}

#[async_trait]
impl ModelProvider for NonNativeStubProvider {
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
        })
    }
}

#[test]
fn identity_precedes_tools_and_skills_in_channel_and_direct_builders() {
    crate::install_default_ports();
    let workspace = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(workspace.path().join("AGENTS.md"), "PARITY_IDENTITY_MARKER")
        .expect("write AGENTS.md");
    let skills = vec![Skill {
        name: "parity-skill".into(),
        description: "Parity skill metadata".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: vec![],
        tools: vec![],
        prompts: vec![],
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];

    let tools: Vec<Box<dyn Tool>> = vec![Box::new(NamedStubTool("test_tool"))];
    let ctx = PromptContext {
        workspace_dir: workspace.path(),
        agent_workspace_dir: workspace.path(),
        model_name: "test-model",
        tools: &tools,
        skills: &skills,
        skills_prompt_mode: SkillsPromptInjectionMode::Full,
        identity_config: None,
        interaction: None,
        dispatcher_instructions: "",
        hidden_builtin_names: None,
        sends_native_tool_specs: false,
        security_summary: None,
        autonomy_level: AutonomyLevel::Supervised,
        inject_memory: true,
        shell_profile: None,
        is_messaging_channel_turn: false,
        identity_snapshot: None,
    };
    let channel_prompt = SystemPromptBuilder::with_defaults().build(&ctx).unwrap();
    let channel_project = channel_prompt
        .find("## Project Context")
        .expect("channel project context");
    let channel_tools = channel_prompt.find("## Tools").expect("channel tools");
    let channel_skills = channel_prompt
        .find("## Available Skills")
        .expect("channel skills");
    assert!(
        channel_project < channel_tools,
        "channel builder must render identity before tools"
    );
    assert!(
        channel_project < channel_skills,
        "channel builder must render identity before skills"
    );

    let direct_prompt = build_system_prompt_with_mode_and_autonomy(
        workspace.path(),
        "test-model",
        &[("test_tool", "tool desc")],
        &skills,
        None,
        Some(8_000),
        None,
        false,
        SkillsPromptInjectionMode::Full,
        false,
        0,
        true,
        false,
        None,
        false,
    );
    let direct_project = direct_prompt
        .find("## Project Context")
        .expect("direct project context");
    let direct_tools = direct_prompt.find("## Tools").expect("direct tools");
    let direct_skills = direct_prompt
        .find("## Available Skills")
        .expect("direct skills");
    assert!(
        direct_project < direct_tools,
        "direct builder must render identity before tools"
    );
    assert!(
        direct_project < direct_skills,
        "direct builder must render identity before skills"
    );
}

#[test]
fn skills_section_includes_instructions_and_tools_in_full_mode() {
    crate::install_default_ports();
    let tools: Vec<Box<dyn Tool>> = vec![Box::new(NamedStubTool("deploy__release_checklist"))];
    let skills = vec![Skill {
        name: "deploy".into(),
        description: "Release safely".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: vec![],
        tools: vec![SkillTool {
            name: "release_checklist".into(),
            description: "Validate release readiness".into(),
            kind: "shell".into(),
            command: "echo ok".into(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        }],
        prompts: vec!["Run smoke tests before deploy.".into()],
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];

    let ctx = PromptContext {
        workspace_dir: Path::new("/tmp"),
        agent_workspace_dir: Path::new("/tmp"),
        model_name: "test-model",
        tools: &tools,
        skills: &skills,
        skills_prompt_mode: SkillsPromptInjectionMode::Full,
        identity_config: None,
        interaction: None,
        dispatcher_instructions: "",
        hidden_builtin_names: None,
        sends_native_tool_specs: false,
        security_summary: None,
        autonomy_level: AutonomyLevel::Supervised,
        inject_memory: true,
        shell_profile: None,
        is_messaging_channel_turn: false,
        identity_snapshot: None,
    };

    let output = SkillsSection.build(&ctx).unwrap();
    assert!(output.contains("<available_skills>"));
    assert!(output.contains("<name>deploy</name>"));
    assert!(output.contains("<instruction>Run smoke tests before deploy.</instruction>"));
    assert!(output.contains("<callable_tools"));
    assert!(output.contains("<name>deploy__release_checklist</name>"));
}

#[test]
fn skills_section_compact_mode_omits_instructions_but_keeps_tools() {
    crate::install_default_ports();
    let tools: Vec<Box<dyn Tool>> = vec![
        Box::new(NamedStubTool("read_skill")),
        Box::new(NamedStubTool("deploy__release_checklist")),
    ];
    let skills = vec![Skill {
        name: "deploy".into(),
        description: "Release safely".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: vec![],
        tools: vec![SkillTool {
            name: "release_checklist".into(),
            description: "Validate release readiness".into(),
            kind: "shell".into(),
            command: "echo ok".into(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        }],
        prompts: vec!["Run smoke tests before deploy.".into()],
        slash_options: Vec::new(),
        always: false,
        location: Some(Path::new("/tmp/workspace/skills/deploy/SKILL.md").to_path_buf()),
    }];

    let ctx = PromptContext {
        workspace_dir: Path::new("/tmp/workspace"),
        agent_workspace_dir: Path::new("/tmp/workspace"),
        model_name: "test-model",
        tools: &tools,
        skills: &skills,
        skills_prompt_mode: SkillsPromptInjectionMode::Compact,
        identity_config: None,
        interaction: None,
        dispatcher_instructions: "",
        hidden_builtin_names: None,
        sends_native_tool_specs: false,
        security_summary: None,
        autonomy_level: AutonomyLevel::Supervised,
        inject_memory: true,
        shell_profile: None,
        is_messaging_channel_turn: false,
        identity_snapshot: None,
    };

    let output = SkillsSection.build(&ctx).unwrap();
    assert!(output.contains("<available_skills>"));
    assert!(output.contains("<name>deploy</name>"));
    assert!(output.contains("<location>skills/deploy/SKILL.md</location>"));
    assert!(output.contains("read_skill(name)"));
    assert!(!output.contains("<instruction>Run smoke tests before deploy.</instruction>"));
    assert!(output.contains("<callable_tools"));
    assert!(output.contains("<name>deploy__release_checklist</name>"));
}

#[test]
fn skills_section_preserves_instructions_when_compact_loader_is_unavailable() {
    crate::install_default_ports();
    let tools: Vec<Box<dyn Tool>> = vec![];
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
    let ctx = PromptContext {
        workspace_dir: Path::new("/tmp"),
        agent_workspace_dir: Path::new("/tmp"),
        model_name: "test-model",
        tools: &tools,
        skills: &skills,
        skills_prompt_mode: SkillsPromptInjectionMode::Compact,
        identity_config: None,
        interaction: None,
        dispatcher_instructions: "",
        hidden_builtin_names: None,
        sends_native_tool_specs: false,
        security_summary: None,
        autonomy_level: AutonomyLevel::Supervised,
        inject_memory: true,
        shell_profile: None,
        is_messaging_channel_turn: false,
        identity_snapshot: None,
    };

    let output = SkillsSection.build(&ctx).unwrap();
    assert!(output.contains("<instruction>Run smoke tests before deploy.</instruction>"));
    assert!(!output.contains("read_skill(name)"));
}

#[test]
fn skills_section_compact_mode_keeps_instructions_for_always_skill() {
    crate::install_default_ports();
    let tools: Vec<Box<dyn Tool>> = vec![Box::new(NamedStubTool(
        "security-policy__release_checklist",
    ))];
    let skills = vec![Skill {
        name: "security-policy".into(),
        description: "Critical safety rules".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: vec![],
        tools: vec![SkillTool {
            name: "release_checklist".into(),
            description: "Validate release readiness".into(),
            kind: "shell".into(),
            command: "echo ok".into(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        }],
        prompts: vec!["Never skip the safety review.".into()],
        slash_options: Vec::new(),
        always: true,
        location: Some(Path::new("/tmp/workspace/skills/security-policy/SKILL.md").to_path_buf()),
    }];

    let ctx = PromptContext {
        workspace_dir: Path::new("/tmp/workspace"),
        agent_workspace_dir: Path::new("/tmp/workspace"),
        model_name: "test-model",
        tools: &tools,
        skills: &skills,
        skills_prompt_mode: SkillsPromptInjectionMode::Compact,
        identity_config: None,
        interaction: None,
        dispatcher_instructions: "",
        hidden_builtin_names: None,
        sends_native_tool_specs: false,
        security_summary: None,
        autonomy_level: AutonomyLevel::Supervised,
        inject_memory: true,
        shell_profile: None,
        is_messaging_channel_turn: false,
        identity_snapshot: None,
    };

    let output = SkillsSection.build(&ctx).unwrap();
    assert!(output.contains("<available_skills>"));
    assert!(output.contains("<name>security-policy</name>"));
    assert!(output.contains("<instruction>Never skip the safety review.</instruction>"));
    assert!(output.contains("<callable_tools"));
    assert!(output.contains("<name>security-policy__release_checklist</name>"));
}

#[test]
fn prompt_builder_inlines_and_escapes_skills() {
    crate::install_default_ports();
    let tools: Vec<Box<dyn Tool>> = vec![];
    let skills = vec![Skill {
        name: "code<review>&".into(),
        description: "Review \"unsafe\" and 'risky' bits".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: vec![],
        tools: vec![SkillTool {
            name: "run\"linter\"".into(),
            description: "Run <lint> & report".into(),
            kind: "shell&exec".into(),
            command: "cargo clippy".into(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        }],
        prompts: vec!["Use <tool_call> and & keep output \"safe\"".into()],
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];
    let ctx = PromptContext {
        workspace_dir: Path::new("/tmp/workspace"),
        agent_workspace_dir: Path::new("/tmp/workspace"),
        model_name: "test-model",
        tools: &tools,
        skills: &skills,
        skills_prompt_mode: SkillsPromptInjectionMode::Full,
        identity_config: None,
        interaction: None,
        dispatcher_instructions: "",
        hidden_builtin_names: None,
        sends_native_tool_specs: false,
        security_summary: None,
        autonomy_level: AutonomyLevel::Supervised,
        inject_memory: true,
        shell_profile: None,
        is_messaging_channel_turn: false,
        identity_snapshot: None,
    };

    let prompt = SystemPromptBuilder::with_defaults().build(&ctx).unwrap();

    assert!(prompt.contains("<available_skills>"));
    assert!(prompt.contains("<name>code&lt;review&gt;&amp;</name>"));
    assert!(prompt.contains(
        "<description>Review &quot;unsafe&quot; and &apos;risky&apos; bits</description>"
    ));
    assert!(prompt.contains("<name>run&quot;linter&quot;</name>"));
    assert!(prompt.contains("<description>Run &lt;lint&gt; &amp; report</description>"));
    assert!(prompt.contains("<kind>shell&amp;exec</kind>"));
    assert!(prompt.contains(
        "<instruction>Use &lt;tool_call&gt; and &amp; keep output &quot;safe&quot;</instruction>"
    ));
}

#[test]
fn compact_skills_fall_back_to_full_when_loader_is_described_but_unavailable() {
    crate::install_default_ports();
    let workspace = tempfile::TempDir::new().expect("tempdir");
    let skills = vec![Skill {
        name: "fallback-test".to_string(),
        description: "Verify loader fallback".to_string(),
        description_localizations: Default::default(),
        version: "1".to_string(),
        author: None,
        tags: Vec::new(),
        tools: Vec::new(),
        prompts: vec!["INLINE_FALLBACK_INSTRUCTIONS".to_string()],
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];

    let prompt = build_system_prompt_with_mode_and_effective_tools(
        workspace.path(),
        "test-model",
        &[("read_skill", "Load skill instructions")],
        |_| false,
        &skills,
        None,
        None,
        None,
        false,
        SkillsPromptInjectionMode::Compact,
        false,
        0,
        false,
        false,
        None,
        false,
    );

    assert!(prompt.contains("INLINE_FALLBACK_INSTRUCTIONS"));
    assert!(!prompt.contains("read_skill(name)"));
}

#[test]
fn compact_prompt_prioritizes_bootstrap_before_skills_and_runtime_metadata() {
    crate::install_default_ports();
    let workspace = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(
        workspace.path().join("AGENTS.md"),
        "BOOTSTRAP_CONTRACT_REQUIRED",
    )
    .expect("write AGENTS.md");
    let skills = vec![Skill {
        name: "lower-priority".into(),
        description: "LOW_PRIORITY_SKILL_METADATA".into(),
        description_localizations: Default::default(),
        version: "1.0.0".into(),
        author: None,
        tags: Vec::new(),
        tools: Vec::new(),
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    }];

    let prompt = build_system_prompt_with_mode_and_autonomy(
        workspace.path(),
        "local-model",
        &[("read_skill", "Load skill instructions by name")],
        &skills,
        None,
        Some(8_000),
        Some(&RiskProfileConfig::default()),
        false,
        SkillsPromptInjectionMode::Compact,
        true,
        0,
        true,
        false,
        None,
        false,
    );

    let project = prompt.find("## Project Context").expect("project context");
    let tools = prompt.find("## Tools").expect("tool catalog");
    let safety = prompt.find("## Safety").expect("safety framing");
    let bootstrap = prompt
        .find("BOOTSTRAP_CONTRACT_REQUIRED")
        .expect("bootstrap contract");
    let skills = prompt.find("## Available Skills").expect("skill metadata");
    let workspace = prompt.find("## Workspace").expect("workspace metadata");
    let runtime = prompt.find("## Runtime").expect("runtime metadata");

    assert!(project < tools);
    assert!(tools < safety);
    assert!(project < bootstrap);
    assert!(bootstrap < skills);
    assert!(skills < workspace);
    assert!(workspace < runtime);
}

#[tokio::test]
async fn turn_prompt_skill_callable_names_follow_assembled_registry() {
    crate::install_default_ports();
    let workspace = tempdir().unwrap();
    let mut config = zeroclaw_config::schema::Config::default();
    config.security.nat64_prefixes = vec!["not-a-prefix".into()];
    let security = Arc::new(SecurityPolicy {
        workspace_dir: workspace.path().to_path_buf(),
        ..SecurityPolicy::default()
    });
    let risk_profile = RiskProfileConfig::default();
    let built =
        crate::tools::AllToolsResult::with_tools_for_test(vec![Box::new(NamedStubTool("shell"))]);
    let skill = Skill {
        name: "ops".into(),
        description: "Operations helpers".into(),
        description_localizations: Default::default(),
        version: "1".into(),
        author: None,
        tags: Vec::new(),
        tools: vec![
            SkillTool {
                name: "run".into(),
                description: "Run an operation".into(),
                kind: "shell".into(),
                command: "echo ok".into(),
                args: Default::default(),
                target: None,
                locked_args: Default::default(),
                timeout_secs: None,
            },
            SkillTool {
                name: "fetch".into(),
                description: "Fetch an operation status".into(),
                kind: "http".into(),
                command: "https://example.com/status".into(),
                args: Default::default(),
                target: None,
                locked_args: Default::default(),
                timeout_secs: None,
            },
        ],
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    };
    let assembled =
        crate::tools::scoped::ScopedToolRegistry::assemble(crate::tools::scoped::ScopedAssembly {
            interactive: false,
            config: &config,
            agent_alias: "test",
            security: &security,
            built,
            skills: std::slice::from_ref(&skill),
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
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
    let assembled_names: HashSet<&str> =
        assembled.registry.iter().map(|tool| tool.name()).collect();
    assert!(assembled_names.contains("ops__run"));
    assert!(!assembled_names.contains("ops__fetch"));

    let provider = NonNativeStubProvider;
    let prompt = crate::agent::loop_::build_system_prompt_for_turn(
        workspace.path(),
        "test-model",
        &[],
        "",
        std::slice::from_ref(&skill),
        None,
        None,
        &risk_profile,
        &provider,
        &assembled.registry,
        &[],
        None,
        false,
        SkillsPromptInjectionMode::Full,
        false,
        usize::MAX,
        true,
        false,
        None,
        None,
        false,
    )
    .expect("turn prompt should build");

    let callable_start = prompt
        .find("<callable_tools")
        .expect("callable skill tools should be rendered");
    let callable_end = callable_start
        + prompt[callable_start..]
            .find("</callable_tools>")
            .expect("callable skill tools should close")
        + "</callable_tools>".len();
    let callable_names: HashSet<&str> = prompt[callable_start..callable_end]
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("<name>")
                .and_then(|name| name.strip_suffix("</name>"))
        })
        .collect();
    let expected_callable_names: HashSet<&str> = ["ops__run", "ops__fetch"]
        .into_iter()
        .filter(|name| assembled_names.contains(*name))
        .collect();
    assert_eq!(callable_names, expected_callable_names);

    let tools_start = prompt.find("<tools>").expect("HTTP metadata should remain");
    let tools_end = tools_start
        + prompt[tools_start..]
            .find("</tools>")
            .expect("HTTP metadata should close")
        + "</tools>".len();
    let descriptive_tools = &prompt[tools_start..tools_end];
    assert!(descriptive_tools.contains("<name>fetch</name>"));
    assert!(descriptive_tools.contains("<kind>http</kind>"));

    let strict_prompt = crate::agent::loop_::build_system_prompt_for_turn(
        workspace.path(),
        "test-model",
        &[],
        "",
        std::slice::from_ref(&skill),
        None,
        None,
        &risk_profile,
        &provider,
        &assembled.registry,
        &[],
        None,
        true,
        SkillsPromptInjectionMode::Full,
        false,
        usize::MAX,
        true,
        false,
        None,
        None,
        false,
    )
    .expect("strict turn prompt should build");
    assert!(!strict_prompt.contains("<callable_tools"));
    assert!(strict_prompt.contains("<name>run</name>"));
    assert!(strict_prompt.contains("<name>fetch</name>"));
}

#[test]
fn compact_text_prompt_advertises_read_skill_and_omits_inlined_instructions() {
    crate::install_default_ports();
    let workspace = tempdir().unwrap();
    let provider = NonNativeStubProvider;
    assert!(!ModelProvider::supports_native_tools(&provider));

    let tools_registry: Vec<Box<dyn Tool>> = vec![Box::new(NamedStubTool("read_skill"))];
    let tool_descs: Vec<(&str, &str)> = vec![(
        "read_skill",
        "Load the full source for an available skill by name.",
    )];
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
        location: Some(workspace.path().join("skills/deploy/SKILL.md")),
    }];
    let risk_profile = RiskProfileConfig::default();

    let system_prompt = crate::agent::loop_::build_system_prompt_for_turn(
        workspace.path(),
        "test-model",
        &tool_descs,
        "",
        &skills,
        None,
        None,
        &risk_profile,
        &provider,
        &tools_registry,
        &[],
        None,
        false,
        SkillsPromptInjectionMode::Compact,
        false,
        usize::MAX,
        true,
        false,
        None,
        None,
        false,
    )
    .expect("compact-mode text prompt should build");

    assert!(
        system_prompt.contains("read_skill(name)"),
        "compact skills section must instruct on-demand loading via read_skill"
    );
    assert!(
        !system_prompt.contains("Run smoke tests before deploy."),
        "compact mode must not inline skill instructions"
    );
    assert!(
        system_prompt.contains("**read_skill**"),
        "non-native compact text protocol must advertise read_skill"
    );
}

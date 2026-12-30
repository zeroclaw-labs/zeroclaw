//! Keep this test in its own process. Registration is intentionally one-shot.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{Config, ExternalRegistry, SkillsPromptInjectionMode};
use zeroclaw_infra::net_guard::Nat64Prefix;
use zeroclaw_runtime::agent::prompt::{PromptContext, PromptSection, SkillsSection};
use zeroclaw_runtime::agent::system_prompt::build_skills_prompt_with_effective_tools;
use zeroclaw_runtime::ports::skills::{
    NoopSkillRuntimePort, PreparedElevatedTool, PreparedSkillEntry, Skill, SkillCreationRequest,
    SkillReviewRequest, SkillRuntimePort, SkillTool, register_skill_port, skill_port,
};
use zeroclaw_runtime::security::{AutonomyLevel, Sandbox};

struct RecordingSkillPort {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SkillRuntimePort for RecordingSkillPort {
    fn load_skills_for_agent(&self, _config: &Config, agent_alias: &str) -> Vec<Skill> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("load_skills_for_agent:{agent_alias}"));
        vec![sample_skill("from-port")]
    }

    fn load_skills_from_workspace(
        &self,
        _workspace_dir: &Path,
        bundle_dirs: &[PathBuf],
    ) -> Vec<Skill> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("load_skills_from_workspace:{}", bundle_dirs.len()));
        vec![sample_skill("workspace-skill")]
    }

    fn skills_require_read_tool(&self, skills: &[Skill], mode: SkillsPromptInjectionMode) -> bool {
        self.calls.lock().unwrap().push(format!(
            "skills_require_read_tool:{}:{mode:?}",
            skills.len()
        ));
        !skills.is_empty() && matches!(mode, SkillsPromptInjectionMode::Compact)
    }

    fn build_read_skill_tool(
        &self,
        _config: Arc<Config>,
        agent_alias: &str,
    ) -> Option<Arc<dyn Tool>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("build_read_skill_tool:{agent_alias}"));
        None
    }

    fn render_skills_prompt(
        &self,
        skills: &[Skill],
        _workspace_dir: &Path,
        mode: SkillsPromptInjectionMode,
        is_tool_available: &dyn Fn(&str) -> bool,
    ) -> String {
        let probe = is_tool_available("shell");
        self.calls.lock().unwrap().push(format!(
            "render_skills_prompt:{}:{mode:?}:{probe}",
            skills.len()
        ));
        format!(
            "<custom_skills_prompt count={} mode={mode:?}>",
            skills.len()
        )
    }

    fn render_missing_skill_install_suggestion(
        &self,
        prompt: &str,
        _installed_skills: &[Skill],
        _installed_runtime_capabilities: &[&str],
        _workspace_dir: &Path,
        _extra_registries: &[ExternalRegistry],
        enabled: bool,
    ) -> Option<String> {
        self.calls.lock().unwrap().push(format!(
            "render_missing_skill_install_suggestion:{enabled}:{prompt}"
        ));
        enabled.then(|| format!("install-suggestion:{prompt}"))
    }

    fn skills_to_tools(
        &self,
        _skills: &[Skill],
        _security: Arc<SecurityPolicy>,
        _unfiltered_registry: &[Arc<dyn Tool>],
        _runtime: Arc<dyn RuntimeAdapter>,
        _sandbox: Arc<dyn Sandbox>,
        _nat64_prefixes: Option<&[Nat64Prefix]>,
    ) -> Vec<Box<dyn Tool>> {
        self.calls.lock().unwrap().push("skills_to_tools".into());
        Vec::new()
    }

    fn prepare_skill_tools(
        &self,
        _skills: &[Skill],
        _security: Arc<SecurityPolicy>,
        _runtime: Arc<dyn RuntimeAdapter>,
        _sandbox: Arc<dyn Sandbox>,
        _nat64_prefixes: Option<&[Nat64Prefix]>,
        _resolve_elevation: &mut dyn FnMut(&str, &SkillTool, &str) -> Option<PreparedSkillEntry>,
    ) -> Vec<PreparedSkillEntry> {
        self.calls
            .lock()
            .unwrap()
            .push("prepare_skill_tools".into());
        Vec::new()
    }

    fn resolve_skill_elevation(
        &self,
        _skill_name: &str,
        _tool: &SkillTool,
        _kind_label: &str,
        _resolve_target: &mut dyn FnMut(&str) -> Option<PreparedSkillEntry>,
    ) -> Option<PreparedSkillEntry> {
        self.calls
            .lock()
            .unwrap()
            .push("resolve_skill_elevation".into());
        None
    }

    fn prepare_elevated_tool(
        &self,
        _skill_name: &str,
        _tool: &SkillTool,
        _locked_args: HashMap<String, String>,
        _target: &dyn Tool,
    ) -> Option<Box<dyn PreparedElevatedTool>> {
        self.calls
            .lock()
            .unwrap()
            .push("prepare_elevated_tool".into());
        None
    }

    async fn maybe_create_skill_from_turn(&self, _request: SkillCreationRequest<'_>) {
        self.calls
            .lock()
            .unwrap()
            .push("maybe_create_skill_from_turn".into());
    }

    async fn maybe_review_skills_after_turn(&self, _request: SkillReviewRequest<'_>) {
        self.calls
            .lock()
            .unwrap()
            .push("maybe_review_skills_after_turn".into());
    }
}

fn sample_skill(name: &str) -> Skill {
    Skill {
        name: name.into(),
        description: "sample".into(),
        description_localizations: BTreeMap::new(),
        version: "0.1.0".into(),
        author: None,
        tags: Vec::new(),
        tools: Vec::new(),
        prompts: Vec::new(),
        slash_options: Vec::new(),
        always: false,
        location: None,
    }
}

#[test]
fn skill_port_registration_is_first_wins_and_routes_kernel_callers() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    assert!(
        register_skill_port(Arc::new(RecordingSkillPort {
            calls: Arc::clone(&calls),
        })),
        "first registration must succeed"
    );
    assert!(
        !register_skill_port(Arc::new(NoopSkillRuntimePort)),
        "a second registration must not replace the first"
    );

    let config = Config::default();
    let skills = skill_port().load_skills_for_agent(&config, "alpha");
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "from-port");

    assert!(skill_port().skills_require_read_tool(&skills, SkillsPromptInjectionMode::Compact));
    assert!(
        skill_port()
            .build_read_skill_tool(Arc::new(config.clone()), "alpha")
            .is_none()
    );

    let rendered = build_skills_prompt_with_effective_tools(
        &skills,
        Path::new("/tmp"),
        SkillsPromptInjectionMode::Compact,
        |name| name == "shell",
    );
    assert_eq!(rendered, "<custom_skills_prompt count=1 mode=Compact>");

    // SkillsSection falls back from Compact to Full when read_skill is absent
    // and still routes rendering through the registered SkillRuntimePort.
    let empty_tools: Vec<Box<dyn Tool>> = Vec::new();
    let ctx = PromptContext {
        workspace_dir: Path::new("/tmp"),
        agent_workspace_dir: Path::new("/tmp"),
        model_name: "test-model",
        tools: &empty_tools,
        hidden_builtin_names: None,
        skills: &skills,
        skills_prompt_mode: SkillsPromptInjectionMode::Compact,
        identity_config: None,
        interaction: None,
        dispatcher_instructions: "",
        sends_native_tool_specs: true,
        security_summary: None,
        autonomy_level: AutonomyLevel::Supervised,
        inject_memory: false,
        shell_profile: None,
        identity_snapshot: None,
    };
    let section_out = SkillsSection.build(&ctx).expect("skills section renders");
    assert_eq!(section_out, "<custom_skills_prompt count=1 mode=Full>");

    // The channel-aware entry point must still reach a port implementing only the original method.
    let suggestion = skill_port().render_install_suggestion_with_channels(
        "need foo",
        &skills,
        &[],
        Path::new("/tmp"),
        &[],
        &|_| false,
    );
    assert_eq!(suggestion.as_deref(), Some("install-suggestion:need foo"));

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "load_skills_for_agent:alpha",
            "skills_require_read_tool:1:Compact",
            "build_read_skill_tool:alpha",
            "render_skills_prompt:1:Compact:true",
            "render_skills_prompt:1:Full:false",
            "render_missing_skill_install_suggestion:true:need foo",
        ]
    );
}

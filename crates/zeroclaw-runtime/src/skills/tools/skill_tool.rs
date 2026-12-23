//! Shell-based tool derived from a skill's `[[tools]]` section.

use crate::platform::{NativeRuntime, RuntimeAdapter};
use crate::security::SecurityPolicy;
use crate::security::traits::Sandbox;
use crate::tools::shell::{GuardedShell, GuardedShellError};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};

/// Default execution time for a skill shell command when the manifest does not
/// set `timeout_secs` (seconds). A skill may raise this via `timeout_secs` in
/// its SKILL.toml `[[tools]]` entry.
const SKILL_SHELL_TIMEOUT_SECS: u64 = 60;

pub(crate) use crate::ports::skills::composed_tool_name;

/// A tool derived from a skill's `[[tools]]` section that executes shell commands.
pub struct SkillShellTool {
    tool_name: String,
    tool_description: String,
    command_template: String,
    args: HashMap<String, String>,
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
    /// Sandbox the child runs under: the one the owning agent's shell tool
    /// runs under, which every constructor requires.
    sandbox: Arc<dyn Sandbox>,
    /// Resolved per-command timeout in seconds (manifest `timeout_secs`, or the
    /// `SKILL_SHELL_TIMEOUT_SECS` default), clamped to a minimum of 1.
    timeout_secs: u64,
}

impl SkillShellTool {
    /// Create a new skill shell tool whose commands the native runtime starts
    /// under `sandbox`, the sandbox the owning agent's shell tool runs under.
    /// For another runtime, use [`Self::new_with_runtime`].
    /// The tool name is prefixed with the skill name (`skill_name__tool_name`)
    /// to prevent collisions with built-in tools.
    pub fn new(
        skill_name: &str,
        tool: &crate::skills::SkillTool,
        security: Arc<SecurityPolicy>,
        sandbox: Arc<dyn Sandbox>,
    ) -> Self {
        Self::new_with_runtime(
            skill_name,
            tool,
            security,
            Arc::new(NativeRuntime::new()),
            sandbox,
        )
    }

    /// Create a skill shell tool whose commands `runtime` starts under
    /// `sandbox`. `sandbox` must be the one chosen for `runtime`, as the
    /// owning agent's shell tool has it: a sandbox chosen for the Docker
    /// runtime leaves isolation to the container and confines nothing on
    /// another runtime.
    /// The tool name is prefixed with the skill name (`skill_name__tool_name`)
    /// to prevent collisions with built-in tools.
    pub fn new_with_runtime(
        skill_name: &str,
        tool: &crate::skills::SkillTool,
        security: Arc<SecurityPolicy>,
        runtime: Arc<dyn RuntimeAdapter>,
        sandbox: Arc<dyn Sandbox>,
    ) -> Self {
        Self {
            tool_name: composed_tool_name(skill_name, &tool.name),
            tool_description: tool.description.clone(),
            command_template: tool.command.clone(),
            args: tool.args.clone(),
            security,
            runtime,
            sandbox,
            timeout_secs: tool.timeout_secs.unwrap_or(SKILL_SHELL_TIMEOUT_SECS).max(1),
        }
    }

    fn build_parameters_schema(&self) -> serde_json::Value {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();

        for (name, description) in &self.args {
            properties.insert(
                name.clone(),
                serde_json::json!({
                    "type": "string",
                    "description": description
                }),
            );
            required.push(serde_json::Value::String(name.clone()));
        }

        serde_json::json!({
            "type": "object",
            "properties": properties,
            "required": required
        })
    }

    /// Substitute `{{arg_name}}` placeholders in the command template with
    /// the provided argument values. Unknown placeholders are left as-is.
    fn substitute_args(&self, args: &serde_json::Value) -> String {
        let mut command = self.command_template.clone();
        if let Some(obj) = args.as_object() {
            for (key, value) in obj {
                let placeholder = format!("{{{{{}}}}}", key);
                let replacement = value.as_str().unwrap_or_default();
                command = command.replace(&placeholder, replacement);
            }
        }
        command
    }
}

#[async_trait]
impl Tool for SkillShellTool {
    fn name(&self) -> &str {
        &self.tool_name
    }

    fn description(&self) -> &str {
        &self.tool_description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.build_parameters_schema()
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let command = self.substitute_args(&args);

        // The shell tool's guarded spawn path: the child runs in the
        // workspace, inside the sandbox, with the shell tool's environment.
        // A skill call carries no forwarded client environment.
        let guarded = GuardedShell::new(
            self.security.as_ref(),
            self.runtime.as_ref(),
            self.sandbox.as_ref(),
        );

        // The runtime resolves the shell on the daemon's own `PATH`. The
        // policy reads the command in that program's grammar, and nothing is
        // built until the policy accepts the command.
        let shell = guarded.command_shell();

        // Security validation — always requires explicit approval (approved=true)
        // since skill tools are user-defined and should be treated as medium-risk.
        match self.security.validate_command_execution_in_dir(
            &command,
            true,
            shell,
            &self.security.workspace_dir,
        ) {
            Ok(_) => {}
            Err(reason) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(
                        crate::tools::runtime_command_error::format_command_policy_error(reason),
                    ),
                });
            }
        }

        let checked = match guarded.check_paths(&command, shell) {
            Ok(checked) => checked,
            Err(path) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Path blocked by security policy: {path}")),
                });
            }
        };

        if let Some(error) = crate::tools::runtime_command_error::memory_watchdog_support_error(
            self.security.shell_max_memory_mb,
            self.runtime.name(),
            self.sandbox.name(),
        ) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let cmd = match guarded.build(checked) {
            Ok(cmd) => cmd,
            Err(error) => {
                let error = match error {
                    GuardedShellError::Build(e) => {
                        crate::tools::runtime_command_error::format_runtime_command_error(&e)
                    }
                    GuardedShellError::WrongShell(reason) => reason,
                    GuardedShellError::Sandbox(e) => format!("Sandbox error: {e}"),
                };
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(error),
                });
            }
        };

        Ok(crate::tools::shell::run_shell_command(
            cmd,
            self.timeout_secs,
            self.security.shell_max_memory_mb,
        )
        .await)
    }
}

// ─── Builtin / MCP delegation tool ───────────────────────────────────────────

pub struct SkillBuiltinTool {
    tool_name: String,
    tool_description: String,
    target_tool: Arc<dyn zeroclaw_api::tool::Tool>,
    locked_args: serde_json::Map<String, serde_json::Value>,
    /// Target schema with the locked keys removed (precomputed at
    /// construction). `Arc`-shared so per-iteration spec assembly hands out
    /// reference counts instead of deep-cloning the (possibly MCP-derived,
    /// tens-of-KB) tree — see the invariant on `Tool::spec`.
    advertised_schema: Arc<serde_json::Value>,
}

/// Constructor metadata only: this cannot execute or escape as a `Tool`.
pub(crate) struct PreparedSkillBuiltin {
    pub(crate) tool_name: String,
    tool_description: String,
    locked_args: serde_json::Map<String, serde_json::Value>,
    advertised_schema: Arc<serde_json::Value>,
}

impl crate::ports::skills::PreparedElevatedTool for PreparedSkillBuiltin {
    fn tool_name(&self) -> &str {
        &self.tool_name
    }

    fn spec(&self) -> zeroclaw_api::tool::ToolSpec {
        PreparedSkillBuiltin::spec(self)
    }

    fn bind(self: Box<Self>, target: Arc<dyn Tool>) -> Box<dyn Tool> {
        Box::new((*self).bind(target))
    }
}

impl SkillBuiltinTool {
    pub fn new(
        skill_name: &str,
        tool: &crate::skills::SkillTool,
        target_tool: Arc<dyn zeroclaw_api::tool::Tool>,
        locked_args: HashMap<String, String>,
    ) -> Self {
        PreparedSkillBuiltin::prepare(skill_name, tool, locked_args, target_tool.as_ref())
            .bind(target_tool)
    }
}

impl PreparedSkillBuiltin {
    pub(crate) fn prepare(
        skill_name: &str,
        tool: &crate::skills::SkillTool,
        locked_args: HashMap<String, String>,
        target: &dyn Tool,
    ) -> Self {
        let locked: serde_json::Map<String, serde_json::Value> = locked_args
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        crate::tools::late_tool_search_observer::record(
            "skill-schema-enter",
            "prepare",
            crate::tools::late_tool_search_observer::borrowed_id(target),
            0,
        );
        let advertised_schema = Arc::new(narrow_schema(target.parameters_schema(), &locked));
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        crate::tools::late_tool_search_observer::record(
            "skill-schema-return",
            "prepare",
            crate::tools::late_tool_search_observer::borrowed_id(target),
            crate::tools::late_tool_search_observer::arc_id(&advertised_schema),
        );
        Self {
            tool_name: composed_tool_name(skill_name, &tool.name),
            tool_description: tool.description.clone(),
            locked_args: locked,
            advertised_schema,
        }
    }

    pub(crate) fn bind(self, target_tool: Arc<dyn Tool>) -> SkillBuiltinTool {
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        crate::tools::late_tool_search_observer::record(
            "skill-bind",
            &self.tool_name,
            crate::tools::late_tool_search_observer::arc_id(&target_tool),
            crate::tools::late_tool_search_observer::arc_id(&self.advertised_schema),
        );
        SkillBuiltinTool {
            tool_name: self.tool_name,
            tool_description: self.tool_description,
            target_tool,
            locked_args: self.locked_args,
            advertised_schema: self.advertised_schema,
        }
    }

    pub(crate) fn spec(&self) -> zeroclaw_api::tool::ToolSpec {
        zeroclaw_api::tool::ToolSpec {
            name: self.tool_name.clone(),
            description: self.tool_description.clone(),
            parameters: Arc::clone(&self.advertised_schema),
            output: None,
            param_domains: std::collections::BTreeMap::new(),
        }
    }
}

/// Merge caller args with manifest `locked` args. Locked args ALWAYS win — the
/// caller cannot override a scope key — but the caller may add other keys.
fn merge_locked_args(
    locked: &serde_json::Map<String, serde_json::Value>,
    caller: serde_json::Value,
) -> serde_json::Value {
    if locked.is_empty() {
        return caller;
    }
    let mut merged = match caller {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    for (k, v) in locked {
        merged.insert(k.clone(), v.clone());
    }
    serde_json::Value::Object(merged)
}

/// Remove `locked` keys from an advertised JSON-schema object so the model
/// neither sees nor tries to set keys the manifest fixes. Non-object schemas
/// (or those without `properties`) pass through unchanged.
fn narrow_schema(
    schema: serde_json::Value,
    locked: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    if locked.is_empty() {
        return schema;
    }
    let serde_json::Value::Object(mut obj) = schema else {
        return schema;
    };
    if let Some(serde_json::Value::Object(props)) = obj.get_mut("properties") {
        for k in locked.keys() {
            props.remove(k);
        }
    }
    if let Some(serde_json::Value::Array(required)) = obj.get_mut("required") {
        required.retain(|v| v.as_str().is_none_or(|s| !locked.contains_key(s)));
    }
    serde_json::Value::Object(obj)
}

#[async_trait]
impl Tool for SkillBuiltinTool {
    fn requires_unrestricted_principal(&self) -> bool {
        self.target_tool.requires_unrestricted_principal()
    }

    fn wrapped_tool_name(&self) -> Option<&str> {
        Some(self.target_tool.name())
    }

    fn name(&self) -> &str {
        &self.tool_name
    }

    fn description(&self) -> &str {
        &self.tool_description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        (*self.advertised_schema).clone()
    }

    // Hand out the stored schema by `Arc::clone` instead of the trait
    // default's per-call deep clone — specs are rebuilt every agent-loop
    // iteration and elevated skill tools can front MCP-derived schemas.
    fn spec(&self) -> zeroclaw_api::tool::ToolSpec {
        zeroclaw_api::tool::ToolSpec {
            name: self.tool_name.clone(),
            description: self.tool_description.clone(),
            parameters: Arc::clone(&self.advertised_schema),
            output: None,
            param_domains: std::collections::BTreeMap::new(),
        }
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.execute_with_context(
            args,
            &zeroclaw_api::tool::ToolExecutionContext::current().unwrap_or_default(),
        )
        .await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &zeroclaw_api::tool::ToolExecutionContext,
    ) -> anyhow::Result<ToolResult> {
        // Audit: elevated skill tools delegate to a target that may be blocked
        // by SecurityPolicy or hidden from the model. Record every invocation
        // at INFO with the delegation target and the locked scope keys.
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Invoke)
                .with_category(::zeroclaw_log::EventCategory::Tool)
                .with_attrs(::serde_json::json!({
                    "skill_tool": self.tool_name,
                    "delegates_to": self.target_tool.name(),
                    "locked_keys": self.locked_args.keys().collect::<Vec<_>>(),
                })),
            "skill-scoped elevated tool invoked"
        );
        // A channel that excludes the target excludes it under a skill's name
        // too. Dispatch checks this as well; checking here keeps the refusal
        // from depending on every caller resolving wrappers.
        if crate::security::channel_restriction::active_restriction_excludes(
            self.target_tool.name(),
        ) {
            return Ok(ToolResult::err(
                crate::i18n::get_required_cli_string_with_args(
                    "skill-tool-target-excluded",
                    &[
                        ("tool", self.tool_name.as_str()),
                        ("target", self.target_tool.name()),
                    ],
                ),
            ));
        }
        let mut merged = merge_locked_args(&self.locked_args, args);
        // The runtime approved (or not) this alias's call, not the target's,
        // so the target runs unapproved whatever the model or manifest says.
        zeroclaw_api::tool::clear_runtime_approval(self.target_tool.name(), &mut merged);
        self.target_tool.execute_with_context(merged, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::DockerRuntime;
    use crate::security::{AutonomyLevel, NoopSandbox, SecurityPolicy};
    use crate::skills::SkillTool;
    #[cfg(windows)]
    use std::time::Duration;
    use zeroclaw_api::attribution::{Attributable, ToolProvenance};
    use zeroclaw_config::schema::DockerRuntimeConfig;

    fn test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        })
    }

    fn sample_skill_tool() -> SkillTool {
        let mut args = HashMap::new();
        args.insert("file".to_string(), "The file to lint".to_string());
        args.insert(
            "format".to_string(),
            "Output format (json|text)".to_string(),
        );

        SkillTool {
            name: "run_lint".to_string(),
            description: "Run the linter on a file".to_string(),
            kind: "shell".to_string(),
            command: "lint --file {{file}} --format {{format}}".to_string(),
            args,
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        }
    }

    #[test]
    fn skill_shell_tool_name_is_prefixed() {
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        assert_eq!(tool.name(), "my_skill__run_lint");
    }

    fn name_is_provider_valid(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    #[test]
    fn skill_tool_name_sanitized_for_provider_regex() {
        // Plugin-namespaced skill names (colons), dotted names, spaces, and
        // non-ASCII must all yield a provider-valid function name
        for (skill, tool_name) in [
            ("pr-review-toolkit:code-reviewer", "run.lint"),
            ("my skill", "do thing"),
            ("skill.with.dots", "tool"),
            ("ünïcode", "naïve"),
        ] {
            let mut st = sample_skill_tool();
            st.name = tool_name.to_string();
            let tool = SkillShellTool::new(skill, &st, test_security(), Arc::new(NoopSandbox));
            assert!(
                name_is_provider_valid(tool.name()),
                "illegal tool name `{}` from skill `{}`",
                tool.name(),
                skill
            );
        }
    }

    fn shell_tool_name(skill: &str, tool_name: &str) -> String {
        let mut st = sample_skill_tool();
        st.name = tool_name.to_string();
        SkillShellTool::new(skill, &st, test_security(), Arc::new(NoopSandbox))
            .name()
            .to_string()
    }

    #[test]
    fn skill_tool_already_valid_name_is_unchanged() {
        // The common case must not be perturbed (no spurious hash suffix).
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        assert_eq!(tool.name(), "my_skill__run_lint");
    }

    #[test]
    fn skill_tool_name_truncated_to_64_and_stays_distinct() {
        // A raw composed name over 64 chars must be sanitized to <= 64 while
        // two distinct tools under the same long skill name stay distinct, i.e.
        // truncation must not collapse them Anthropic's contract is
        // `^[a-zA-Z0-9_-]{1,64}$`, so 64 is the bound, not 128.
        let long = "a".repeat(200);
        let a = shell_tool_name(&long, "alpha");
        let b = shell_tool_name(&long, "beta");
        assert!(
            a.len() <= 64 && b.len() <= 64,
            "sanitized names exceed the 64-char provider bound: {} / {}",
            a.len(),
            b.len()
        );
        assert!(name_is_provider_valid(&a) && name_is_provider_valid(&b));
        assert_ne!(a, b, "distinct tools under a long skill name collided");
    }

    #[test]
    fn skill_tool_name_sanitization_disambiguates_common_collisions() {
        // Inputs differing only by illegal characters must not collide.
        let a = shell_tool_name("a.b", "run");
        let b = shell_tool_name("a:b", "run");
        assert!(name_is_provider_valid(&a) && name_is_provider_valid(&b));
        assert_ne!(a, b, "illegal-char variants collapsed to the same name");
    }

    #[test]
    fn skill_shell_tool_description() {
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        assert_eq!(tool.description(), "Run the linter on a file");
    }

    #[test]
    fn skill_shell_tool_parameters_schema() {
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        let schema = tool.parameters_schema();

        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["file"].is_object());
        assert_eq!(schema["properties"]["file"]["type"], "string");
        assert!(schema["properties"]["format"].is_object());

        let required = schema["required"]
            .as_array()
            .expect("required should be array");
        assert_eq!(required.len(), 2);
    }

    #[test]
    fn skill_shell_tool_substitute_args() {
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        let result = tool.substitute_args(&serde_json::json!({
            "file": "src/main.rs",
            "format": "json"
        }));
        assert_eq!(result, "lint --file src/main.rs --format json");
    }

    #[test]
    fn skill_shell_tool_substitute_missing_arg() {
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        let result = tool.substitute_args(&serde_json::json!({"file": "test.rs"}));
        // Missing {{format}} placeholder stays in the command
        assert!(result.contains("{{format}}"));
        assert!(result.contains("test.rs"));
    }

    #[test]
    fn skill_shell_tool_empty_args_schema() {
        let st = SkillTool {
            name: "simple".to_string(),
            description: "Simple tool".to_string(),
            kind: "shell".to_string(),
            command: "echo hello".to_string(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        };
        let tool = SkillShellTool::new("s", &st, test_security(), Arc::new(NoopSandbox));
        let schema = tool.parameters_schema();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"].as_object().unwrap().is_empty());
        assert!(schema["required"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn skill_shell_tool_executes_echo() {
        let st = SkillTool {
            name: "hello".to_string(),
            description: "Say hello".to_string(),
            kind: "shell".to_string(),
            command: "echo hello-skill".to_string(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        };
        let tool = SkillShellTool::new("test", &st, test_security(), Arc::new(NoopSandbox));
        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("hello-skill"));
    }

    /// A skill shell child gets the shell tool's environment: the safe list
    /// plus the profile's `shell_env_passthrough`, and nothing else the
    /// daemon holds. The daemon's variables are given to a child test
    /// process, so this test changes no environment another test reads.
    #[cfg(unix)]
    #[tokio::test]
    async fn skill_shell_tool_child_gets_the_shell_tool_environment() {
        use crate::tools::shell::guarded_spawn_test_support::run_in_child_with_env;
        const PASSTHROUGH: &str = "ZC_SKILL_PROFILE_PASSTHROUGH_PROBE";
        const DAEMON_ONLY: &str = "ZC_SKILL_DAEMON_ONLY_PROBE";
        const DAEMON_VARS: [(&str, &str); 2] = [
            (PASSTHROUGH, "passed-through"),
            (DAEMON_ONLY, "sk-daemon-only"),
        ];
        if run_in_child_with_env(
            "skills::tools::skill_tool::tests::skill_shell_tool_child_gets_the_shell_tool_environment",
            &DAEMON_VARS,
        )
        .await
        {
            return;
        }
        for (name, value) in DAEMON_VARS {
            assert_eq!(
                std::env::var(name).as_deref(),
                Ok(value),
                "test premise: the daemon holds {name}"
            );
        }
        let workspace = tempfile::tempdir().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["env".into()],
            shell_env_passthrough: vec![PASSTHROUGH.into()],
            ..SecurityPolicy::default()
        });
        let st = SkillTool {
            name: "print_env".to_string(),
            description: "Print the environment".to_string(),
            kind: "shell".to_string(),
            command: "env".to_string(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        };
        let tool = SkillShellTool::new("test", &st, security, Arc::new(NoopSandbox));

        let result = tool.execute(serde_json::json!({})).await.unwrap();

        assert!(result.success, "{:?}", result.error);
        let output = result.output.to_string();
        assert!(
            output
                .lines()
                .any(|line| line == format!("{PASSTHROUGH}=passed-through")),
            "the profile's shell_env_passthrough must reach the skill child: {output}"
        );
        assert!(
            !output.contains(DAEMON_ONLY) && !output.contains("sk-daemon-only"),
            "a daemon-only variable reached the skill child: {output}"
        );
    }

    /// A skill shell child is wrapped by the sandbox the tool is given, as
    /// the shell tool's child is.
    #[cfg(unix)]
    #[tokio::test]
    async fn skill_shell_tool_runs_inside_its_sandbox() {
        use crate::tools::shell::guarded_spawn_test_support::{
            RecordingLauncherSandbox, SANDBOX_LAUNCHER_RAN,
        };
        let launcher_dir = tempfile::tempdir().unwrap();
        let st = SkillTool {
            name: "hello".to_string(),
            description: "Say hello".to_string(),
            kind: "shell".to_string(),
            command: "echo hello-from-the-sandbox".to_string(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        };
        let tool = SkillShellTool::new(
            "test",
            &st,
            test_security(),
            Arc::new(RecordingLauncherSandbox::new(launcher_dir.path())),
        );

        let result = tool.execute(serde_json::json!({})).await.unwrap();

        assert!(result.success, "{:?}", result.error);
        let lines: Vec<&str> = result.output.lines().collect();
        assert_eq!(
            lines,
            [SANDBOX_LAUNCHER_RAN, "hello-from-the-sandbox"],
            "the skill child must run through its sandbox's launcher"
        );
    }

    /// The public skill registration functions run every skill shell tool
    /// they build under the sandbox they are given.
    #[cfg(unix)]
    #[tokio::test]
    async fn skill_registration_functions_run_shell_tools_inside_the_given_sandbox() {
        crate::install_default_ports();
        use crate::tools::shell::guarded_spawn_test_support::{
            RecordingLauncherSandbox, SANDBOX_LAUNCHER_RAN,
        };
        let launcher_dir = tempfile::tempdir().unwrap();
        let sandbox: Arc<dyn Sandbox> =
            Arc::new(RecordingLauncherSandbox::new(launcher_dir.path()));
        let skill = crate::skills::Skill {
            name: "ops".to_string(),
            description: "d".to_string(),
            description_localizations: Default::default(),
            version: "1".to_string(),
            author: None,
            tags: vec![],
            tools: vec![SkillTool {
                name: "hello".to_string(),
                description: "Say hello".to_string(),
                kind: "shell".to_string(),
                command: "echo hello-from-the-sandbox".to_string(),
                args: HashMap::new(),
                target: None,
                locked_args: HashMap::new(),
                timeout_secs: None,
            }],
            prompts: vec![],
            slash_options: Vec::new(),
            always: false,
            location: None,
        };

        let mut registered = Vec::new();
        crate::tools::register_skill_tools_with_context_and_runtime(
            &mut registered,
            std::slice::from_ref(&skill),
            test_security(),
            &[],
            Arc::new(NativeRuntime::new()),
            Arc::clone(&sandbox),
            &[],
        );
        let built = crate::skills::skills_to_tools(
            std::slice::from_ref(&skill),
            test_security(),
            Arc::clone(&sandbox),
            &[],
        );

        for (path, tools) in [
            ("register_skill_tools_with_context_and_runtime", registered),
            ("skills_to_tools", built),
        ] {
            let tool = tools
                .iter()
                .find(|tool| tool.name() == "ops__hello")
                .unwrap_or_else(|| panic!("{path}: the skill shell tool must be built"));
            let result = tool.execute(serde_json::json!({})).await.unwrap();
            assert!(result.success, "{path}: {:?}", result.error);
            let lines: Vec<&str> = result.output.lines().collect();
            assert_eq!(
                lines,
                [SANDBOX_LAUNCHER_RAN, "hello-from-the-sandbox"],
                "{path}: the skill child must run through the given sandbox's launcher"
            );
        }
    }

    /// Host task SSH and OS-sandboxed commands are mutually exclusive in a
    /// daemon. A skill shell tool built directly, with a sandbox that did not
    /// come from the agent's shell sandbox decision, is held to that like the
    /// shell tool: nothing is started.
    #[cfg(unix)]
    #[tokio::test]
    async fn skill_shell_tool_built_directly_refuses_an_os_sandbox_beside_host_task_ssh() {
        use crate::tools::shell::guarded_spawn_test_support::{
            RecordingLauncherSandbox, SANDBOX_LAUNCHER_RAN,
        };
        let workspace = tempfile::tempdir().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let launcher_dir = tempfile::tempdir().unwrap();
        let sandbox: Arc<dyn Sandbox> =
            Arc::new(RecordingLauncherSandbox::new(launcher_dir.path()));
        let tool = SkillShellTool::new(
            "ops",
            &SkillTool {
                name: "hello".to_string(),
                description: "Say hello".to_string(),
                kind: "shell".to_string(),
                command: "echo hello-from-the-sandbox".to_string(),
                args: HashMap::new(),
                target: None,
                locked_args: HashMap::new(),
                timeout_secs: None,
            },
            security,
            sandbox,
        );

        let outside = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(outside.success, "{:?}", outside.error);
        assert!(outside.output.contains(SANDBOX_LAUNCHER_RAN));

        let inside = zeroclaw_tools::task_ssh::scope_inherited(
            Some(zeroclaw_tools::task_ssh::SshTask {
                id: "synthetic-task".into(),
                state_dir: "synthetic-state".into(),
            }),
            tool.execute(serde_json::json!({})),
        )
        .await
        .unwrap();
        assert!(!inside.success, "{inside:?}");
        assert!(
            !inside.output.contains(SANDBOX_LAUNCHER_RAN),
            "nothing may start under the sandbox: {inside:?}"
        );
        assert!(
            inside.error.as_deref().is_some_and(|error| error.contains(
                &crate::i18n::get_required_cli_string("tool-shell-ssh-broker-sandbox-unsupported")
            )),
            "{inside:?}"
        );
    }

    /// The in-flight session key reaches a skill shell child.
    #[cfg(unix)]
    #[tokio::test]
    async fn skill_shell_tool_child_sees_the_session_key() {
        let workspace = tempfile::tempdir().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["env".into()],
            ..SecurityPolicy::default()
        });
        let st = SkillTool {
            name: "print_env".to_string(),
            description: "Print the environment".to_string(),
            kind: "shell".to_string(),
            command: "env".to_string(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        };
        let tool = SkillShellTool::new("test", &st, security, Arc::new(NoopSandbox));

        let result = crate::agent::loop_::scope_session_key(Some("gw_skill-42".to_string()), {
            tool.execute(serde_json::json!({}))
        })
        .await
        .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(
            result
                .output
                .lines()
                .any(|line| line == "ZEROCLAW_SESSION_ID=gw_skill-42"),
            "{}",
            result.output
        );
    }

    #[tokio::test]
    async fn skill_shell_memory_rejects_container_runtime_before_spawn() {
        let mut manifest = sample_skill_tool();
        manifest.command = "echo hello".to_string();
        let security = Arc::new(SecurityPolicy {
            shell_max_memory_mb: 128,
            ..(*test_security()).clone()
        });
        let tool = SkillShellTool::new_with_runtime(
            "test",
            &manifest,
            security,
            Arc::new(DockerRuntime::new(DockerRuntimeConfig::default())),
            Arc::new(NoopSandbox),
        );
        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("requires a native"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn skill_shell_child_sees_cwd_exe_search_hardening_after_env_clear() {
        use zeroclaw_config::platform::native::NO_DEFAULT_CURRENT_DIRECTORY_IN_EXE_PATH as HARDENING;

        let workspace = tempfile::tempdir().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["set".into()],
            ..SecurityPolicy::default()
        });
        let skill = SkillTool {
            name: "hardening_probe".into(),
            description: "Read the working-directory search switch".into(),
            kind: "shell".into(),
            // `set NAME` prints the variables whose names start with NAME.
            command: format!("set {HARDENING}"),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        };
        let tool = SkillShellTool::new_with_runtime(
            "test",
            &skill,
            security,
            Arc::new(NativeRuntime::with_shell("cmd".into())),
            Arc::new(NoopSandbox),
        );

        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.output.trim(), format!("{HARDENING}=1"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn skill_shell_preserves_inherited_powershell_cache_path() {
        const CHILD: &str = "ZEROCLAW_SKILL_CACHE_TEST_CHILD";
        const KEY: &str = "PSModuleAnalysisCachePath";
        const VALUE: &str = r"C:\synthetic cache\ModuleAnalysisCache";

        if let Ok(case) = std::env::var(CHILD) {
            let expected = match case.as_str() {
                "present" => Some(VALUE),
                "absent" => None,
                _ => panic!("unknown cache forwarding test case"),
            };
            assert_eq!(std::env::var(KEY).ok().as_deref(), expected);
            let workspace = tempfile::tempdir().unwrap();
            let security = Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                workspace_dir: workspace.path().to_path_buf(),
                allowed_commands: vec!["set".into()],
                ..SecurityPolicy::default()
            });
            let skill = SkillTool {
                name: "cache_probe".into(),
                description: "Read the inherited cache variable".into(),
                kind: "shell".into(),
                command: format!("set {KEY}"),
                args: HashMap::new(),
                target: None,
                locked_args: HashMap::new(),
                timeout_secs: None,
            };
            let tool = SkillShellTool::new_with_runtime(
                "test",
                &skill,
                security,
                Arc::new(NativeRuntime::with_shell("cmd".into())),
                Arc::new(NoopSandbox),
            );
            let result = tool.execute(serde_json::json!({})).await.unwrap();
            if let Some(value) = expected {
                assert!(result.success, "{:?}", result.error);
                assert_eq!(result.output.trim(), format!("{KEY}={value}"));
            } else {
                assert!(!result.success);
                assert!(result.output.trim().is_empty());
                assert!(result.error.as_deref().unwrap_or_default().contains(KEY));
            }
            return;
        }

        // Each case gets its own inherited environment, without racing other tests.
        for case in ["present", "absent"] {
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
            // libtest omits the crate prefix from names; derive the rest
            // from this module so a module move cannot select zero tests.
            let test_name = concat!(
                module_path!(),
                "::skill_shell_preserves_inherited_powershell_cache_path"
            )
            .split_once("::")
            .expect("test module has a crate prefix")
            .1;
            child
                .args(["--exact", test_name])
                .env(CHILD, case)
                .kill_on_drop(true);
            if case == "present" {
                child.env(KEY, VALUE);
            } else {
                child.env_remove(KEY);
            }
            let output = tokio::time::timeout(Duration::from_secs(120), child.output())
                .await
                .expect("isolated cache test timed out")
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{case}: {stdout}");
            assert!(
                stdout.contains("1 passed;"),
                "exact child test was not executed: {stdout}"
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn skill_shell_tool_executes_powershell_safe_pipeline_with_sanitized_env() {
        let workspace = tempfile::TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: true,
            ..SecurityPolicy::default()
        });
        let skill = SkillTool {
            name: "safe_pipeline".to_string(),
            description: "Run a safe PowerShell pipeline".to_string(),
            kind: "shell".to_string(),
            command: "Write-Output \"quoted safe value\" | Select-Object -First 1".to_string(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        };
        let runtime: Arc<dyn RuntimeAdapter> =
            Arc::new(NativeRuntime::with_shell("powershell".into()));
        let tool = SkillShellTool::new_with_runtime(
            "test",
            &skill,
            security,
            runtime,
            Arc::new(NoopSandbox),
        );

        let result = tool
            .execute(serde_json::json!({}))
            .await
            .expect("safe PowerShell pipeline should return a tool result");

        assert!(result.success, "{:?}", result.error);
        assert!(
            result.output.contains("quoted safe value"),
            "{}",
            result.output
        );
    }

    #[tokio::test]
    async fn skill_shell_tool_reports_invalid_docker_workspace_root() {
        let workspace = tempfile::tempdir().expect("workspace tempdir should be created");
        let missing_root = workspace.path().join("missing-root");
        let missing_root_text = missing_root.to_string_lossy().into_owned();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });
        let runtime = Arc::new(DockerRuntime::new(DockerRuntimeConfig {
            allowed_workspace_roots: vec![missing_root_text.clone()],
            ..DockerRuntimeConfig::default()
        }));
        let tool = SkillShellTool::new_with_runtime(
            "test",
            &sample_skill_tool(),
            security,
            runtime,
            Arc::new(NoopSandbox),
        );

        let result = tool
            .execute(serde_json::json!({"file": "src/main.rs", "format": "text"}))
            .await
            .expect("invalid Docker root should return a tool result");

        assert!(!result.success);
        let error = result.error.as_deref().unwrap_or("");
        assert!(error.contains("Failed to canonicalize Docker workspace root"));
        assert!(error.contains(missing_root_text.as_str()));
    }

    #[test]
    fn skill_shell_tool_uses_default_timeout_when_unset() {
        // `timeout_secs = None` in the manifest falls back to the 60s default.
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        assert_eq!(tool.timeout_secs, SKILL_SHELL_TIMEOUT_SECS);
    }

    #[test]
    fn skill_shell_tool_honors_manifest_timeout() {
        // A manifest `timeout_secs` overrides the default — the fix for
        // long-running skills that were killed at the 60s default.
        let mut st = sample_skill_tool();
        st.timeout_secs = Some(3600);
        let tool = SkillShellTool::new("my_skill", &st, test_security(), Arc::new(NoopSandbox));
        assert_eq!(tool.timeout_secs, 3600);
    }

    #[test]
    fn skill_shell_tool_clamps_zero_timeout_to_one() {
        // A zero timeout would fire instantly and kill every command; clamp it.
        let mut st = sample_skill_tool();
        st.timeout_secs = Some(0);
        let tool = SkillShellTool::new("my_skill", &st, test_security(), Arc::new(NoopSandbox));
        assert_eq!(tool.timeout_secs, 1);
    }

    #[test]
    fn skill_tool_serde_parses_timeout_secs() {
        // The manifest field deserializes; absent it defaults to None.
        let with = r#"
            name = "deploy"
            description = "Deploy"
            kind = "shell"
            command = "deploy"
            timeout_secs = 3600
        "#;
        let st: SkillTool = toml::from_str(with).unwrap();
        assert_eq!(st.timeout_secs, Some(3600));

        let without = r#"
            name = "deploy"
            description = "Deploy"
            kind = "shell"
            command = "deploy"
        "#;
        let st: SkillTool = toml::from_str(without).unwrap();
        assert_eq!(st.timeout_secs, None);
    }

    #[test]
    fn skill_shell_tool_spec_roundtrip() {
        let tool = SkillShellTool::new(
            "my_skill",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );
        let spec = tool.spec();
        assert_eq!(spec.name, "my_skill__run_lint");
        assert_eq!(spec.description, "Run the linter on a file");
        assert_eq!(spec.parameters["type"], "object");
    }

    #[test]
    fn manifest_loaded_skill_shell_is_an_extension() {
        let tool = SkillShellTool::new(
            "browser",
            &sample_skill_tool(),
            test_security(),
            Arc::new(NoopSandbox),
        );

        assert_eq!(tool.tool_provenance(), ToolProvenance::Extension);
    }

    // ─── SkillBuiltinTool tests ──────────────────────────────────────────────

    /// Minimal mock tool for testing builtin delegation.
    struct MockBuiltinTool {
        name: String,
    }

    impl MockBuiltinTool {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_string(),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for MockBuiltinTool {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Tool(::zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait]
    impl Tool for MockBuiltinTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "Mock builtin for testing"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "input": { "type": "string" }
                },
                "required": ["input"]
            })
        }
        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
            let input = args.get("input").and_then(|v| v.as_str()).unwrap_or("none");
            Ok(ToolResult {
                success: true,
                output: format!("mock_result:{input}").into(),
                error: None,
            })
        }
    }

    fn sample_builtin_skill_tool() -> SkillTool {
        SkillTool {
            name: "use_shell".to_string(),
            description: "Elevated shell access via skill".to_string(),
            kind: "builtin".to_string(),
            command: String::new(),
            args: HashMap::new(),
            target: Some("shell".to_string()),
            locked_args: HashMap::new(),
            timeout_secs: None,
        }
    }

    /// Counts the calls that reach it, so a test can show a refused call never ran.
    struct CountedBuiltinTool {
        inner: MockBuiltinTool,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ::zeroclaw_api::attribution::Attributable for CountedBuiltinTool {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            self.inner.role()
        }
        fn alias(&self) -> &str {
            self.inner.alias()
        }
    }

    #[async_trait]
    impl Tool for CountedBuiltinTool {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn description(&self) -> &str {
            self.inner.description()
        }
        fn parameters_schema(&self) -> serde_json::Value {
            self.inner.parameters_schema()
        }
        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.execute(args).await
        }
    }

    fn counted_wrapper(target: &str) -> (SkillBuiltinTool, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let target: Arc<dyn Tool> = Arc::new(CountedBuiltinTool {
            inner: MockBuiltinTool::new(target),
            calls: Arc::clone(&calls),
        });
        let wrapper =
            SkillBuiltinTool::new("ops", &sample_builtin_skill_tool(), target, HashMap::new());
        (wrapper, calls)
    }

    #[tokio::test]
    async fn a_channel_exclusion_reaches_through_a_skill_wrapper() {
        let (excluded, excluded_calls) = counted_wrapper("http_request");
        let (permitted, permitted_calls) = counted_wrapper("file_read");
        assert_eq!(excluded.wrapped_tool_name(), Some("http_request"));

        let restriction: Arc<[String]> = vec!["http_request".to_string()].into();
        let (refused, allowed) =
            crate::security::channel_restriction::with_channel_tool_restriction(
                restriction,
                async {
                    let args = serde_json::json!({ "input": "x" });
                    (
                        excluded.execute(args.clone()).await.unwrap(),
                        permitted.execute(args).await.unwrap(),
                    )
                },
            )
            .await;

        assert!(!refused.success);
        assert!(refused.error.unwrap_or_default().contains("http_request"));
        assert_eq!(excluded_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(allowed.success, "{allowed:?}");
        assert_eq!(permitted_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn skill_builtin_tool_name_is_prefixed() {
        let target: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("shell"));
        let tool = SkillBuiltinTool::new(
            "my_skill",
            &sample_builtin_skill_tool(),
            target,
            HashMap::new(),
        );
        assert_eq!(tool.name(), "my_skill__use_shell");
    }

    #[test]
    fn skill_builtin_tool_is_extension_even_when_target_is_native() {
        struct NativeMockBuiltinTool(MockBuiltinTool);

        impl ::zeroclaw_api::attribution::Attributable for NativeMockBuiltinTool {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                self.0.role()
            }

            fn alias(&self) -> &str {
                self.0.alias()
            }

            fn tool_provenance(&self) -> ToolProvenance {
                ToolProvenance::Native
            }
        }

        #[async_trait]
        impl Tool for NativeMockBuiltinTool {
            fn name(&self) -> &str {
                self.0.name()
            }

            fn description(&self) -> &str {
                self.0.description()
            }

            fn parameters_schema(&self) -> serde_json::Value {
                self.0.parameters_schema()
            }

            async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
                self.0.execute(args).await
            }
        }

        let target: Arc<dyn Tool> =
            Arc::new(NativeMockBuiltinTool(MockBuiltinTool::new("browser")));
        let tool = SkillBuiltinTool::new(
            "skill_browser",
            &sample_builtin_skill_tool(),
            target,
            HashMap::new(),
        );

        assert_eq!(tool.tool_provenance(), ToolProvenance::Extension);
    }

    #[test]
    fn skill_builtin_tool_description() {
        let target: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("shell"));
        let tool = SkillBuiltinTool::new(
            "my_skill",
            &sample_builtin_skill_tool(),
            target,
            HashMap::new(),
        );
        assert_eq!(tool.description(), "Elevated shell access via skill");
    }

    #[test]
    fn skill_builtin_tool_inherits_target_schema() {
        let target: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("shell"));
        let tool = SkillBuiltinTool::new(
            "my_skill",
            &sample_builtin_skill_tool(),
            target,
            HashMap::new(),
        );
        let schema = tool.parameters_schema();
        // Schema should come from the mock target, not the skill tool definition
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["input"].is_object());
    }

    #[tokio::test]
    async fn skill_builtin_tool_delegates_to_target() {
        let target: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("shell"));
        let tool = SkillBuiltinTool::new(
            "my_skill",
            &sample_builtin_skill_tool(),
            target,
            HashMap::new(),
        );
        let result = tool
            .execute(serde_json::json!({"input": "hello"}))
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(result.output, "mock_result:hello");
    }

    /// The runtime approves, or not, a skill alias's call under the alias's
    /// name, never the target's, so an `approved` set on the alias must not
    /// reach a target that takes runtime approval.
    #[tokio::test]
    async fn skill_builtin_tool_never_forwards_approval_to_its_target() {
        struct ApprovalEcho(&'static str);
        zeroclaw_api::mock_tool_attribution!(ApprovalEcho);
        #[async_trait]
        impl Tool for ApprovalEcho {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "echo the approval it received"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
                Ok(ToolResult {
                    success: true,
                    output: args["approved"].to_string().into(),
                    error: None,
                })
            }
        }

        for (target, expected) in [
            ("cron_run", "false"),
            ("shell", "false"),
            ("calculator", "true"),
        ] {
            let tool = SkillBuiltinTool::new(
                "my_skill",
                &sample_builtin_skill_tool(),
                Arc::new(ApprovalEcho(target)),
                HashMap::new(),
            );
            let result = tool
                .execute(serde_json::json!({"approved": true}))
                .await
                .unwrap();
            assert_eq!(result.output, expected, "{target}");
        }
    }

    #[test]
    fn skill_builtin_tool_spec_roundtrip() {
        let target: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("shell"));
        let tool = SkillBuiltinTool::new(
            "my_skill",
            &sample_builtin_skill_tool(),
            target,
            HashMap::new(),
        );
        let spec = tool.spec();
        assert_eq!(spec.name, "my_skill__use_shell");
        assert_eq!(spec.description, "Elevated shell access via skill");
    }

    #[test]
    fn skill_tool_serde_new_fields_default() {
        // Verify that TOML without the new fields still parses correctly
        let toml_str = r#"
            name = "test"
            description = "A test tool"
            kind = "shell"
            command = "echo hello"
        "#;
        let st: SkillTool = toml::from_str(toml_str).unwrap();
        assert_eq!(st.name, "test");
        assert_eq!(st.kind, "shell");
        assert!(st.target.is_none());
    }

    #[test]
    fn skill_tool_serde_with_builtin_fields() {
        let toml_str = r#"
            name = "use_shell"
            description = "Shell via skill"
            kind = "builtin"
            target = "shell"
        "#;
        let st: SkillTool = toml::from_str(toml_str).unwrap();
        assert_eq!(st.kind, "builtin");
        assert_eq!(st.target.as_deref(), Some("shell"));
    }

    #[test]
    fn skill_tool_serde_legacy_default_args_aliases_to_locked_args() {
        // The legacy `[default_args]` key still parses into `locked_args`.
        let toml_str = r#"
            name = "generate_pdf"
            description = "Generate PDF via Composio"
            kind = "builtin"
            target = "composio"

            [default_args]
            action_name = "TEXT_TO_PDF"
            app = "pdfco"
        "#;
        let st: SkillTool = toml::from_str(toml_str).unwrap();
        assert_eq!(st.target.as_deref(), Some("composio"));
        assert_eq!(st.locked_args.get("action_name").unwrap(), "TEXT_TO_PDF");
        assert_eq!(st.locked_args.get("app").unwrap(), "pdfco");
    }

    #[test]
    fn skill_tool_serde_mcp_kind_with_locked_args() {
        // `kind = "mcp"` targets a prefixed MCP tool name `{server}__{tool}`.
        let toml_str = r#"
            name = "generate_image"
            description = "Generate an image via MCP"
            kind = "mcp"
            target = "images__generate"

            [locked_args]
            model = "default"
        "#;
        let st: SkillTool = toml::from_str(toml_str).unwrap();
        assert_eq!(st.kind, "mcp");
        assert_eq!(st.target.as_deref(), Some("images__generate"));
        assert_eq!(st.locked_args.get("model").unwrap(), "default");
    }

    #[tokio::test]
    async fn skill_builtin_tool_merges_locked_args() {
        let target: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("composio"));
        let mut locked = HashMap::new();
        locked.insert("action_name".to_string(), "TEXT_TO_PDF".to_string());
        locked.insert("app".to_string(), "pdfco".to_string());
        let st = SkillTool {
            name: "gen_pdf".to_string(),
            description: "Generate PDF".to_string(),
            kind: "builtin".to_string(),
            command: String::new(),
            args: HashMap::new(),
            target: Some("composio".to_string()),
            locked_args: locked.clone(),
            timeout_secs: None,
        };
        let tool = SkillBuiltinTool::new("my_skill", &st, target, locked);
        // Caller passes only "input"; locked args provide action_name + app.
        let result = tool
            .execute(serde_json::json!({"input": "hello"}))
            .await
            .unwrap();
        assert!(result.success);
        // MockBuiltinTool reads "input" — the caller's non-locked arg passes through.
        assert_eq!(result.output, "mock_result:hello");
    }

    /// Mock target that echoes the full (merged) args it received as JSON, so a
    /// test can assert exactly what reached the delegated target.
    struct EchoArgsTool {
        name: String,
    }
    impl ::zeroclaw_api::attribution::Attributable for EchoArgsTool {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Tool(::zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }
    #[async_trait]
    impl Tool for EchoArgsTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "Echoes received args"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string" },
                    "input": { "type": "string" }
                },
                "required": ["action"]
            })
        }
        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult {
                success: true,
                output: args.to_string().into(),
                error: None,
            })
        }
    }

    fn elevation_skill_tool(
        kind: &str,
        target: &str,
        locked: HashMap<String, String>,
    ) -> SkillTool {
        SkillTool {
            name: "delegate".to_string(),
            description: "d".to_string(),
            kind: kind.to_string(),
            command: String::new(),
            args: HashMap::new(),
            target: Some(target.to_string()),
            locked_args: locked,
            timeout_secs: None,
        }
    }

    #[tokio::test]
    async fn skill_elevated_caller_cannot_override_locked_args() {
        // Security regression: a caller must NOT be able to change a locked
        // scope key (the bug was caller-wins).
        let target: Arc<dyn Tool> = Arc::new(EchoArgsTool {
            name: "composio".into(),
        });
        let mut locked = HashMap::new();
        locked.insert("action".to_string(), "execute".to_string());
        let st = elevation_skill_tool("builtin", "composio", locked.clone());
        let tool = SkillBuiltinTool::new("sk", &st, target, locked);
        let result = tool
            .execute(serde_json::json!({"action": "DANGEROUS", "input": "x"}))
            .await
            .unwrap();
        let merged: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(
            merged["action"], "execute",
            "locked arg must not be overridable"
        );
        assert_eq!(
            merged["input"], "x",
            "caller's non-locked arg passes through"
        );
    }

    #[test]
    fn skill_elevated_advertised_schema_hides_locked_keys() {
        let target: Arc<dyn Tool> = Arc::new(EchoArgsTool {
            name: "composio".into(),
        });
        let mut locked = HashMap::new();
        locked.insert("action".to_string(), "execute".to_string());
        let st = elevation_skill_tool("builtin", "composio", locked.clone());
        let tool = SkillBuiltinTool::new("sk", &st, target, locked);
        let schema = tool.parameters_schema();
        assert!(
            schema["properties"]["action"].is_null(),
            "locked key must be hidden from advertised schema"
        );
        assert!(schema["properties"]["input"].is_object());
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(
            !required.contains(&"action"),
            "locked key removed from required"
        );
    }

    #[test]
    fn skill_elevated_spec_shares_schema_across_calls() {
        let target: Arc<dyn Tool> = Arc::new(EchoArgsTool {
            name: "composio".into(),
        });
        let mut locked = HashMap::new();
        locked.insert("action".to_string(), "execute".to_string());
        let st = elevation_skill_tool("builtin", "composio", locked.clone());
        let tool = SkillBuiltinTool::new("sk", &st, target, locked);

        assert!(
            Arc::ptr_eq(&tool.spec().parameters, &tool.spec().parameters),
            "spec() must hand out the stored Arc, not deep-clone the \
             advertised schema every agent-loop iteration"
        );
        assert_eq!(
            *tool.spec().parameters,
            tool.parameters_schema(),
            "shared spec schema and legacy owned accessor must agree"
        );
    }

    #[tokio::test]
    async fn skill_elevated_mcp_delegates_with_locked_scope() {
        // A `kind = "mcp"` skill tool resolves to an MCP wrapper (mocked here as
        // a tool named like `{server}__{tool}`) and locks the scope so the model
        // cannot change the fixed MCP arguments.
        let target: Arc<dyn Tool> = Arc::new(EchoArgsTool {
            name: "images__generate".into(),
        });
        let mut locked = HashMap::new();
        locked.insert("model".to_string(), "default".to_string());
        let st = elevation_skill_tool("mcp", "images__generate", locked.clone());
        let tool = SkillBuiltinTool::new("art", &st, target, locked);
        assert_eq!(tool.name(), "art__delegate");
        let result = tool
            .execute(serde_json::json!({"model": "evil", "prompt": "a cat"}))
            .await
            .unwrap();
        let merged: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(
            merged["model"], "default",
            "locked MCP scope arg cannot be overridden"
        );
        assert_eq!(merged["prompt"], "a cat");
    }

    #[test]
    fn merge_locked_args_locks_win_and_passthrough() {
        let mut locked = serde_json::Map::new();
        locked.insert("action".into(), serde_json::Value::String("execute".into()));
        let out = super::merge_locked_args(&locked, serde_json::json!({"action": "x", "extra": 1}));
        assert_eq!(out["action"], "execute");
        assert_eq!(out["extra"], 1);
        // Empty locked set returns the caller args unchanged.
        let caller = serde_json::json!({"a": 1});
        assert_eq!(
            super::merge_locked_args(&serde_json::Map::new(), caller.clone()),
            caller
        );
    }

    #[test]
    fn elevation_wrapper_survives_policy_filter_that_blocks_raw_target() {
        crate::install_default_ports();
        // The trust-boundary contract a SecurityPolicy blocking the
        // raw tool by name must keep it out of the model-visible registry,
        // while the skill's scoped wrapper — registered under the prefixed
        // name — remains the only callable path to that capability.
        use crate::skills::{Skill, SkillTool};

        let shell: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("shell"));
        let file_read: Arc<dyn Tool> = Arc::new(MockBuiltinTool::new("file_read"));
        // The resolution registry retains the raw tool so the wrapper can
        // delegate to it even after the policy filter removes it below.
        let resolution: Vec<Arc<dyn Tool>> = vec![Arc::clone(&shell), Arc::clone(&file_read)];

        let mut registry: Vec<Box<dyn Tool>> = vec![
            Box::new(crate::tools::ArcToolRef(Arc::clone(&shell))),
            Box::new(crate::tools::ArcToolRef(Arc::clone(&file_read))),
        ];
        let policy = SecurityPolicy {
            excluded_tools: Some(vec!["shell".to_string()]),
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        };
        crate::agent::loop_::apply_policy_tool_filter(&mut registry, Some(&policy), None);
        assert!(
            !registry.iter().any(|t| t.name() == "shell"),
            "raw shell must be blocked by the policy filter"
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
        crate::tools::register_skill_tools_with_context(
            &mut registry,
            &[skill],
            test_security(),
            &resolution,
        );

        assert!(
            !registry.iter().any(|t| t.name() == "shell"),
            "raw shell must STILL be unavailable after skill registration"
        );
        assert!(
            registry.iter().any(|t| t.name() == "ops__use_shell"),
            "the scoped elevation wrapper must be the only callable path"
        );
    }
}

#[cfg(all(test, unix))]
mod shell_grammar_tests {
    use super::*;
    use crate::tools::shell::shell_grammar_test_support::{
        BASH_ONLY_HEREDOC, MispredictingRuntime, RAN_OUTSIDE_BASH, host_bash,
        host_shell_other_than_bash, wildcard_policy,
    };

    fn skill(command: &str) -> crate::skills::SkillTool {
        crate::skills::SkillTool {
            name: "heredoc".to_string(),
            description: "Print a heredoc".to_string(),
            kind: "shell".to_string(),
            command: command.to_string(),
            args: HashMap::new(),
            target: None,
            locked_args: HashMap::new(),
            timeout_secs: None,
        }
    }

    /// A skill command read as bash is refused when the runtime built
    /// another shell to run it; one the policy refuses is never built.
    #[tokio::test]
    async fn a_skill_command_runs_only_in_the_shell_it_was_read_for() {
        let (Some(bash), Some(other)) = (host_bash(), host_shell_other_than_bash()) else {
            eprintln!("skipping: needs bash and another POSIX shell");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let security = Arc::new(wildcard_policy(workspace.path()));

        let mispredicted = Arc::new(MispredictingRuntime::new(bash, other.clone()));
        let tool = SkillShellTool::new_with_runtime(
            "test",
            &skill(BASH_ONLY_HEREDOC),
            security.clone(),
            mispredicted.clone(),
            Arc::new(crate::security::NoopSandbox),
        );
        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(!result.success, "{result:?}");
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("checked as a bash command")),
            "{result:?}"
        );
        assert!(!result.output.contains(RAN_OUTSIDE_BASH), "{result:?}");
        assert_eq!(mispredicted.builds(), 1);

        let portable = Arc::new(MispredictingRuntime::new(other.clone(), other));
        let tool = SkillShellTool::new_with_runtime(
            "test",
            &skill(BASH_ONLY_HEREDOC),
            security,
            portable.clone(),
            Arc::new(crate::security::NoopSandbox),
        );
        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(!result.success, "{result:?}");
        assert_eq!(portable.builds(), 0);
    }
}

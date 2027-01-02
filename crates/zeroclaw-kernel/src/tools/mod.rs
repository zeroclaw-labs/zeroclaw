//! Tool subsystem for agent-callable capabilities.

pub mod attribution;
#[cfg(any(
    feature = "tool-claude-code",
    feature = "tool-codex-cli",
    feature = "tool-opencode-cli"
))]
pub(crate) mod coding_cli_executor;
pub mod delegate;
mod delegate_activity;
mod delegate_progress;
pub mod deliver_file;
pub mod file_read;
pub mod model_switch;
pub mod param_options;
#[cfg(feature = "plugins-wasm")]
pub(crate) mod plugin_wake;
#[doc(hidden)]
pub mod runtime_command_error;
pub mod scoped;
pub mod security_ops;
pub mod send_message_to_peer;
pub mod shell;
#[doc(hidden)]
pub mod shell_env;
#[doc(hidden)]
pub use zeroclaw_infra::shell_output;
pub mod spawn_subagent;
mod subprocess_memory;
mod task_ssh_sandbox;
pub mod todo_write;
pub(crate) mod undeclared_arguments;
pub use zeroclaw_tools::verifiable_intent_tool as verifiable_intent;

// Tool types from zeroclaw-tools (direct imports, no shims)
pub use zeroclaw_tools::a2a_client::{
    A2aCancelTool, A2aDiscoverTool, A2aGetTaskTool, A2aHttpClient, A2aSendTool,
};
pub use zeroclaw_tools::ask_user::AskUserTool;
pub use zeroclaw_tools::ask_user::ChannelMapHandle;
pub use zeroclaw_tools::backup_tool::BackupTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::browser::{BrowserTool, ComputerUseConfig};
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::browser_delegate::BrowserDelegateTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::browser_open::BrowserOpenTool;
pub use zeroclaw_tools::calculator::CalculatorTool;
pub use zeroclaw_tools::canvas::{ALLOWED_CONTENT_TYPES, MAX_CONTENT_SIZE};
pub use zeroclaw_tools::canvas::{CanvasStore, CanvasTool};
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::capability_status::{BrowserScope, CapabilityStatusTool};
pub use zeroclaw_tools::channel_room::ChannelRoomTool;
#[cfg(feature = "tool-claude-code")]
pub use zeroclaw_tools::claude_code::ClaudeCodeTool;
#[cfg(feature = "tool-claude-code-runner")]
pub use zeroclaw_tools::claude_code_runner::ClaudeCodeRunnerTool;
pub use zeroclaw_tools::cli_discovery::{DiscoveredCli, discover_cli_tools};
pub use zeroclaw_tools::cloud_ops::CloudOpsTool;
pub use zeroclaw_tools::cloud_patterns::CloudPatternsTool;
#[cfg(feature = "tool-codex-cli")]
pub use zeroclaw_tools::codex_cli::CodexCliTool;
#[cfg(feature = "tool-composio")]
pub use zeroclaw_tools::composio::ComposioTool;
pub use zeroclaw_tools::content_search::ContentSearchTool;
pub use zeroclaw_tools::data_management::DataManagementTool;
pub use zeroclaw_tools::discord_search::DiscordSearchTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::email_read::EmailReadTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::email_search::EmailSearchTool;
pub use zeroclaw_tools::escalate::EscalateToHumanTool;
pub use zeroclaw_tools::file_download::{FileDownloadSsrfPolicy, FileDownloadTool};
pub use zeroclaw_tools::file_edit::FileEditTool;
pub use zeroclaw_tools::file_upload::FileUploadTool;
pub use zeroclaw_tools::file_upload_bundle::FileUploadBundleTool;
pub use zeroclaw_tools::file_write::FileWriteTool;
pub use zeroclaw_tools::git_forge::GitForgeTool;
pub use zeroclaw_tools::git_operations::{GitCommandBoundary, GitOperationsTool};
pub use zeroclaw_tools::glob_search::GlobSearchTool;
#[cfg(feature = "tool-google-workspace")]
pub use zeroclaw_tools::google_workspace::GoogleWorkspaceTool;
pub use zeroclaw_tools::hardware_board_info::HardwareBoardInfoTool;
pub use zeroclaw_tools::hardware_memory_map::HardwareMemoryMapTool;
pub use zeroclaw_tools::hardware_memory_read::HardwareMemoryReadTool;
pub use zeroclaw_tools::http_request::HttpRequestTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::image_gen::ImageGenTool;
pub use zeroclaw_tools::image_info::ImageInfoTool;
#[cfg(feature = "tool-jira")]
pub use zeroclaw_tools::jira_tool::JiraTool;
pub use zeroclaw_tools::knowledge_tool::KnowledgeTool;
#[cfg(feature = "tool-linkedin")]
pub use zeroclaw_tools::linkedin::LinkedInTool;
pub use zeroclaw_tools::llm_task::LlmTaskTool;
pub use zeroclaw_tools::mcp_client::{McpRegistry, McpServer};
pub use zeroclaw_tools::mcp_context;
pub use zeroclaw_tools::mcp_deferred::{
    ActivatedToolSet, DeferredMcpToolSet, build_deferred_tools_section,
    build_deferred_tools_section_filtered,
};
pub use zeroclaw_tools::mcp_prompts_tool::McpPromptsTool;
pub use zeroclaw_tools::mcp_resources_tool::McpResourcesTool;
pub use zeroclaw_tools::mcp_tool::McpToolWrapper;
pub use zeroclaw_tools::memory_export::MemoryExportTool;
pub use zeroclaw_tools::memory_forget::MemoryForgetTool;
pub use zeroclaw_tools::memory_purge::MemoryPurgeTool;
pub use zeroclaw_tools::memory_recall::MemoryRecallTool;
pub use zeroclaw_tools::memory_store::MemoryStoreTool;
#[cfg(feature = "tool-microsoft365")]
pub use zeroclaw_tools::microsoft365::Microsoft365Tool;
pub use zeroclaw_tools::model_routing_config::ModelRoutingConfigTool;
#[cfg(feature = "tool-notion")]
pub use zeroclaw_tools::notion_tool::NotionTool;
#[cfg(feature = "tool-opencode-cli")]
pub use zeroclaw_tools::opencode_cli::OpenCodeCliTool;
pub use zeroclaw_tools::pipeline::PipelineTool;
pub use zeroclaw_tools::poll::PollTool;
#[cfg(feature = "tool-project-intel")]
pub use zeroclaw_tools::project_intel::ProjectIntelTool;
pub use zeroclaw_tools::proxy_config::ProxyConfigTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::pushover::PushoverTool;
pub use zeroclaw_tools::reaction::ReactionTool;
pub use zeroclaw_tools::read_image::ReadImageTool;
#[cfg(feature = "tool-project-intel")]
pub use zeroclaw_tools::report_template_tool::ReportTemplateTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::screenshot::ScreenshotTool;
pub use zeroclaw_tools::send_via::{
    AgentPeerGroupResolver, ImmediateSendRecord, SendViaLimitsResolver, SendViaTool,
    TURN_REPLY_CONTEXT, TURN_ROUTING, TurnReplyContext, TurnRouting, TurnRoutingHandle,
};
pub use zeroclaw_tools::sessions::{
    AcpSessionReadView, SessionDeleteTool, SessionPromptDeleteTool, SessionPromptListTool,
    SessionPromptSetTool, SessionResetTool, SessionsCurrentTool, SessionsHistoryTool,
    SessionsListTool, SessionsSearchTool, SessionsSendTool,
};
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::text_browser::TextBrowserTool;
pub use zeroclaw_tools::tool_search::ToolSearchTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::weather_tool::WeatherTool;
pub use zeroclaw_tools::web_fetch::WebFetchTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::web_search_tool::WebSearchTool;
pub use zeroclaw_tools::wrappers::{PathAccessMode, PathGuardedTool, RateLimitedTool};

use crate::live_config_authority::AgentExecutionCapability;
pub(crate) use zeroclaw_api::SESSION_PROMPT_TOOL_NAMES;

// Traits from zeroclaw-api
pub use zeroclaw_api::schema::{CleaningStrategy, SchemaCleanr};
pub use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, ToolSpec};

// Local tool re-exports
pub use delegate::DelegateTool;
pub use deliver_file::{
    DeliverFileTool, MAX_DELIVER_FILE_BYTES, attachment_deliver_uri,
    read_delivered_artifact_bounded,
};
pub use file_read::FileReadTool;
pub use model_switch::ModelSwitchTool;
pub use security_ops::SecurityOpsTool;
pub use send_message_to_peer::SendMessageToPeerTool;
pub use shell::ShellTool;
pub use spawn_subagent::SpawnSubagentTool;
pub use todo_write::TodoWriteTool;
pub use verifiable_intent::VerifiableIntentTool;

/// Re-entrant agent-spawning tools that must never be collapsed by the
/// per-turn duplicate-call guard: launching several with the same prompt
/// (redundancy, sampling, fan-out) is intentional, not an accidental
/// repeat. Unioned with config-provided exemptions in the tool-call loop.
pub const REENTRANT_AGENT_TOOLS: &[&str] = &[SpawnSubagentTool::NAME, DelegateTool::NAME];

use crate::platform::{NativeRuntime, RuntimeAdapter};
use crate::ports::sop::{SopAuditHandle, SopEngineHandle};
use crate::security::policy::SandboxPolicy;
use crate::security::{Sandbox, SecurityPolicy, create_sandbox};
use async_trait::async_trait;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::Arc;
use zeroclaw_api::memory_traits::{
    ExportFilter, MemoryCategory, MemoryEntry, MemoryStats, PrincipalScope, ProceduralMessage,
    RecallOptions, StoreOptions,
};
use zeroclaw_config::policy::dispatch::NativeToolPolicy;
use zeroclaw_config::schema::{AliasedAgentConfig, Config};
use zeroclaw_memory::Memory;

pub type PerToolChannelHandle =
    Arc<RwLock<HashMap<String, Arc<dyn zeroclaw_api::channel::Channel>>>>;

/// Shared handle to the delegate tool's parent-tools list.
/// Assembly narrows the existing entries with its canonical context predicate
/// at gate time, preserving surviving Arcs and their order. This remains a live
/// handle: trusted later writers must apply the context relevant to their own
/// additions. It is not a continuously filtered view or a native-origin proof.
pub type DelegateParentToolsHandle = Arc<RwLock<Vec<Arc<dyn Tool>>>>;

/// Clone the authoritative config for a delegated agent, removing MCP servers
/// that opted out of delegate inheritance before any tool assembly occurs.
pub(crate) fn config_for_delegated_agent(config: &Config) -> Config {
    let mut delegated = config.clone();
    delegated
        .mcp
        .servers
        .retain(|server| !server.deny_delegate_inheritance);
    delegated
}

/// Whether `tool_name` is an MCP callable owned by `server_name`.
///
/// The connected registry is authoritative when it knows the callable. Its
/// owner index distinguishes a `read` tool on `team__ordinary` from an
/// `ordinary__read` tool on `team`, even though both produce the same callable
/// spelling. Prefix matching is a fail-closed fallback for names absent from
/// the registry, such as a same-name source tool that a delegated registry has
/// not admitted.
pub(crate) fn mcp_tool_name_belongs_to_server(
    tool_name: &str,
    server_name: &str,
    registry: Option<&McpRegistry>,
) -> bool {
    if let Some(is_from_server) =
        registry.and_then(|registry| registry.tool_is_from_server(tool_name, server_name))
    {
        return is_from_server;
    }
    tool_name
        .strip_prefix(server_name)
        .and_then(|suffix| suffix.strip_prefix(zeroclaw_tools::mcp_client::MCP_TOOL_NAME_SEPARATOR))
        .is_some()
}

/// Thin wrapper that makes an `Arc<dyn Tool>` usable as `Box<dyn Tool>`.
pub struct ArcToolRef(pub Arc<dyn Tool>);
// ArcToolRef is the public constructor name for ArcToolWrapper

#[async_trait]
impl Tool for ArcToolRef {
    fn requires_unrestricted_principal(&self) -> bool {
        self.0.requires_unrestricted_principal()
    }

    fn wrapped_tool_name(&self) -> Option<&str> {
        self.0.wrapped_tool_name()
    }

    fn name(&self) -> &str {
        self.0.name()
    }

    fn description(&self) -> &str {
        self.0.description()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.0.parameters_schema()
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        self.0.output_schema()
    }

    fn param_domains(&self) -> Vec<(&'static str, ::zeroclaw_api::tool::OptionDomain)> {
        self.0.param_domains()
    }

    // Forward `spec()` so inner overrides keep their `Arc`-shared parameter
    // schemas; the trait default would rebuild the spec from
    // `parameters_schema()`, deep-cloning MCP schemas every loop iteration.
    fn spec(&self) -> zeroclaw_api::tool::ToolSpec {
        self.0.spec()
    }

    fn invocation_triggers(&self) -> Vec<String> {
        self.0.invocation_triggers()
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.0.execute(args).await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &zeroclaw_api::tool::ToolExecutionContext,
    ) -> anyhow::Result<ToolResult> {
        self.0.execute_with_context(args, context).await
    }
}

fn any_coding_cli_tool_enabled(root_config: &Config) -> bool {
    (cfg!(feature = "tool-claude-code") && root_config.claude_code.enabled)
        || (cfg!(feature = "tool-codex-cli") && root_config.codex_cli.enabled)
        || (cfg!(feature = "tool-opencode-cli") && root_config.opencode_cli.enabled)
}

// Use the executor's resolved sandbox, including any fallback from "auto".
// Only consult the requested backend to explain the choice to the operator.
fn coding_cli_registration_warning(
    sandbox: &dyn Sandbox,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
) -> Option<String> {
    let reason = sandbox.coding_cli_unsupported_reason()?;
    let selection = if matches!(
        risk_profile.sandbox_config().backend,
        zeroclaw_config::schema::SandboxBackend::Auto
    ) {
        "auto-selected"
    } else {
        "selected"
    };
    Some(format!(
        "coding_cli: skipped registration because {selection} sandbox '{}' cannot run coding CLI tools: {reason}",
        sandbox.name()
    ))
}

/// Whether the Composio tool is registered for `config`: compiled in and
/// enabled. Prompt builders consult this so the model is never told about a
/// tool this build does not carry.
pub fn composio_tool_available(config: &Config) -> bool {
    cfg!(feature = "tool-composio")
        && config.tools.is_enabled("composio")
        && config.composio.enabled
}

/// An integration enabled in config whose tool this build was compiled
/// without. Mirrors the channel orchestrator's "compiled without" notice, and
/// carries the code `Config::collect_warnings` reports the same section under
/// for `config/validate`, the config API and `doctor`.
#[cfg(not(all(
    feature = "tool-jira",
    feature = "tool-notion",
    feature = "tool-linkedin",
    feature = "tool-composio",
    feature = "tool-google-workspace",
    feature = "tool-microsoft365",
    feature = "tool-project-intel",
    feature = "tool-claude-code",
    feature = "tool-claude-code-runner",
    feature = "tool-codex-cli",
    feature = "tool-opencode-cli",
    feature = "tools-external"
)))]
fn warn_tool_compiled_out(root_config: &Config, tool: zeroclaw_config::opt_in_tools::OptInTool) {
    if tool.enabled_in(root_config) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "code": zeroclaw_config::validation_warnings::TOOL_COMPILED_OUT,
                    "section": tool.section(),
                    "feature": tool.feature(),
                })),
            "a tool is enabled in config but this build was compiled without its feature; skipping it"
        );
    }
}

#[derive(Clone)]
struct ArcDelegatingTool {
    inner: Arc<dyn Tool>,
    policy: Option<Arc<NativeToolPolicy>>,
}

impl ArcDelegatingTool {
    fn boxed(inner: Arc<dyn Tool>) -> Box<dyn Tool> {
        Box::new(Self {
            inner,
            policy: None,
        })
    }

    fn guarded(inner: Arc<dyn Tool>, policy: &Arc<NativeToolPolicy>) -> Arc<dyn Tool> {
        Arc::new(Self {
            inner,
            policy: Some(Arc::clone(policy)),
        })
    }
}

impl ::zeroclaw_api::attribution::Attributable for ArcDelegatingTool {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        self.inner.role()
    }
    fn alias(&self) -> &str {
        self.inner.alias()
    }
    fn tool_provenance(&self) -> ::zeroclaw_api::attribution::ToolProvenance {
        self.inner.tool_provenance()
    }
}

#[async_trait]
impl Tool for ArcDelegatingTool {
    fn requires_unrestricted_principal(&self) -> bool {
        self.inner.requires_unrestricted_principal()
    }

    fn wrapped_tool_name(&self) -> Option<&str> {
        self.inner.wrapped_tool_name()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.inner.parameters_schema()
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        self.inner.output_schema()
    }

    fn param_domains(&self) -> Vec<(&'static str, ::zeroclaw_api::tool::OptionDomain)> {
        self.inner.param_domains()
    }

    // Forward `spec()` so inner overrides keep their `Arc`-shared parameter
    // schemas; the trait default would rebuild the spec from
    // `parameters_schema()`, deep-cloning MCP schemas every loop iteration.
    fn spec(&self) -> zeroclaw_api::tool::ToolSpec {
        self.inner.spec()
    }

    fn invocation_triggers(&self) -> Vec<String> {
        self.inner.invocation_triggers()
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Some(policy) = &self.policy {
            policy.require_installed()?;
        }
        self.inner.execute(args).await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &zeroclaw_api::tool::ToolExecutionContext,
    ) -> anyhow::Result<ToolResult> {
        if let Some(policy) = &self.policy {
            policy.require_installed()?;
        }
        self.inner.execute_with_context(args, context).await
    }
}

/// Run a constructor only after explicit built-in availability is resolved.
/// Execution authorization remains the scoped registry's responsibility.
/// Emit namespace ownership at the same declaration that selects construction.
/// Selection remains the canonical `[tools].optional` decision; claiming a name
/// does not construct a tool or grant permission to execute it.
fn select_declared_builtin_tool(
    selection: &zeroclaw_config::builtin_tools::BuiltinToolsConfig,
    reserved_host_names: &mut std::collections::HashSet<String>,
    name: &str,
) -> bool {
    reserved_host_names.insert(name.to_string());
    selection.is_enabled(name)
}

fn register_builtin_tool(
    selection: &zeroclaw_config::builtin_tools::BuiltinToolsConfig,
    registry: &mut Vec<Arc<dyn Tool>>,
    reserved_host_names: &mut std::collections::HashSet<String>,
    name: &str,
    constructor: impl FnOnce() -> Arc<dyn Tool>,
) {
    if select_declared_builtin_tool(selection, reserved_host_names, name) {
        #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
        late_tool_search_observer::record("constructor-enter", name, 0, 0);
        registry.push(constructor());
        #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
        late_tool_search_observer::record("constructor-return", name, 0, 0);
    }
}

/// These owners are declared here because their implementations are deferred
/// or withdrawn by an execution context. Use the owning types' canonical names.
pub(crate) fn reserve_deferred_host_names(
    config: &Config,
    reserved_host_names: &mut std::collections::HashSet<String>,
) {
    reserved_host_names.insert(ModelSwitchTool::NAME.to_string());
    if config.pipeline.enabled {
        reserved_host_names.insert(PipelineTool::NAME.to_string());
    }
    // The generic MCP capability tools ([`build_mcp_capability_tools`]) are
    // minted during assembly, after plugin tools.
    reserved_host_names.extend(["mcp_resources", "mcp_prompts"].map(String::from));
}

/// Create the default tool registry
pub fn default_tools(security: Arc<SecurityPolicy>) -> Vec<Box<dyn Tool>> {
    default_tools_with_runtime(security, Arc::new(NativeRuntime::new()))
}

/// Create the default tool registry with explicit runtime adapter.
pub fn default_tools_with_runtime(
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
) -> Vec<Box<dyn Tool>> {
    let persistent_writes = runtime.has_filesystem_access();
    let has_shell_access = runtime.has_shell_access();
    let mut tools: Vec<Box<dyn Tool>> = vec![
        // The shell tool owns its own dialect-aware command + forbidden-path
        // validation (see `ShellTool::execute`), so it is not wrapped in the
        // generic POSIX `PathGuardedTool` — matching `SkillShellTool`. Wrapping it
        // would run a dialect-less path scan ahead of the tool and wrongly reject
        // the Windows `\\.\nul` device on a native cmd.exe sink.
        Box::new(RateLimitedTool::new(
            ShellTool::new(security.clone(), runtime).with_persistent_writes(persistent_writes),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileReadTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
                PathAccessMode::Read,
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                DeliverFileTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Read,
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileWriteTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
                PathAccessMode::Write,
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileEditTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
                PathAccessMode::Write,
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                GlobSearchTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Legacy,
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                ContentSearchTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Legacy,
            ),
            security,
        )),
    ];
    if !has_shell_access {
        tools.retain(|tool| tool.name() != "shell");
    }
    tools
}

/// The registered session-data tools that address other sessions. Each
/// requires an unrestricted principal; tests use the names to check that a
/// non-admin registry holds none of them.
#[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
#[doc(hidden)]
pub const TOOLS_MOD_SOURCE_FOR_TEST: &[u8] = include_bytes!("mod.rs");

#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub const SESSION_DATA_TOOL_NAMES: &[&str] = &[
    "sessions_list",
    "sessions_history",
    "sessions_search",
    "sessions_send",
];

#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub fn register_skill_tools(
    tools_registry: &mut Vec<Box<dyn Tool>>,
    skills: &[crate::ports::skills::Skill],
    security: Arc<SecurityPolicy>,
) {
    register_skill_tools_with_context(tools_registry, skills, security, &[]);
}

/// Register skill-defined tools with full context for builtin kinds.
/// `unfiltered_registry` provides the pre-policy tool list for `kind = "builtin"`
/// delegation.
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub fn register_skill_tools_with_context(
    tools_registry: &mut Vec<Box<dyn Tool>>,
    skills: &[crate::ports::skills::Skill],
    security: Arc<SecurityPolicy>,
    unfiltered_registry: &[Arc<dyn Tool>],
) {
    register_skill_tools_with_context_and_runtime_optional_nat64(
        tools_registry,
        skills,
        security,
        unfiltered_registry,
        Arc::new(NativeRuntime::new()),
        Some(&[]),
    );
}

pub fn register_skill_tools_with_context_and_runtime(
    tools_registry: &mut Vec<Box<dyn Tool>>,
    skills: &[crate::ports::skills::Skill],
    security: Arc<SecurityPolicy>,
    unfiltered_registry: &[Arc<dyn Tool>],
    runtime: Arc<dyn RuntimeAdapter>,
    nat64_prefixes: &[zeroclaw_infra::net_guard::Nat64Prefix],
) {
    register_skill_tools_with_context_and_runtime_optional_nat64(
        tools_registry,
        skills,
        security,
        unfiltered_registry,
        runtime,
        Some(nat64_prefixes),
    );
}

/// Internal scoped assembly seam. `None` omits only HTTP tools after an invalid
/// NAT64 configuration; other skill kinds continue through their normal path.
pub(crate) fn register_skill_tools_with_context_and_runtime_optional_nat64(
    tools_registry: &mut Vec<Box<dyn Tool>>,
    skills: &[crate::ports::skills::Skill],
    security: Arc<SecurityPolicy>,
    unfiltered_registry: &[Arc<dyn Tool>],
    runtime: Arc<dyn RuntimeAdapter>,
    nat64_prefixes: Option<&[zeroclaw_infra::net_guard::Nat64Prefix]>,
) {
    if skills.is_empty() {
        return;
    }

    let policy = Arc::clone(&security);
    let skill_tools = crate::ports::skills::skill_port().skills_to_tools(
        skills,
        security,
        unfiltered_registry,
        runtime,
        nat64_prefixes,
    );
    let existing_names: std::collections::HashSet<String> = tools_registry
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    register_prepared_skill_tools(
        skill_tools,
        &existing_names,
        skills,
        &policy,
        |tool| tool.name(),
        |tool| tools_registry.push(tool),
    );
}

/// Apply the same fixed pre-batch snapshot to ordinary or prepared skills.
/// This never admits a new name into the snapshot while iterating the batch.
pub(crate) fn register_prepared_skill_tools<T>(
    skill_tools: Vec<T>,
    existing_names: &std::collections::HashSet<String>,
    skills: &[crate::ports::skills::Skill],
    policy: &SecurityPolicy,
    name: impl Fn(&T) -> &str,
    mut register: impl FnMut(T),
) {
    #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
    late_tool_search_observer::record(
        "skill-snapshot",
        "batch",
        existing_names.len(),
        skill_tools.len(),
    );
    let mut registered = 0;
    for tool in skill_tools {
        // Reserve the sensitive native names even when the tools are disabled.
        if existing_names.contains(name(&tool)) || SESSION_PROMPT_TOOL_NAMES.contains(&name(&tool))
        {
            #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record("skill-decision", "duplicate", 0, 0);
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "Skill tool '{}' has the name of a registered native tool, skipping",
                    name(&tool)
                )
            );
        } else if policy
            .allowed_tools
            .as_ref()
            .is_some_and(|list| list.is_empty())
        {
            #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record("skill-decision", "deny-all", 0, 0);
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "Skill tool '{}' denied by empty allowed_tools (deny-all), skipping",
                    name(&tool)
                )
            );
        } else if policy.is_tool_excluded(name(&tool)) {
            #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record("skill-decision", "excluded", 0, 0);
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "Skill tool '{}' denied by excluded_tools, skipping",
                    name(&tool)
                )
            );
        } else {
            #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record("skill-decision", "register", 0, 0);
            register(tool);
            registered += 1;
        }
    }

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
        &format!(
            "Registered {} skill tool(s) from {} skill(s): {}",
            registered,
            skills.len(),
            skills
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )
    );
}

pub async fn collect_mcp_elevation_arcs(
    registry: &Arc<McpRegistry>,
    security: &Arc<zeroclaw_config::policy::SecurityPolicy>,
) -> Vec<Arc<dyn Tool>> {
    let mut arcs: Vec<Arc<dyn Tool>> = Vec::new();
    for name in registry.tool_names() {
        if let Some(def) = registry.get_tool_def(&name).await {
            arcs.push(Arc::new(McpToolWrapper::new(
                name,
                def,
                Arc::clone(registry),
                Arc::clone(security),
            )));
        }
    }
    arcs
}

/// Build the two generic MCP capability tools (`mcp_resources`, `mcp_prompts`),
/// including each only when the access `policy` admits its name. A `None` policy
/// admits both. Returned as `Arc<dyn Tool>` ready to register and/or expose to
/// delegates.
pub fn build_mcp_capability_tools(
    registry: &Arc<McpRegistry>,
    policy: Option<&zeroclaw_tools::tool_search::ToolAccessPolicy>,
    security: &Arc<zeroclaw_config::policy::SecurityPolicy>,
) -> Vec<Arc<dyn Tool>> {
    let admit = |name: &str| policy.is_none_or(|p| p.is_tool_allowed(name));
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    if admit("mcp_resources") {
        out.push(Arc::new(
            McpResourcesTool::new(Arc::clone(registry)).with_security(Arc::clone(security)),
        ));
    }
    if admit("mcp_prompts") {
        out.push(Arc::new(
            McpPromptsTool::new(Arc::clone(registry)).with_security(Arc::clone(security)),
        ));
    }
    out
}

pub use zeroclaw_providers::integrations::registry::BUILTIN_TOOL_INTEGRATIONS;

pub use shell_env::ForwardedEnvironment;

/// Bundled return values from tool registry construction.
/// Named struct to avoid an ever-growing positional tuple that's painful
/// to destructure across many callers.
#[allow(clippy::type_complexity)]
pub struct AllToolsResult {
    /// Private creator identity and wrapper projections. External prebuilt
    /// inputs use `from_prebuilt_tools` and begin with unknown provenance.
    pub(crate) native_memory: NativeMemoryProjection,
    /// The eager registry retained by this factory, before the per-agent
    /// `allowed_tools`/`excluded_tools` filter.
    ///
    /// This is the raw material the gated seam consumes, not an
    /// already-filtered view: `ScopedToolRegistry::assemble` applies the
    /// `allowed_tools`/`excluded_tools` policy filter (and MCP scoping) when it
    /// mints the per-agent tool set. Every production caller routes this field
    /// straight into `assemble`, so an unfiltered value here is correct and is
    /// not a policy bypass. Documented explicitly because the neighbouring
    /// `unfiltered_tool_arcs` name implies by contrast that this field is the
    /// filtered one, which has already misled readers into believing built-ins
    /// escaped `allowed_tools`.
    pub tools: Vec<Box<dyn Tool>>,
    /// Structural namespace facts emitted by this registry's canonical builtin
    /// declarations, including applicable tools whose constructors were omitted.
    /// Created per registry build and consumed by binding/assembly; grants and
    /// execution availability still resolve through their existing owners.
    pub reserved_host_names: std::collections::HashSet<String>,
    pub delegate_handle: Option<DelegateParentToolsHandle>,
    pub ask_user_handle: Option<PerToolChannelHandle>,
    pub channel_room_handle: Option<PerToolChannelHandle>,
    pub reaction_handle: PerToolChannelHandle,
    pub poll_handle: Option<PerToolChannelHandle>,
    pub escalate_handle: Option<PerToolChannelHandle>,
    /// The session memory route this factory's memory-starting tools share
    /// (`spawn_subagent` here, and the pipeline `assemble` mints). The sealed
    /// registry keeps it and pins it when its session is pinned to an owner.
    /// `None` when the tool set was not built by this factory.
    pub session_memory: Option<Arc<zeroclaw_tools::session_memory::SessionMemoryRoute>>,
    /// Pre-boxed Arcs eligible for indirect execution (before policy filter).
    /// Used by pipeline construction and skill-scoped builtin elevation.
    /// Direct-only session-prompt tools are deliberately absent.
    pub unfiltered_tool_arcs: Vec<Arc<dyn Tool>>,
    /// The capability slots of the tools this factory registered that start
    /// child operations (delegate, `spawn_subagent`, `send_message_to_peer`, `cron_run`),
    /// so the entry point that owns the registry can bind its capabilities
    /// and principal (`RuntimeCapabilities::prepare_registry`) and those
    /// children run through them.
    pub capability_slots: Vec<crate::composition::CapabilitySlot>,
    /// The exact `DelegateTool` this factory registered, in its concrete type.
    ///
    /// Retained so an owned session can bind its principal to the exact
    /// registered delegate before any child memory tools are built, and so
    /// callers can bind its child registries to their live RPC authority
    /// resolver.
    #[doc(hidden)]
    pub delegate_tool: Option<Arc<DelegateTool>>,
    /// Applied browser settings and execution ceiling for native status queries.
    #[cfg(feature = "tools-external")]
    pub browser_scope: Option<BrowserScope>,
}

impl AllToolsResult {
    /// Wrap an already-built tool vector as `assemble` INPUT, with every
    /// side-channel handle empty. This mints an `AllToolsResult` (the input to
    /// [`crate::tools::scoped::ScopedToolRegistry::assemble`]), NOT a
    /// `ScopedToolRegistry` - it does not touch the seal. Prebuilt inputs have
    /// unknown creator provenance. Use this constructor instead of an exhaustive
    /// literal: the private provenance transport deliberately prevents external
    /// callers from minting native creator identity. Used by the
    /// paths that already own a fixed / pre-filtered tool set (the skill-review
    /// harness, bounded delegation, and the `zeroclaw-eval` replay harness) and
    /// route it through `assemble` only to seal it: they pass `skills: &[]`,
    /// `connect_mcp: false`, `connect_peripherals: false`, so the empty handles
    /// here are never read by the assembly. `pub` (not `pub(crate)`) so the
    /// out-of-crate `zeroclaw-eval` harness can reach it.
    pub fn from_prebuilt_tools(tools: Vec<Box<dyn Tool>>) -> Self {
        Self {
            native_memory: NativeMemoryProjection::default(),
            tools,
            reserved_host_names: std::collections::HashSet::new(),
            delegate_handle: None,
            ask_user_handle: None,
            channel_room_handle: None,
            reaction_handle: Arc::new(RwLock::new(HashMap::new())),
            poll_handle: None,
            session_memory: None,
            escalate_handle: None,
            unfiltered_tool_arcs: Vec::new(),
            capability_slots: Vec::new(),
            delegate_tool: None,
            #[cfg(feature = "tools-external")]
            browser_scope: None,
        }
    }

    pub(crate) fn from_inherited_tools(
        tools: &[Arc<dyn Tool>],
        origins: NativeMemoryOrigins,
        binding: std::sync::Weak<NativeMemoryBinding>,
    ) -> Self {
        let mut built = Self::from_prebuilt_tools(Vec::new());
        built.native_memory.origins = origins;
        built.native_memory.binding = binding;
        built.tools = built.native_memory.wrap_actual_tools(tools);
        built
    }
}

/// Supplied-only construction warms generic parsers on the existing bounded
/// builder stack without constructing native tools or integrations.
pub(crate) fn supplied_registry_base() -> anyhow::Result<AllToolsResult> {
    // The parsers only need warming once per process. Two first builds may
    // both warm them; that is harmless and keeps a failed warmup retryable.
    static WARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARMED.load(std::sync::atomic::Ordering::Acquire) {
        std::thread::Builder::new()
            .stack_size(TOOL_REGISTRY_BUILD_STACK_BYTES)
            .spawn(warm_lazy_regexes)?
            .join()
            .map_err(|_| anyhow::Error::msg("tool parser warmup panicked"))?;
        WARMED.store(true, std::sync::atomic::Ordering::Release);
    }
    Ok(AllToolsResult::from_prebuilt_tools(Vec::new()))
}

/// Resource ownership for one canonical native-memory construction batch.
/// The family origin ledger only holds Weak identity; it never owns this cell.
/// A target is installed once, before any operation starts. Native Tool Arcs
/// and all of their existing captures therefore keep their exact identities.
/// `health_check` and `refresh_embedder` also start use; even an eager probe
/// therefore makes later principal routing fail closed.
pub(crate) struct NativeMemoryBinding {
    original: Arc<dyn Memory>,
    security: Arc<SecurityPolicy>,
    dispatch: Option<Arc<NativeToolPolicy>>,
    routed: std::sync::OnceLock<Arc<dyn Memory>>,
    operation_started: parking_lot::Mutex<bool>,
}

impl NativeMemoryBinding {
    fn new(original: Arc<dyn Memory>, security: Arc<SecurityPolicy>) -> Self {
        Self {
            original,
            security,
            dispatch: None,
            routed: std::sync::OnceLock::new(),
            operation_started: parking_lot::Mutex::new(false),
        }
    }

    fn selected(&self) -> &Arc<dyn Memory> {
        self.routed.get().unwrap_or(&self.original)
    }

    fn begin_operation(&self) -> Arc<dyn Memory> {
        let mut started = self.operation_started.lock();
        *started = true;
        Arc::clone(self.selected())
    }

    fn bind(
        &self,
        original: &Arc<dyn Memory>,
        target: Arc<dyn Memory>,
        security: &Arc<SecurityPolicy>,
    ) -> anyhow::Result<()> {
        let started = self.operation_started.lock();
        anyhow::ensure!(
            Arc::ptr_eq(original, &self.original) && Arc::ptr_eq(security, &self.security),
            "native_memory_binding_owner_mismatch"
        );
        if let Some(current) = self.routed.get() {
            anyhow::ensure!(
                Arc::ptr_eq(current, &target),
                "native_memory_binding_already_routed"
            );
            return Ok(());
        }
        anyhow::ensure!(!*started, "native_memory_binding_operation_already_started");
        self.routed
            .set(target)
            .map_err(|_| anyhow::Error::msg("native_memory_binding_already_routed"))
    }
}

impl zeroclaw_api::attribution::Attributable for NativeMemoryBinding {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        self.selected().role()
    }
    fn alias(&self) -> &str {
        self.selected().alias()
    }
    fn tool_provenance(&self) -> zeroclaw_api::attribution::ToolProvenance {
        self.selected().tool_provenance()
    }
}

// Explicitly forward every override. Relying on a Memory default here could
// replace a backend's scoped lookup or refusal with a different operation.
#[async_trait]
impl Memory for NativeMemoryBinding {
    fn name(&self) -> &str {
        self.selected().name()
    }

    fn principal_scope(&self) -> Option<zeroclaw_api::memory_traits::PrincipalScope> {
        self.selected().principal_scope()
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual.store(key, content, category, session_id).await
    }

    async fn recall_for_prompt(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.recall_for_prompt(query, limit, session_id).await
    }

    async fn recall_for_prompt_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual
            .recall_for_prompt_for_agents(allowed_agent_ids, query, limit, session_id)
            .await
    }

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.recall(query, limit, session_id, since, until).await
    }

    async fn recall_with_options(
        &self,
        query: &str,
        limit: usize,
        options: RecallOptions<'_>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.recall_with_options(query, limit, options).await
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.get(key).await
    }

    async fn get_for_agent(
        &self,
        key: &str,
        agent_id: &str,
    ) -> anyhow::Result<Option<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.get_for_agent(key, agent_id).await
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.list(category, session_id).await
    }

    async fn forget(&self, key: &str) -> anyhow::Result<bool> {
        let actual = self.begin_operation();
        actual.forget(key).await
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> anyhow::Result<bool> {
        let actual = self.begin_operation();
        actual.forget_for_agent(key, agent_id).await
    }

    async fn store_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual
            .store_for_principal(scope, key, content, category, session_id)
            .await
    }

    async fn recall_for_prompt_for_principal(
        &self,
        scope: &PrincipalScope,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual
            .recall_for_prompt_for_principal(scope, query, limit, session_id)
            .await
    }

    async fn recall_for_principal(
        &self,
        scope: &PrincipalScope,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual
            .recall_for_principal(scope, query, limit, session_id, since, until)
            .await
    }

    async fn list_for_principal(
        &self,
        scope: &PrincipalScope,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.list_for_principal(scope, category, session_id).await
    }

    async fn get_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
    ) -> anyhow::Result<Option<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.get_for_principal(scope, key).await
    }

    async fn forget_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
    ) -> anyhow::Result<bool> {
        let actual = self.begin_operation();
        actual.forget_for_principal(scope, key).await
    }

    async fn count_for_principal(&self, scope: &PrincipalScope) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.count_for_principal(scope).await
    }

    async fn export_for_principal(
        &self,
        scope: &PrincipalScope,
        filter: &ExportFilter,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.export_for_principal(scope, filter).await
    }

    async fn purge_namespace_for_principal(
        &self,
        scope: &PrincipalScope,
        namespace: &str,
    ) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.purge_namespace_for_principal(scope, namespace).await
    }

    async fn purge_session_for_principal(
        &self,
        scope: &PrincipalScope,
        session_id: &str,
    ) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.purge_session_for_principal(scope, session_id).await
    }

    async fn purge_namespace(&self, namespace: &str) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.purge_namespace(namespace).await
    }

    async fn purge_session(&self, session_id: &str) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.purge_session(session_id).await
    }

    async fn purge_session_for_agent(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.purge_session_for_agent(session_id, agent_id).await
    }

    async fn purge_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.purge_agent(agent_alias).await
    }

    async fn export_agent(&self, agent_alias: &str) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.export_agent(agent_alias).await
    }

    async fn rename_agent(&self, from: &str, to: &str) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.rename_agent(from, to).await
    }

    async fn count_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.count_agent(agent_alias).await
    }

    async fn count(&self) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.count().await
    }

    async fn health_check(&self) -> bool {
        let actual = self.begin_operation();
        actual.health_check().await
    }

    async fn supersede_for_agent(
        &self,
        superseded_ids: &[String],
        replacement: &str,
        agent_id: &str,
    ) -> anyhow::Result<()> {
        self.begin_operation()
            .supersede_for_agent(superseded_ids, replacement, agent_id)
            .await
    }

    async fn supersede(&self, superseded_ids: &[String], new_id: &str) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual.supersede(superseded_ids, new_id).await
    }

    async fn store_procedural(
        &self,
        messages: &[ProceduralMessage],
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual.store_procedural(messages, session_id).await
    }

    async fn count_in_scope(
        &self,
        namespace: Option<&str>,
        category: Option<&MemoryCategory>,
    ) -> anyhow::Result<u64> {
        let actual = self.begin_operation();
        actual.count_in_scope(namespace, category).await
    }

    async fn stats(&self) -> anyhow::Result<MemoryStats> {
        let actual = self.begin_operation();
        actual.stats().await
    }

    async fn reindex(&self) -> anyhow::Result<usize> {
        let actual = self.begin_operation();
        actual.reindex().await
    }

    fn refresh_embedder(
        &self,
        model_provider: &str,
        api_key: Option<&str>,
        model: &str,
        dimensions: usize,
    ) {
        let actual = self.begin_operation();
        actual.refresh_embedder(model_provider, api_key, model, dimensions)
    }

    async fn recall_namespaced(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual
            .recall_namespaced(namespace, query, limit, session_id, since, until)
            .await
    }

    async fn export(&self, filter: &ExportFilter) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual.export(filter).await
    }

    async fn store_with_metadata(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
    ) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual
            .store_with_metadata(key, content, category, session_id, namespace, importance)
            .await
    }

    async fn store_with_options(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
    ) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual
            .store_with_options(key, content, category, session_id, options)
            .await
    }

    async fn store_with_options_and_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
        agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual
            .store_with_options_and_agent(key, content, category, session_id, options, agent_id)
            .await
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
        agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let actual = self.begin_operation();
        actual
            .store_with_agent(
                key, content, category, session_id, namespace, importance, agent_id,
            )
            .await
    }

    async fn recall_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let actual = self.begin_operation();
        actual
            .recall_for_agents(allowed_agent_ids, query, limit, session_id, since, until)
            .await
    }

    async fn ensure_agent_uuid(&self, alias: &str) -> anyhow::Result<String> {
        let actual = self.begin_operation();
        actual.ensure_agent_uuid(alias).await
    }
}

/// These kinds are stamped only by the actual fixed native constructors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NativeMemoryKind {
    Store,
    Recall,
    Forget,
    Export,
    Purge,
}

pub(crate) struct NativeMemoryOrigin {
    binding: std::sync::Weak<NativeMemoryBinding>,
    pub(crate) kind: NativeMemoryKind,
    actual: std::sync::Weak<dyn Tool>,
}

type NativeMemorySnapshotEntry = (Arc<dyn Tool>, Option<Arc<NativeMemoryOrigin>>);

#[derive(Default)]
struct MemoryOriginRecords {
    native: Vec<Arc<NativeMemoryOrigin>>,
    supplied: Vec<std::sync::Weak<dyn Tool>>,
    #[cfg(test)]
    constructed: Vec<NativeMemoryKind>,
    /// Observations only: weak actual constructor inputs add no policy lifetime.
    #[cfg(test)]
    constructed_policy_chains: Vec<(NativeMemoryKind, Vec<std::sync::Weak<SecurityPolicy>>)>,
}

/// Metadata shares the existing registry family's lifetime, never Tool ownership.
#[derive(Clone, Default)]
#[doc(hidden)]
pub struct NativeMemoryOrigins(Arc<parking_lot::Mutex<MemoryOriginRecords>>);

impl NativeMemoryOrigins {
    /// Root-family construction only: there are no delegated ancestors yet.
    /// Bounded replacements must use `construct_bounded` with their actual chain.
    fn construct(
        &self,
        kind: NativeMemoryKind,
        binding: &Arc<NativeMemoryBinding>,
    ) -> Arc<dyn Tool> {
        self.construct_with_bounded_policies(kind, binding, None)
    }

    pub(crate) fn construct_bounded(
        &self,
        kind: NativeMemoryKind,
        binding: &Arc<NativeMemoryBinding>,
        policies: Arc<delegate::BoundedMemoryPolicyChain>,
    ) -> Arc<dyn Tool> {
        self.construct_with_bounded_policies(kind, binding, Some(policies))
    }

    fn construct_with_bounded_policies(
        &self,
        kind: NativeMemoryKind,
        binding: &Arc<NativeMemoryBinding>,
        policies: Option<Arc<delegate::BoundedMemoryPolicyChain>>,
    ) -> Arc<dyn Tool> {
        let memory: Arc<dyn Memory> = Arc::clone(binding) as Arc<dyn Memory>;
        let security = Arc::clone(&binding.security);
        #[cfg(test)]
        let observed_policies = policies
            .as_ref()
            .map(|chain| chain.weak_policy_observations());
        let actual: Arc<dyn Tool> = match kind {
            NativeMemoryKind::Store => Arc::new(MemoryStoreTool::new(memory, security)),
            NativeMemoryKind::Recall => Arc::new(MemoryRecallTool::new(memory)),
            NativeMemoryKind::Forget => Arc::new(MemoryForgetTool::new(memory, security)),
            NativeMemoryKind::Export => Arc::new(MemoryExportTool::new(memory)),
            NativeMemoryKind::Purge => Arc::new(MemoryPurgeTool::new(memory, security)),
        };
        // Only the sealed creator's actual mutating kinds gain this guard.
        // Neither an arbitrary same-named tool nor a read is reclassified.
        let actual = if matches!(
            kind,
            NativeMemoryKind::Store | NativeMemoryKind::Forget | NativeMemoryKind::Purge
        ) && let Some(policies) = policies
        {
            policies.wrap_act_tool(actual)
        } else {
            actual
        };
        // Wrap before witnessing the Arc. All retained views must still
        // refer to the same native origin when session ownership is pinned.
        let actual = match &binding.dispatch {
            Some(policy) => ArcDelegatingTool::guarded(actual, policy),
            None => actual,
        };
        let witness = Arc::new(NativeMemoryOrigin {
            kind,
            actual: Arc::downgrade(&actual),
            binding: Arc::downgrade(binding),
        });
        let mut records = self.0.lock();
        records
            .native
            .retain(|entry| entry.actual.strong_count() != 0);
        records.native.push(witness);
        #[cfg(test)]
        records.constructed.push(kind);
        #[cfg(test)]
        if let Some(chain) = observed_policies {
            records.constructed_policy_chains.push((kind, chain));
        }
        actual
    }

    pub(crate) fn prove(&self, actual: &Arc<dyn Tool>) -> Option<Arc<NativeMemoryOrigin>> {
        let mut records = self.0.lock();
        records
            .native
            .retain(|entry| entry.actual.strong_count() != 0);
        records
            .native
            .iter()
            .find(|entry| {
                entry.binding.upgrade().is_some()
                    && entry
                        .actual
                        .upgrade()
                        .is_some_and(|owned| Arc::ptr_eq(&owned, actual))
            })
            .cloned()
    }

    pub(crate) fn snapshot(&self, tools: &[Arc<dyn Tool>]) -> Vec<NativeMemorySnapshotEntry> {
        let mut records = self.0.lock();
        records
            .native
            .retain(|entry| entry.actual.strong_count() != 0);
        tools
            .iter()
            .map(|actual| {
                let witness = records
                    .native
                    .iter()
                    .find(|entry| {
                        entry.binding.upgrade().is_some()
                            && entry
                                .actual
                                .upgrade()
                                .is_some_and(|owned| Arc::ptr_eq(&owned, actual))
                    })
                    .cloned();
                (Arc::clone(actual), witness)
            })
            .collect()
    }

    pub(crate) fn mark_supplied(&self, actual: &Arc<dyn Tool>) {
        let mut records = self.0.lock();
        records.supplied.retain(|entry| entry.strong_count() != 0);
        if !records.supplied.iter().any(|entry| {
            entry
                .upgrade()
                .is_some_and(|owned| Arc::ptr_eq(&owned, actual))
        }) {
            records.supplied.push(Arc::downgrade(actual));
        }
    }

    pub(crate) fn is_supplied(&self, actual: &Arc<dyn Tool>) -> bool {
        let mut records = self.0.lock();
        records.supplied.retain(|entry| entry.strong_count() != 0);
        records.supplied.iter().any(|entry| {
            entry
                .upgrade()
                .is_some_and(|owned| Arc::ptr_eq(&owned, actual))
        })
    }
}

/// Per-view wrapper identity points to the SAME creator witness as the parent
/// handle. The private pointer key never establishes native origin by itself.
impl AllToolsResult {
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn with_tools_for_test(tools: Vec<Box<dyn Tool>>) -> Self {
        Self {
            native_memory: Default::default(),
            tools,
            reserved_host_names: std::collections::HashSet::new(),
            delegate_handle: None,
            ask_user_handle: None,
            reaction_handle: Arc::new(RwLock::new(HashMap::new())),
            poll_handle: None,
            session_memory: None,
            escalate_handle: None,
            channel_room_handle: None,
            unfiltered_tool_arcs: Vec::new(),
            capability_slots: Vec::new(),
            delegate_tool: None,
            #[cfg(feature = "tools-external")]
            browser_scope: None,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn into_native_memory_origins_for_test(self) -> NativeMemoryOrigins {
        self.native_memory.origins
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn prove_native_memory_routed_for_test(
        &self,
        actual: &Arc<dyn Tool>,
    ) -> Option<NativeMemoryBindingForTest> {
        self.native_memory
            .origins
            .prove(actual)
            .and_then(|origin| origin.binding.upgrade())
            .map(NativeMemoryBindingForTest)
    }
}

#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub struct NativeMemoryBindingForTest(Arc<NativeMemoryBinding>);

#[cfg(any(test, feature = "test-util"))]
impl NativeMemoryBindingForTest {
    pub fn routed(&self) -> Option<&Arc<dyn Memory>> {
        self.0.routed.get()
    }
}

#[derive(Default)]
pub(crate) struct NativeMemoryProjection {
    pub(crate) origins: NativeMemoryOrigins,
    wrappers: HashMap<usize, MemoryWrapperOrigin>,
    binding: std::sync::Weak<NativeMemoryBinding>,
}

struct MemoryWrapperOrigin {
    wrapper: std::sync::Weak<dyn Tool>,
    actual: std::sync::Weak<dyn Tool>,
    native_memory: Option<Arc<NativeMemoryOrigin>>,
    supplied: bool,
}

impl NativeMemoryProjection {
    fn key(tool: &dyn Tool) -> usize {
        tool as *const dyn Tool as *const () as usize
    }

    pub(crate) fn wrap_actual_tools(&mut self, tools: &[Arc<dyn Tool>]) -> Vec<Box<dyn Tool>> {
        tools
            .iter()
            .map(|actual| {
                let witness = self.origins.prove(actual);
                let supplied = self.origins.is_supplied(actual);
                self.publish(Arc::clone(actual), witness, supplied)
            })
            .collect()
    }

    pub(crate) fn publish(
        &mut self,
        actual: Arc<dyn Tool>,
        witness: Option<Arc<NativeMemoryOrigin>>,
        supplied: bool,
    ) -> Box<dyn Tool> {
        if witness.is_none() && !supplied {
            return ArcDelegatingTool::boxed(actual);
        }
        let wrapper: Arc<dyn Tool> = Arc::new(ArcToolRef(Arc::clone(&actual)));
        let boxed: Box<dyn Tool> = Box::new(ArcToolRef(Arc::clone(&wrapper)));
        self.wrappers.insert(
            Self::key(boxed.as_ref()),
            MemoryWrapperOrigin {
                wrapper: Arc::downgrade(&wrapper),
                actual: Arc::downgrade(&actual),
                native_memory: witness,
                supplied,
            },
        );
        boxed
    }

    pub(crate) fn take(
        &mut self,
        tool: &dyn Tool,
    ) -> (Option<Arc<dyn Tool>>, Option<Arc<NativeMemoryOrigin>>, bool) {
        let Some(entry) = self.wrappers.remove(&Self::key(tool)) else {
            return (None, None, false);
        };
        // The private wrapper is strongly owned only by the original Box.
        // Removing that Box expires this witness, so allocator address reuse
        // cannot promote a replacement Box or replay its creator metadata.
        let (Some(wrapper), Some(actual)) = (entry.wrapper.upgrade(), entry.actual.upgrade())
        else {
            return (None, None, false);
        };
        drop(wrapper);
        (Some(actual), entry.native_memory, entry.supplied)
    }

    /// Whether a sealed entry is the published view of a source-supplied tool.
    pub(crate) fn is_supplied_entry(&self, tool: &dyn Tool) -> bool {
        self.wrappers
            .get(&Self::key(tool))
            .is_some_and(|entry| entry.supplied && entry.wrapper.upgrade().is_some())
    }

    pub(crate) fn retains_source(
        &self,
        tools: &[Box<dyn Tool>],
        candidate: &Arc<dyn Tool>,
    ) -> bool {
        tools.iter().any(|tool| {
            self.wrappers
                .get(&Self::key(tool.as_ref()))
                .is_some_and(|entry| {
                    entry.supplied
                        && entry.wrapper.upgrade().is_some()
                        && entry
                            .actual
                            .upgrade()
                            .is_some_and(|actual| Arc::ptr_eq(&actual, candidate))
                })
        })
    }

    pub(crate) fn retain(&mut self, tools: &[Box<dyn Tool>]) {
        let live: std::collections::HashSet<_> =
            tools.iter().map(|tool| Self::key(tool.as_ref())).collect();
        self.wrappers.retain(|key, _| live.contains(key));
    }
}

fn runtime_for_all_tools(
    root_config: &zeroclaw_config::schema::Config,
    tui_env: Option<&HashMap<String, String>>,
) -> anyhow::Result<Arc<dyn RuntimeAdapter>> {
    let tui_path = tui_env.and_then(|env| env.get("PATH")).map(OsStr::new);
    Ok(Arc::from(
        zeroclaw_config::platform::create_runtime_with_path(&root_config.runtime, tui_path)?,
    ))
}

/// Create full tool registry including memory tools and optional Composio
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
pub fn all_tools(
    config: Arc<Config>,
    security: &Arc<SecurityPolicy>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    agent_alias: &str,
    memory: Arc<dyn Memory>,
    composio_key: Option<&str>,
    composio_entity_id: Option<&str>,
    browser_config: &zeroclaw_config::schema::BrowserConfig,
    http_config: &zeroclaw_config::schema::HttpRequestConfig,
    web_fetch_config: &zeroclaw_config::schema::WebFetchConfig,
    workspace_dir: &std::path::Path,
    agents: &HashMap<String, AliasedAgentConfig>,
    fallback_api_key: Option<&str>,
    root_config: &zeroclaw_config::schema::Config,
    canvas_store: Option<CanvasStore>,
    is_subagent_caller: bool,
    tui_env: Option<HashMap<String, String>>,
) -> anyhow::Result<AllToolsResult> {
    let runtime = runtime_for_all_tools(root_config, tui_env.as_ref())?;
    all_tools_with_runtime(
        config,
        security,
        risk_profile,
        agent_alias,
        runtime,
        memory,
        composio_key,
        composio_entity_id,
        browser_config,
        http_config,
        web_fetch_config,
        workspace_dir,
        agents,
        fallback_api_key,
        root_config,
        canvas_store,
        is_subagent_caller,
        tui_env,
        None,
        None,
        None,
    )
}

/// Peer groups that include `agent_alias`, cloned from `config`. Used as the
/// live resolver body for `send_via` authority (and the snapshot fallback).
fn filter_agent_peer_groups(
    config: &Config,
    agent_alias: &str,
) -> HashMap<String, zeroclaw_config::multi_agent::PeerGroupConfig> {
    config
        .peer_groups
        .iter()
        .filter(|(_, pg)| pg.agents.iter().any(|a| a.as_str() == agent_alias))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

struct RuntimeShellAssembly {
    shell_tool: ShellTool,
    sandbox: Arc<dyn Sandbox>,
}

/// Adapts the runtime's canonical per-agent sandbox to the Git tool without
/// making the lower-level tools crate depend on the runtime crate.
struct RuntimeGitCommandBoundary {
    sandbox: Arc<dyn Sandbox>,
    runtime_kind: zeroclaw_config::schema::RuntimeKind,
}

impl GitCommandBoundary for RuntimeGitCommandBoundary {
    fn wrap_command(&self, command: &mut std::process::Command) -> anyhow::Result<()> {
        if self.runtime_kind == zeroclaw_config::schema::RuntimeKind::Docker {
            anyhow::bail!(crate::i18n::get_required_cli_string(
                "tool-git-operations-error-docker-runtime-write-unsupported"
            ));
        }
        self.sandbox
            .wrap_command(command)
            .map_err(anyhow::Error::from)
    }
}

/// Pair the canonical runtime kind with one shared sandbox instance for every
/// runtime-backed executor assembled by the production tool registry.
fn runtime_shell_assembly(
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    root_config: &Config,
) -> RuntimeShellAssembly {
    let sandbox_cfg = risk_profile.sandbox_config();
    let sandbox_policy = SandboxPolicy::from_risk_profile(risk_profile, &security.workspace_dir);
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from);
    let forbidden = security
        .forbidden_paths
        .iter()
        .map(|raw| {
            if let Some(rest) = raw.strip_prefix("~/") {
                match &home {
                    Some(home) => home.join(rest),
                    None => std::path::PathBuf::from(raw),
                }
            } else if raw == "~" {
                home.clone()
                    .unwrap_or_else(|| std::path::PathBuf::from(raw))
            } else {
                // Relative deny entries resolve against the workspace, as
                // the application-layer policy resolves them.
                security.workspace_dir.join(raw)
            }
        })
        .collect();
    let sandbox_extra_roots = crate::security::SandboxExtraRoots {
        read_write: security.allowed_roots.clone(),
        read_only: security.allowed_roots_read_only.clone(),
        write_only: security.allowed_roots_write_only.clone(),
        forbidden,
    };
    let sandbox = create_sandbox(
        &sandbox_cfg,
        &sandbox_policy,
        root_config.runtime.kind,
        Some(&security.workspace_dir),
        &sandbox_extra_roots,
    );
    let sandbox: Arc<dyn Sandbox> = Arc::new(task_ssh_sandbox::TaskSshSandbox::new(sandbox));
    let shell_tool = ShellTool::new_with_sandbox(security, runtime, sandbox.clone());
    RuntimeShellAssembly {
        shell_tool,
        sandbox,
    }
}

/// Assemble a shell tool through the same runtime/sandbox ownership seam used
/// by the production registry.
#[must_use]
pub fn shell_tool_for_runtime(
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    root_config: &Config,
) -> ShellTool {
    runtime_shell_assembly(security, runtime, risk_profile, root_config).shell_tool
}

#[cfg(feature = "plugins-wasm")]
pub(crate) use crate::plugin_runtime::plugin_egress_service;
#[cfg(feature = "plugins-wasm")]
#[doc(hidden)]
pub use crate::plugin_runtime::plugin_host_services;
#[cfg(all(test, feature = "plugins-wasm"))]
use crate::plugin_runtime::plugin_tls_secret_properties;

/// Host services for a registry that serves `dispatch.wake`, plus the slot its
/// tools read inherited capabilities from.
///
/// Only a tool registry can serve a wake: the guest boundary requires a
/// `ToolExecute` frame, so a channel or skill instance built through
/// [`plugin_host_services`] keeps the fail-closed `Unavailable` wake service and
/// never gains dispatch reach.
///
/// The returned slot must be pushed onto the registry's `capability_slots` so
/// the entry point that owns this build binds the capabilities and principal a
/// woken turn inherits. Unbound, the woken turn resolves its own sources, which
/// is the pre-capability behavior rather than a widening.
#[cfg(feature = "plugins-wasm")]
pub(crate) fn plugin_host_services_with_wake(
    host: Arc<zeroclaw_plugins::host::PluginHost>,
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
) -> (
    zeroclaw_plugins::services::PluginHostServices,
    crate::composition::CapabilitySlot,
) {
    // A live daemon handle and a fallback snapshot are mutually exclusive, so
    // the backend never retains two config sources either.
    let fallback_config = live_config.is_none().then(|| Arc::clone(&config));
    let backend = plugin_wake::RuntimeAgentWakeBackend::new(
        fallback_config,
        live_config.clone(),
        execution_capability,
    );
    let slot = backend.capabilities_slot();
    let services = plugin_host_services(host, config, live_config)
        .with_wake(zeroclaw_plugins::services::AgentWakeService::new(backend));
    (services, slot)
}

/// Stack reserved for the dedicated registry-builder thread. The registry
/// build is a deep synchronous subtree — ~100 tool constructors plus 18
/// full-`Config` clones — measured at ~1.5–1.7 MiB of stack on x86_64 Linux
/// debug builds, with Windows frames some 10–25% larger. Reserving roughly
/// twice the measured worst case keeps the builder off every caller's stack
/// budget without itself becoming a new cliff.
const TOOL_REGISTRY_BUILD_STACK_BYTES: usize = 4 * 1024 * 1024;

/// Force-compile the process-global lazy regexes used on the turn path.
///
/// A cold `regex` compile descends through ~40 `regex_automata` NFA compiler
/// frames. `scrub_credentials` reaches `SENSITIVE_KV_REGEX` from deep inside
/// the turn loop (`make_query_summary` → memory rendering), so a first-turn
/// compile lands that recursion on the turn's stack. Every turn path builds
/// a tool registry first, so warming them here — on the registry-builder
/// thread, before any turn stack exists — keeps the recursion off every
/// caller. Runs at most once per process.
fn warm_lazy_regexes() {
    std::sync::LazyLock::force(&crate::agent::turn::redact::SENSITIVE_KV_REGEX);
    std::sync::LazyLock::force(&crate::agent::turn::redact::SENSITIVE_KEY_REGEX);
    std::sync::LazyLock::force(&crate::agent::turn::redact::URL_USERINFO_REGEX);
    std::sync::LazyLock::force(&crate::agent::turn::redact::CREDENTIAL_QUERY_REGEX);
    std::sync::LazyLock::force(&crate::agent::loop_::IMAGE_DATA_URI_REGEX);
    zeroclaw_providers::multimodal::warm_lazy_regexes();
}

/// Create the full tool registry on a dedicated builder thread.
///
/// The registry build is the deepest synchronous subtree reachable from
/// `session/new` and from every turn path. Built inline it consumed the RPC
/// caller's stack down to a few KiB of the 2 MiB `session/new` regression
/// budget, so any change deepening it overflowed Windows debug builds. The
/// build now runs on a thread with its own explicit stack; the caller's
/// stack pays only the cheap per-call prep below.
///
/// Ordering and panic semantics are unchanged: the caller blocks until the
/// registry is built (as the inline build did), and a builder panic is
/// resumed on the caller's thread. A scoped thread keeps the borrowed
/// parameters (`browser_config`/`http_config`/`web_fetch_config`/`agents`/
/// `root_config`) semantically independent at the API boundary while avoiding
/// deep clones on the caller's limited stack.
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
pub fn all_tools_with_runtime(
    config: Arc<Config>,
    security: &Arc<SecurityPolicy>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    memory: Arc<dyn Memory>,
    composio_key: Option<&str>,
    composio_entity_id: Option<&str>,
    browser_config: &zeroclaw_config::schema::BrowserConfig,
    http_config: &zeroclaw_config::schema::HttpRequestConfig,
    web_fetch_config: &zeroclaw_config::schema::WebFetchConfig,
    workspace_dir: &std::path::Path,
    agents: &HashMap<String, AliasedAgentConfig>,
    fallback_api_key: Option<&str>,
    root_config: &zeroclaw_config::schema::Config,
    canvas_store: Option<CanvasStore>,
    is_subagent_caller: bool,
    tui_env: Option<HashMap<String, String>>,
    sop_engine: Option<SopEngineHandle>,
    sop_audit: Option<SopAuditHandle>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
) -> anyhow::Result<AllToolsResult> {
    all_tools_with_runtime_and_acp_sessions(
        config,
        security,
        risk_profile,
        agent_alias,
        runtime,
        memory,
        composio_key,
        composio_entity_id,
        browser_config,
        http_config,
        web_fetch_config,
        workspace_dir,
        agents,
        fallback_api_key,
        root_config,
        canvas_store,
        is_subagent_caller,
        tui_env.map(Arc::new),
        sop_engine,
        sop_audit,
        live_config,
        None,
    )
}

/// Build the registry on its dedicated stack with lifecycle and ACP context.
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
#[doc(hidden)]
pub fn all_tools_with_runtime_context(
    config: Arc<Config>,
    security: &Arc<SecurityPolicy>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    memory: Arc<dyn Memory>,
    composio_key: Option<&str>,
    composio_entity_id: Option<&str>,
    browser_config: &zeroclaw_config::schema::BrowserConfig,
    http_config: &zeroclaw_config::schema::HttpRequestConfig,
    web_fetch_config: &zeroclaw_config::schema::WebFetchConfig,
    workspace_dir: &std::path::Path,
    agents: &HashMap<String, AliasedAgentConfig>,
    fallback_api_key: Option<&str>,
    root_config: &zeroclaw_config::schema::Config,
    canvas_store: Option<CanvasStore>,
    is_subagent_caller: bool,
    tui_env: Option<ForwardedEnvironment>,
    sop_engine: Option<SopEngineHandle>,
    sop_audit: Option<SopAuditHandle>,
    // Live config handle for `send_via` peer-group authority. `Some` from the
    // channel daemon (so reloads take effect); `None` for one-shot / non-channel
    // callers, which fall back to a snapshot of `root_config`.
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
    acp_sessions: Option<AcpSessionReadView>,
) -> anyhow::Result<AllToolsResult> {
    let owner = memory.principal_scope();
    #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
    let late_trace = late_tool_search_observer::capture();
    let builder = move || {
        #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
        let _late_guard = late_tool_search_observer::enter_builder(late_trace);
        // Warm the lazy regexes BEFORE the registry build and BEFORE any
        // turn can start: LazyLock runs the initializer on whichever thread
        // reaches it first, so a turn racing an un-joined warmup would
        // compile the regex (a ~40-frame regex_automata recursion) on the
        // turn's own stack. Doing this first on the builder thread also
        // means the compile never lands on a turn stack; it costs one
        // cold-process delay of a few hundred milliseconds, once.
        warm_lazy_regexes();
        all_tools_with_runtime_on_thread(
            config,
            security,
            risk_profile,
            agent_alias,
            runtime,
            memory,
            composio_key,
            composio_entity_id,
            browser_config,
            http_config,
            web_fetch_config,
            workspace_dir,
            agents,
            fallback_api_key,
            root_config,
            canvas_store,
            is_subagent_caller,
            tui_env,
            sop_engine,
            sop_audit,
            live_config,
            execution_capability,
            acp_sessions,
        )
    };
    std::thread::scope(|scope| -> anyhow::Result<AllToolsResult> {
        let handle = std::thread::Builder::new()
            .name("zeroclaw-tool-registry".into())
            .stack_size(TOOL_REGISTRY_BUILD_STACK_BYTES)
            .spawn_scoped(scope, builder)
            .map_err(|error| {
                anyhow::Error::msg(format!(
                    "failed to spawn tool-registry builder thread: {error}"
                ))
            })?;
        let result = match handle.join() {
            Ok(result) => result,
            // Preserve the inline build's panic semantics: a builder panic is
            // resumed on the caller's thread exactly as if it had unwound
            // through the caller's frames.
            Err(panic) => std::panic::resume_unwind(panic),
        }?;
        // Child runs and cross-agent SOP steps arrive with already-private
        // memory and never pass through Agent's later session routing. Bind
        // the same delegate instance its canonical name and aliases retain.
        if let (Some(owner), Some(delegate)) = (owner, result.delegate_tool.as_ref()) {
            delegate.bind_principal_scope(owner)?;
        }
        Ok(result)
    })
}

/// Create the full tool registry with an optional ACP session read view.
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
pub fn all_tools_with_runtime_and_acp_sessions(
    config: Arc<Config>,
    security: &Arc<SecurityPolicy>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    memory: Arc<dyn Memory>,
    composio_key: Option<&str>,
    composio_entity_id: Option<&str>,
    browser_config: &zeroclaw_config::schema::BrowserConfig,
    http_config: &zeroclaw_config::schema::HttpRequestConfig,
    web_fetch_config: &zeroclaw_config::schema::WebFetchConfig,
    workspace_dir: &std::path::Path,
    agents: &HashMap<String, AliasedAgentConfig>,
    fallback_api_key: Option<&str>,
    root_config: &zeroclaw_config::schema::Config,
    canvas_store: Option<CanvasStore>,
    is_subagent_caller: bool,
    tui_env: Option<ForwardedEnvironment>,
    sop_engine: Option<SopEngineHandle>,
    sop_audit: Option<SopAuditHandle>,
    // Live config handle for `send_via` peer-group authority. `Some` from the
    // channel daemon (so reloads take effect); `None` for one-shot / non-channel
    // callers, which fall back to a snapshot of `root_config`.
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    acp_sessions: Option<AcpSessionReadView>,
) -> anyhow::Result<AllToolsResult> {
    all_tools_with_runtime_context(
        config,
        security,
        risk_profile,
        agent_alias,
        runtime,
        memory,
        composio_key,
        composio_entity_id,
        browser_config,
        http_config,
        web_fetch_config,
        workspace_dir,
        agents,
        fallback_api_key,
        root_config,
        canvas_store,
        is_subagent_caller,
        tui_env,
        sop_engine,
        sop_audit,
        live_config,
        None,
        acp_sessions,
    )
}

/// Create the managed registry while carrying the authority-backed execution
/// capability into tools that can start work for another target alias.
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
pub fn all_tools_with_runtime_and_execution_capability(
    config: Arc<Config>,
    security: &Arc<SecurityPolicy>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    memory: Arc<dyn Memory>,
    composio_key: Option<&str>,
    composio_entity_id: Option<&str>,
    browser_config: &zeroclaw_config::schema::BrowserConfig,
    http_config: &zeroclaw_config::schema::HttpRequestConfig,
    web_fetch_config: &zeroclaw_config::schema::WebFetchConfig,
    workspace_dir: &std::path::Path,
    agents: &HashMap<String, AliasedAgentConfig>,
    fallback_api_key: Option<&str>,
    root_config: &zeroclaw_config::schema::Config,
    canvas_store: Option<CanvasStore>,
    is_subagent_caller: bool,
    tui_env: Option<HashMap<String, String>>,
    sop_engine: Option<SopEngineHandle>,
    sop_audit: Option<SopAuditHandle>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
) -> anyhow::Result<AllToolsResult> {
    all_tools_with_runtime_context(
        config,
        security,
        risk_profile,
        agent_alias,
        runtime,
        memory,
        composio_key,
        composio_entity_id,
        browser_config,
        http_config,
        web_fetch_config,
        workspace_dir,
        agents,
        fallback_api_key,
        root_config,
        canvas_store,
        is_subagent_caller,
        tui_env.map(Arc::new),
        sop_engine,
        sop_audit,
        live_config,
        execution_capability,
        None,
    )
}

fn native_dispatch_policy(
    live: Option<&zeroclaw_config::live::LiveConfigHandle>,
    capability: Option<&AgentExecutionCapability>,
    agent_alias: &str,
    config: &Config,
    security: &Arc<SecurityPolicy>,
) -> anyhow::Result<Option<Arc<NativeToolPolicy>>> {
    let authority = capability.map(AgentExecutionCapability::config_handle);
    if let (Some(source), Some(owner)) = (live, &authority) {
        anyhow::ensure!(
            source.same_storage(owner),
            "native tool policy source mismatch"
        );
    }
    // A standalone tool collection may use a live handle for an unrelated
    // service (e.g. download settings) without having an agent policy.
    if capability.is_none()
        && config.agent(agent_alias).is_none()
        && security.config_path.is_none()
        && security.data_dir.is_none()
        && security.risk_profile_name.is_empty()
        && live.is_none_or(|handle| handle.read_recursive().agent(agent_alias).is_none())
    {
        return Ok(None);
    }
    let Some(live) = authority.or_else(|| live.cloned()) else {
        return Ok(None);
    };
    let policy = if capability.is_some_and(|cap| cap.owns_scheduled_policy(agent_alias, security)) {
        NativeToolPolicy::for_scheduled_run(live, agent_alias, config, Arc::clone(security))?
    } else {
        NativeToolPolicy::new(live, agent_alias, config, Arc::clone(security))
    };
    Ok(Some(Arc::new(policy)))
}

/// Rebuild both path checks around the same narrowed policy. No tools are
/// looked up by name and the original registry's admission remains in force.
fn guarded_native_path<T: Tool + 'static>(
    security: &Arc<SecurityPolicy>,
    policy: Option<&Arc<NativeToolPolicy>>,
    mode: PathAccessMode,
    make: impl Fn(Arc<SecurityPolicy>) -> T + Send + Sync + 'static,
) -> Arc<dyn Tool> {
    let build = move |policy: Arc<SecurityPolicy>| {
        PathGuardedTool::new(make(Arc::clone(&policy)), policy, mode)
    };
    Arc::new(
        RateLimitedTool::new(build(Arc::clone(security)), Arc::clone(security))
            .with_dispatch_policy(policy, move |_, policy| Ok(build(policy))),
    )
}

/// Registry build body; runs on the dedicated builder thread.
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
fn all_tools_with_runtime_on_thread(
    config: Arc<Config>,
    security: &Arc<SecurityPolicy>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    memory: Arc<dyn Memory>,
    composio_key: Option<&str>,
    composio_entity_id: Option<&str>,
    _browser_config: &zeroclaw_config::schema::BrowserConfig,
    http_config: &zeroclaw_config::schema::HttpRequestConfig,
    web_fetch_config: &zeroclaw_config::schema::WebFetchConfig,
    workspace_dir: &std::path::Path,
    agents: &HashMap<String, AliasedAgentConfig>,
    fallback_api_key: Option<&str>,
    root_config: &zeroclaw_config::schema::Config,
    canvas_store: Option<CanvasStore>,
    is_subagent_caller: bool,
    tui_env: Option<ForwardedEnvironment>,
    sop_engine: Option<SopEngineHandle>,
    sop_audit: Option<SopAuditHandle>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
    acp_sessions: Option<AcpSessionReadView>,
) -> anyhow::Result<AllToolsResult> {
    #[cfg(feature = "tools-external")]
    let browser_config = _browser_config;
    let has_shell_access = runtime.has_shell_access();
    let persistent_writes = runtime.has_filesystem_access();
    let RuntimeShellAssembly {
        shell_tool,
        sandbox,
    } = runtime_shell_assembly(security.clone(), runtime.clone(), risk_profile, root_config);
    sandbox.check_initialization().map_err(|error| {
        let context = format!("agents.{agent_alias}: {error}");
        anyhow::Error::new(error).context(context)
    })?;
    #[cfg(any(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    let coding_cli_executor = coding_cli_executor::RuntimeCodingCliExecutor::shared(
        runtime.clone(),
        sandbox.clone(),
        root_config.runtime.kind == zeroclaw_config::schema::RuntimeKind::Native,
    );
    // Keep a shared runtime adapter available after constructing ShellTool.
    // Independent agentic delegates use it later to build the target-owned tool
    // registry; bounded delegates continue to use the parent `tool_arcs`
    // snapshot below.
    // The `root_config`-derived tools below share ONE snapshot `Arc` instead
    // of each taking a full `Config` clone: registry construction (per agent
    // build and per channel-message turn) previously paid three deep copies.
    let root_config_shared = Arc::new(root_config.clone());
    let dispatch = native_dispatch_policy(
        live_config.as_ref(),
        execution_capability.as_ref(),
        agent_alias,
        root_config,
        security,
    )?;
    // One route for the tools here that start memory work of their own; the
    // sealed registry pins it when its session is pinned to an owner.
    let session_memory = Arc::new(
        zeroclaw_tools::session_memory::SessionMemoryRoute::with_dispatch_policy(dispatch.as_ref()),
    );
    // A registry built over memory that is already an owner's plane (a
    // delegated target, a SOP step, or a child run of an owned session)
    // belongs to that owner from the start. Pin its route now: nothing pins
    // it later, and an empty route reads as an unowned session, so its
    // spawner and pipeline would fall back to the agent's shared memory.
    if memory.principal_scope().is_some() {
        let pinned = session_memory.pin(Arc::clone(&memory), Arc::clone(security));
        debug_assert!(pinned.is_ok(), "a fresh route holds no other handle");
    }
    let mut capability_slots = Vec::new();
    let mut native_memory = NativeMemoryProjection::default();
    let memory_origins = native_memory.origins.clone();
    let memory_binding = std::sync::OnceLock::<Arc<NativeMemoryBinding>>::new();
    let mut construct_memory = |kind| {
        let binding = memory_binding.get_or_init(|| {
            let mut binding = NativeMemoryBinding::new(Arc::clone(&memory), Arc::clone(security));
            binding.dispatch = dispatch.clone();
            Arc::new(binding)
        });
        native_memory.binding = Arc::downgrade(binding);
        memory_origins.construct(kind, binding)
    };
    let mut tool_arcs: Vec<Arc<dyn Tool>> = Vec::new();
    // Guard before the first Arc is captured, including by nested tools.
    // Projected tools carry a typed dispatch policy themselves. Memory
    // constructors install the guard before minting their origin witness.
    // A subsystem port hands over plain tools, so each one is guarded here.
    let guard_static = |tool: Arc<dyn Tool>| match &dispatch {
        Some(source) => ArcDelegatingTool::guarded(tool, source),
        None => tool,
    };
    let mut reserved_host_names = std::collections::HashSet::new();
    reserve_deferred_host_names(root_config, &mut reserved_host_names);
    macro_rules! select_tool {
        ($name:expr) => {
            select_declared_builtin_tool(&root_config.tools, &mut reserved_host_names, $name)
        };
    }
    macro_rules! register_tool {
        ($name:expr, $constructor:expr) => {
            register_tool!($name, guard_static($constructor), policy_bound);
        };
        ($name:expr, $constructor:expr, policy_bound) => {
            register_builtin_tool(
                &root_config.tools,
                &mut tool_arcs,
                &mut reserved_host_names,
                $name,
                || $constructor,
            );
        };
    }
    if has_shell_access {
        register_tool!(
            "shell",
            Arc::new(
                RateLimitedTool::new(
                    shell_tool
                        .with_timeout_secs(security.effective_shell_timeout_secs(root_config))
                        .with_shared_tui_env(tui_env)
                        .with_persistent_writes(persistent_writes),
                    security.clone(),
                )
                .with_dispatch_policy(dispatch.as_ref(), ShellTool::for_dispatch)
            ),
            policy_bound
        );
    } else {
        // No shell on this runtime: keep the name reserved so a plugin cannot
        // claim it, but expose no tool that could only fail.
        let _ = select_tool!("shell");
    }
    register_tool!(
        "file_read",
        guarded_native_path(
            security,
            dispatch.as_ref(),
            PathAccessMode::Read,
            move |policy| { FileReadTool::new_with_persistence(policy, persistent_writes) }
        ),
        policy_bound
    );
    register_tool!(
        "deliver_file",
        guarded_native_path(
            security,
            dispatch.as_ref(),
            PathAccessMode::Read,
            DeliverFileTool::new
        ),
        policy_bound
    );
    register_tool!(
        "file_write",
        guarded_native_path(
            security,
            dispatch.as_ref(),
            PathAccessMode::Write,
            move |policy| { FileWriteTool::new_with_persistence(policy, persistent_writes) }
        ),
        policy_bound
    );
    register_tool!(
        "file_edit",
        guarded_native_path(
            security,
            dispatch.as_ref(),
            PathAccessMode::Write,
            move |policy| { FileEditTool::new_with_persistence(policy, persistent_writes) }
        ),
        policy_bound
    );
    register_tool!(
        "glob_search",
        guarded_native_path(
            security,
            dispatch.as_ref(),
            PathAccessMode::Legacy,
            GlobSearchTool::new
        ),
        policy_bound
    );
    register_tool!(
        "content_search",
        guarded_native_path(
            security,
            dispatch.as_ref(),
            PathAccessMode::Legacy,
            ContentSearchTool::new
        ),
        policy_bound
    );
    let cron_request = crate::ports::cron::CronToolBuildRequest {
        config: &config,
        root_config_shared: &root_config_shared,
        security,
        agent_alias,
        runtime: &runtime,
        execution_capability: execution_capability.clone(),
        has_shell_access,
    };
    let cron_port = crate::ports::cron::cron_port();
    cron_port.register_cron_tools(
        &cron_request,
        &mut |name| select_tool!(name),
        &mut |tool| tool_arcs.push(guard_static(tool)),
        &mut |slot| capability_slots.push(slot),
    );
    register_tool!(
        "memory_store",
        construct_memory(NativeMemoryKind::Store),
        policy_bound
    );
    register_tool!(
        "memory_recall",
        construct_memory(NativeMemoryKind::Recall),
        policy_bound
    );
    register_tool!(
        "memory_forget",
        construct_memory(NativeMemoryKind::Forget),
        policy_bound
    );
    register_tool!(
        "memory_export",
        construct_memory(NativeMemoryKind::Export),
        policy_bound
    );
    register_tool!(
        "memory_purge",
        construct_memory(NativeMemoryKind::Purge),
        policy_bound
    );
    cron_port.register_schedule_tool(&cron_request, &mut |name| select_tool!(name), &mut |tool| {
        tool_arcs.push(guard_static(tool))
    });
    register_tool!("spawn_subagent", {
        let tool = SpawnSubagentTool::new(
            Arc::clone(&root_config_shared),
            agent_alias,
            security.clone(),
        )
        .with_subagent_caller(is_subagent_caller)
        .with_execution_capability(execution_capability.clone())
        .with_session_memory(Arc::clone(&session_memory));
        capability_slots.push(tool.capabilities_slot());
        Arc::new(tool)
    });
    register_tool!("send_message_to_peer", {
        let tool = SendMessageToPeerTool::new_with_live_config_security_and_capability(
            Arc::clone(&root_config_shared),
            agent_alias,
            live_config.clone(),
            security.clone(),
            execution_capability.clone(),
        );
        capability_slots.push(tool.capabilities_slot());
        Arc::new(tool)
    });
    register_tool!(
        "model_routing_config",
        Arc::new(ModelRoutingConfigTool::new(
            config.clone(),
            security.clone(),
        ))
    );
    if !is_subagent_caller {
        register_tool!(
            "model_switch",
            Arc::new(ModelSwitchTool::new(security.clone(), config.clone()))
        );
    }
    register_tool!(
        "proxy_config",
        Arc::new(ProxyConfigTool::new(config.clone(), security.clone()))
    );
    register_tool!(
        "git_operations",
        Arc::new(GitOperationsTool::new_with_command_boundary(
            security.clone(),
            Arc::new(RuntimeGitCommandBoundary {
                sandbox: sandbox.clone(),
                runtime_kind: root_config.runtime.kind,
            }),
        ))
    );
    #[cfg(feature = "tools-external")]
    register_tool!(
        "pushover",
        Arc::new(PushoverTool::new(
            security.clone(),
            workspace_dir.to_path_buf(),
        ))
    );
    register_tool!("calculator", Arc::new(CalculatorTool::new()));
    #[cfg(feature = "tools-external")]
    register_tool!("weather", Arc::new(WeatherTool::new()));
    register_tool!(
        "canvas",
        Arc::new(CanvasTool::new(canvas_store.unwrap_or_default()))
    );
    register_tool!("TodoWrite", Arc::new(TodoWriteTool::new()));

    // Register discord_search if any configured Discord alias has
    // archive enabled. Multiple Discord aliases are supported (one per
    // bot/server set); the search tool reads from a shared archive DB
    // so it's enabled when at least one alias archives.
    if root_config.channels.discord.values().any(|d| d.archive) && select_tool!("discord_search") {
        match zeroclaw_memory::SqliteMemory::new_named("sqlite", &config.data_dir, "discord") {
            Ok(discord_mem) => {
                register_tool!(
                    "discord_search",
                    Arc::new(DiscordSearchTool::new(Arc::new(discord_mem)))
                );
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "discord_search: failed to open discord.db"
                );
            }
        }
    }

    // email_search — registered when at least one email channel is enabled
    #[cfg(feature = "tools-external")]
    if root_config
        .channels
        .email
        .values()
        .any(|channel| channel.enabled)
        && (select_tool!("email_search") | select_tool!("email_read"))
    {
        let email_configs: std::collections::HashMap<
            String,
            zeroclaw_config::scattered_types::EmailConfig,
        > = root_config
            .channels
            .email
            .iter()
            .filter(|(_, c)| c.enabled)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        if !email_configs.is_empty() {
            let auth_service = if email_configs.values().any(|c| c.oauth2.is_some()) {
                Some(Arc::new(
                    zeroclaw_providers::auth::AuthService::from_config(root_config),
                ))
            } else {
                None
            };
            let configs = Arc::new(email_configs);
            register_tool!(
                "email_search",
                Arc::new(EmailSearchTool::new(
                    Arc::clone(&configs),
                    auth_service.clone(),
                ))
            );
            register_tool!(
                "email_read",
                Arc::new(EmailReadTool::new(Arc::clone(&configs), auth_service,))
            );
        }
    }

    // LLM task tool — registered using the calling agent's provider.
    // Preserves family + alias identity so alias-specific typed config
    // (e.g. requires_openai_auth) survives into llm_task execution.
    if let Some((family, alias, entry)) = root_config.resolved_model_provider_for_agent(agent_alias)
        && select_tool!("llm_task")
    {
        let llm_task_model = entry
            .model
            .clone()
            .unwrap_or_else(|| "openai/gpt-4o-mini".to_string());
        let llm_task_runtime_options =
            zeroclaw_providers::provider_runtime_options_for_alias(root_config, family, alias);
        register_tool!(
            "llm_task",
            Arc::new(LlmTaskTool::new(
                security.clone(),
                config.clone(),
                family.to_string(),
                alias.to_string(),
                llm_task_model,
                entry.temperature,
                entry.api_key.clone(),
                llm_task_runtime_options,
            ))
        );
    }

    let skill_port = crate::ports::skills::skill_port();
    let effective_skills = skill_port.load_skills_for_agent(root_config, agent_alias);
    if skill_port.skills_require_read_tool(
        &effective_skills,
        root_config.effective_skills_prompt_mode(agent_alias),
    ) && select_tool!("read_skill")
        && let Some(read_skill_tool) = skill_port.build_read_skill_tool(config.clone(), agent_alias)
    {
        // ReadSkillTool holds full config to resolve the effective set again at
        // call time: workspace skills, open-skills, agent-bound bundles,
        // plugin skills, and embedded built-ins.
        register_tool!("read_skill", read_skill_tool);
    }

    #[cfg(feature = "tools-external")]
    if browser_config.enabled && select_tool!("browser_open") {
        // Add legacy browser_open tool for simple URL opening
        match BrowserOpenTool::new_with_private_hosts(
            security.clone(),
            browser_config.allowed_domains.clone(),
            browser_config.allowed_private_hosts.clone(),
        ) {
            Ok(tool) => {
                tool_arcs.push(guard_static(Arc::new(tool)));
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "browser_open: failed to construct tool, skipping registration"
                );
            }
        }
    }

    // Read-only browser readiness stays available even when automation is
    // disabled or the `browser` execution tool is excluded, so the agent can
    // distinguish those states. Registration does not grant browser access.
    // Seal and retain narrow this scope to the executable registry.
    #[cfg(feature = "tools-external")]
    let mut browser_scope = None;
    #[cfg(feature = "tools-external")]
    if select_tool!("capability_status") {
        let scope = BrowserScope::new(
            browser_config,
            root_config.tools.is_enabled("browser"),
            live_config.clone(),
        );
        register_tool!(
            "capability_status",
            Arc::new(RateLimitedTool::new(
                CapabilityStatusTool::new(security.clone(), scope.clone()),
                security.clone(),
            ))
        );
        browser_scope = Some(scope);
    }

    // Full browser automation (pluggable backend) is a separate opt-in from
    // `browser_open`: it drives a real Chrome/Chromium session that may
    // already be logged in, so `[browser] enabled` alone must not grant it.
    #[cfg(feature = "tools-external")]
    if browser_config.automation_enabled && select_tool!("browser") {
        match BrowserTool::new_with_backend(
            security.clone(),
            browser_config.allowed_domains.clone(),
            browser_config.session_name.clone(),
            browser_config.backend.clone(),
            browser_config.headed,
            browser_config.native_headless,
            browser_config.native_webdriver_url.clone(),
            browser_config.native_chrome_path.clone(),
            ComputerUseConfig {
                endpoint: browser_config.computer_use.endpoint.clone(),
                api_key: browser_config.computer_use.api_key.clone(),
                timeout_ms: browser_config.computer_use.timeout_ms,
                allow_remote_endpoint: browser_config.computer_use.allow_remote_endpoint,
                window_allowlist: browser_config.computer_use.window_allowlist.clone(),
                max_coordinate_x: browser_config.computer_use.max_coordinate_x,
                max_coordinate_y: browser_config.computer_use.max_coordinate_y,
            },
            browser_config.timeout_secs,
            browser_config.allowed_private_hosts.clone(),
        ) {
            Ok(tool) => {
                tool_arcs.push(guard_static(Arc::new(RateLimitedTool::new(
                    tool,
                    security.clone(),
                ))));
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "browser: failed to construct tool, skipping registration"
                );
            }
        }
    }

    // Browser delegation tool (conditionally registered; requires shell access)
    #[cfg(feature = "tools-external")]
    if root_config.browser_delegate.enabled && select_tool!("browser_delegate") {
        if has_shell_access {
            register_tool!(
                "browser_delegate",
                Arc::new(BrowserDelegateTool::new(
                    security.clone(),
                    root_config.browser_delegate.clone(),
                ))
            );
        } else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "browser_delegate: skipped registration because the current runtime does not allow shell access"
            );
        }
    }

    if http_config.enabled && select_tool!("http_request") {
        match HttpRequestTool::new_with_config(
            security.clone(),
            http_config.allowed_domains.clone(),
            http_config.max_response_size,
            http_config.timeout_secs,
            http_config.allow_private_hosts,
            http_config.allowed_private_hosts.clone(),
            root_config.security.nat64_prefixes.clone(),
            root_config.config_path.clone(),
            root_config.secrets.encrypt,
        ) {
            Ok(tool) => {
                tool_arcs.push(guard_static(Arc::new(RateLimitedTool::new(
                    tool,
                    security.clone(),
                ))));
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "http_request: failed to construct tool, skipping registration"
                );
            }
        }
    }

    // A2A outbound client (conditionally registered; opt-in via [a2a.client] enabled).
    // The four a2a_* tools share one client holding the live config handle, so
    // peer/credential/security resolution happens at call time (no stored peer Vec).
    if root_config.a2a.client.enabled
        && ["a2a_discover", "a2a_send", "a2a_get_task", "a2a_cancel"]
            .iter()
            .map(|name| select_tool!(name))
            .fold(false, |selected, enabled| selected | enabled)
    {
        let live = live_config.clone().unwrap_or_else(|| {
            zeroclaw_config::live::LiveConfig::new(root_config.clone()).handle()
        });
        // The zeroclaw dir (config file parent) + secrets.encrypt enable
        // decrypting encrypted peer tokens via the canonical SecretStore,
        // the same path http_request uses for its auth_secret values.
        let a2a_zeroclaw_dir = root_config
            .config_path
            .parent()
            .map(std::path::PathBuf::from);
        // Route cache shared across all a2a_* tools and across tool-set
        // reassembly: every `process_message` turn and `agent::run` invocation
        // constructs a fresh A2aHttpClient, but the process-wide shared route
        // cache survives so a send→poll/cancel lifecycle stays on the endpoint
        // that created the task. Daemon restart (process exit) naturally
        // clears it (orphaned routes are stale after a restart).
        let a2a_route_cache = zeroclaw_tools::a2a_client::shared_a2a_route_cache();
        match zeroclaw_tools::a2a_client::build_a2a_client(
            live,
            root_config.a2a.client.request_timeout_secs,
            a2a_zeroclaw_dir,
            a2a_route_cache,
        ) {
            Ok(client) => {
                let client = Arc::new(client);
                // Read tools (discover/get_task) are NOT wrapped in
                // RateLimitedTool: ToolOperation::Read is free by policy —
                // enforce_tool_operation(Read) is a no-op that never records
                // an action. Wrapping them would charge the Act budget on
                // every successful network call (RateLimitedTool.record_action
                // after success), and a post-I/O rate-limit failure could hide
                // a successful remote result from the agent.
                register_tool!(
                    "a2a_discover",
                    Arc::new(A2aDiscoverTool::new(Arc::clone(&client), security.clone(),))
                );
                // Act tools (send/cancel) are NOT wrapped in RateLimitedTool:
                // they pre-charge the action budget via enforce_tool_operation(Act)
                // before network I/O. RateLimitedTool would post-charge again,
                // double-counting — and worse, a budget-exhausted post-charge
                // returns failure after the remote mutation already succeeded,
                // which can cause the agent to retry an already-created/canceled
                // task. The pre-charge in execute() covers both autonomy gating
                // and rate limiting (record_action fails on budget exhaustion).
                register_tool!(
                    "a2a_send",
                    Arc::new(A2aSendTool::new(Arc::clone(&client), security.clone(),))
                );
                register_tool!(
                    "a2a_get_task",
                    Arc::new(A2aGetTaskTool::new(Arc::clone(&client), security.clone(),))
                );
                register_tool!(
                    "a2a_cancel",
                    Arc::new(A2aCancelTool::new(Arc::clone(&client), security.clone(),))
                );
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "a2a_client: failed to construct client, skipping registration of a2a_* tools"
                );
            }
        }
    }

    if web_fetch_config.enabled {
        match WebFetchTool::new(
            security.clone(),
            web_fetch_config.allowed_domains.clone(),
            web_fetch_config.blocked_domains.clone(),
            web_fetch_config.max_response_size,
            web_fetch_config.timeout_secs,
            web_fetch_config.firecrawl.clone(),
            web_fetch_config.allowed_private_hosts.clone(),
            root_config.security.nat64_prefixes.clone(),
        )
        .and_then(|tool| tool.with_user_agent_config(web_fetch_config, live_config.clone()))
        {
            Ok(tool) => {
                let tool = tool.with_provenance(
                    web_fetch_config.provenance,
                    web_fetch_config.known_hosts_file.clone(),
                );
                tool_arcs.push(guard_static(Arc::new(RateLimitedTool::new(
                    tool,
                    security.clone(),
                ))));
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "web_fetch: failed to construct tool, skipping registration"
                );
            }
        }
    }

    // Text browser tool (headless text-based browser rendering)
    #[cfg(feature = "tools-external")]
    if root_config.text_browser.enabled && select_tool!("text_browser") {
        match TextBrowserTool::new_with_private_hosts(
            security.clone(),
            root_config.text_browser.preferred_browser.clone(),
            root_config.text_browser.timeout_secs,
            root_config.text_browser.allowed_private_hosts.clone(),
            root_config.security.nat64_prefixes.clone(),
        ) {
            Ok(tool) => {
                tool_arcs.push(guard_static(Arc::new(tool)));
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "text_browser: failed to construct tool, skipping registration"
                );
            }
        }
    }

    // Web search requires explicit selection and provider configuration
    #[cfg(not(feature = "tools-external"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::WebSearch,
    );
    #[cfg(feature = "tools-external")]
    if root_config.web_search.enabled && select_tool!("web_search_tool") {
        // Rate-limited like every other outbound-network tool (see web_fetch
        // and http_request above): without the wrapper an agent loop could
        // issue unbounded searches against the configured provider — and
        // against the default DuckDuckGo scrape path, which gets the machine
        // blocked.
        register_tool!(
            "web_search_tool",
            WebSearchTool::from_config(root_config)
                .with_codex_config(&root_config.web_search, live_config.clone())
                .rate_limited(security.clone())
        );
    }

    // Notion API tool (conditionally registered)
    #[cfg(not(feature = "tool-notion"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::Notion,
    );
    #[cfg(feature = "tool-notion")]
    if root_config.notion.enabled && select_tool!("notion") {
        let notion_api_key = if root_config.notion.api_key.trim().is_empty() {
            std::env::var("NOTION_API_KEY").unwrap_or_default()
        } else {
            root_config.notion.api_key.trim().to_string()
        };
        if notion_api_key.trim().is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "Notion tool enabled but no API key found (set notion.api_key or NOTION_API_KEY env var)"
            );
        } else {
            register_tool!(
                "notion",
                Arc::new(NotionTool::new(notion_api_key, security.clone()))
            );
        }
    }

    // Jira integration (config-gated)
    #[cfg(not(feature = "tool-jira"))]
    warn_tool_compiled_out(root_config, zeroclaw_config::opt_in_tools::OptInTool::Jira);
    #[cfg(feature = "tool-jira")]
    if root_config.jira.enabled && select_tool!("jira") {
        let api_token = if root_config.jira.api_token.trim().is_empty() {
            std::env::var("JIRA_API_TOKEN").unwrap_or_default()
        } else {
            root_config.jira.api_token.trim().to_string()
        };
        if api_token.trim().is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "Jira tool enabled but no API token found (set jira.api_token or JIRA_API_TOKEN env var)"
            );
        } else if root_config.jira.base_url.trim().is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "Jira tool enabled but jira.base_url is empty — skipping registration"
            );
        } else {
            let email = root_config
                .jira
                .email
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            if email.is_some() {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "Jira tool: Cloud mode (API v3, Basic auth)"
                );
            } else {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "Jira tool: Server/DC mode (API v2, Bearer auth)"
                );
            }
            register_tool!(
                "jira",
                Arc::new(JiraTool::new(
                    root_config.jira.base_url.trim().to_string(),
                    email,
                    api_token,
                    root_config.jira.allowed_actions.clone(),
                    security.clone(),
                    root_config.jira.timeout_secs,
                ))
            );
        }
    }

    // Project delivery intelligence
    #[cfg(not(feature = "tool-project-intel"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::ProjectIntel,
    );
    #[cfg(feature = "tool-project-intel")]
    if root_config.project_intel.enabled
        && (select_tool!("project_intel") | select_tool!("report_template"))
    {
        register_tool!(
            "project_intel",
            Arc::new(ProjectIntelTool::new(
                root_config.project_intel.default_language.clone(),
                root_config.project_intel.risk_sensitivity.clone(),
            ))
        );
        // Report template tool — direct access to template engine
        register_tool!("report_template", Arc::new(ReportTemplateTool::new()));
    }

    // MCSS Security Operations
    if root_config.security_ops.enabled {
        register_tool!(
            "security_ops",
            Arc::new(SecurityOpsTool::new(root_config.security_ops.clone(),))
        );
    }

    // Backup service config and model-visible selection are separate
    if root_config.backup.enabled {
        register_tool!(
            "backup",
            Arc::new(BackupTool::new_with_data_root_and_security(
                config.data_dir.clone(),
                root_config.backup.include_dirs.clone(),
                root_config.backup.max_keep,
                security.clone(),
            ))
        );
    }

    // Data management tool (disabled by default)
    if root_config.data_retention.enabled {
        register_tool!(
            "data_management",
            Arc::new(DataManagementTool::new_with_data_root_and_security(
                config.data_dir.clone(),
                root_config.data_retention.retention_days,
                security.clone(),
            ),)
        );
    }

    // Cloud operations advisory tools (read-only analysis)
    if root_config.cloud_ops.enabled {
        register_tool!(
            "cloud_ops",
            Arc::new(CloudOpsTool::new(root_config.cloud_ops.clone()))
        );
        register_tool!("cloud_patterns", Arc::new(CloudPatternsTool::new()));
    }

    // Google Workspace CLI (gws) integration — requires shell access
    #[cfg(not(feature = "tool-google-workspace"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::GoogleWorkspace,
    );
    #[cfg(feature = "tool-google-workspace")]
    if root_config.google_workspace.enabled && has_shell_access && select_tool!("google_workspace")
    {
        register_tool!(
            "google_workspace",
            Arc::new(GoogleWorkspaceTool::new(
                security.clone(),
                root_config.google_workspace.allowed_services.clone(),
                root_config.google_workspace.allowed_operations.clone(),
                root_config.google_workspace.credentials_path.clone(),
                root_config.google_workspace.default_account.clone(),
                root_config.google_workspace.rate_limit_per_minute,
                root_config.google_workspace.timeout_secs,
                root_config.google_workspace.audit_log,
            ))
        );
    } else if root_config.tools.is_enabled("google_workspace")
        && root_config.google_workspace.enabled
    {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "google_workspace: skipped registration because shell access is unavailable"
        );
    }

    let runtime_supports_coding_cli = has_shell_access && persistent_writes;
    let sandbox_warning = if runtime_supports_coding_cli && any_coding_cli_tool_enabled(root_config)
    {
        coding_cli_registration_warning(sandbox.as_ref(), risk_profile)
    } else {
        None
    };
    let register_coding_cli_tools = runtime_supports_coding_cli && sandbox_warning.is_none();
    if any_coding_cli_tool_enabled(root_config) && !register_coding_cli_tools {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            sandbox_warning.as_deref().unwrap_or(
                "coding_cli: skipped registration because runtime shell or filesystem access is unavailable"
            )
        );
    }

    // select_tool! reserves the built-in name even when the runtime or
    // sandbox prevents construction. Keep it before the registration gate.
    // Claude Code delegation tool
    #[cfg(not(feature = "tool-claude-code"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::ClaudeCode,
    );
    #[cfg(feature = "tool-claude-code")]
    if root_config.claude_code.enabled && select_tool!("claude_code") && register_coding_cli_tools {
        register_tool!(
            "claude_code",
            Arc::new(RateLimitedTool::new(
                ClaudeCodeTool::new_with_executor(
                    security.clone(),
                    root_config.claude_code.clone(),
                    coding_cli_executor.clone(),
                ),
                security.clone(),
            ))
        );
    }

    // Claude Code task runner with Slack progress and SSH handoff
    #[cfg(not(feature = "tool-claude-code-runner"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::ClaudeCodeRunner,
    );
    #[cfg(feature = "tool-claude-code-runner")]
    if root_config.claude_code_runner.enabled && select_tool!("claude_code_runner") {
        let gateway_url = format!(
            "http://{}:{}",
            root_config.gateway.host, root_config.gateway.port
        );
        register_tool!(
            "claude_code_runner",
            Arc::new(RateLimitedTool::new(
                ClaudeCodeRunnerTool::new(
                    security.clone(),
                    root_config.claude_code_runner.clone(),
                    gateway_url,
                ),
                security.clone(),
            ))
        );
    }

    // Codex CLI delegation tool
    #[cfg(not(feature = "tool-codex-cli"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::CodexCli,
    );
    #[cfg(feature = "tool-codex-cli")]
    if root_config.codex_cli.enabled && select_tool!("codex_cli") && register_coding_cli_tools {
        register_tool!(
            "codex_cli",
            Arc::new(RateLimitedTool::new(
                CodexCliTool::new_with_executor(
                    security.clone(),
                    root_config.codex_cli.clone(),
                    coding_cli_executor.clone(),
                ),
                security.clone(),
            ))
        );
    }

    // OpenCode CLI delegation tool
    #[cfg(not(feature = "tool-opencode-cli"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::OpenCodeCli,
    );
    #[cfg(feature = "tool-opencode-cli")]
    if root_config.opencode_cli.enabled && select_tool!("opencode_cli") && register_coding_cli_tools
    {
        register_tool!(
            "opencode_cli",
            Arc::new(RateLimitedTool::new(
                OpenCodeCliTool::new_with_executor(
                    security.clone(),
                    root_config.opencode_cli.clone(),
                    coding_cli_executor.clone(),
                ),
                security.clone(),
            ))
        );
    }

    // Vision adapters require explicit selection
    #[cfg(feature = "tools-external")]
    register_tool!(
        "screenshot",
        Arc::new(ScreenshotTool::new(security.clone()))
    );
    register_tool!(
        "image_info",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(
                ImageInfoTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Read
            ),
            security.clone(),
        ))
    );

    register_tool!(
        "read_image",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(
                ReadImageTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Read
            ),
            security.clone(),
        ))
    );

    let session_tools_selected = [
        "sessions_current",
        "sessions_list",
        "sessions_history",
        "sessions_search",
        "sessions_send",
    ]
    .iter()
    .map(|name| select_tool!(name))
    .fold(false, |selected, enabled| selected | enabled);
    let prompt_tools_selected = SESSION_PROMPT_TOOL_NAMES
        .iter()
        .map(|name| select_tool!(name))
        .fold(false, |selected, enabled| selected | enabled);
    let prompt_tools_available = acp_sessions.is_none()
        && config.channels.session_prompts_enabled
        && config.channels.session_persistence
        && config.channels.session_backend == "sqlite";
    if (session_tools_selected || (prompt_tools_selected && prompt_tools_available))
        && let Ok(backend) =
            zeroclaw_infra::make_session_backend(&config.data_dir, &config.channels.session_backend)
    {
        if let Some(acp_sessions) = acp_sessions.as_ref() {
            register_tool!(
                "sessions_current",
                Arc::new(SessionsCurrentTool::with_acp_sessions(
                    backend.clone(),
                    acp_sessions.clone(),
                ))
            );
            register_tool!(
                "sessions_list",
                Arc::new(SessionsListTool::with_acp_sessions(
                    backend.clone(),
                    acp_sessions.clone(),
                ))
            );
            register_tool!(
                "sessions_history",
                Arc::new(SessionsHistoryTool::with_acp_sessions(
                    backend.clone(),
                    security.clone(),
                    acp_sessions.clone(),
                ))
            );
            register_tool!(
                "sessions_search",
                Arc::new(SessionsSearchTool::new(backend.clone(), agent_alias))
            );
            register_tool!(
                "sessions_send",
                Arc::new(SessionsSendTool::with_acp_sessions(
                    backend,
                    security.clone(),
                    acp_sessions.clone(),
                ))
            );
        } else {
            register_tool!(
                "sessions_current",
                Arc::new(SessionsCurrentTool::new(backend.clone()))
            );
            register_tool!(
                "sessions_list",
                Arc::new(SessionsListTool::new(backend.clone()))
            );
            register_tool!(
                "sessions_history",
                Arc::new(SessionsHistoryTool::new(backend.clone(), security.clone(),))
            );
            register_tool!(
                "sessions_search",
                Arc::new(SessionsSearchTool::new(backend.clone(), agent_alias))
            );
            register_tool!(
                "sessions_send",
                Arc::new(SessionsSendTool::new(backend, security.clone()))
            );
        }
        // Prompt-only selection shares backend validation, not ordinary-tool
        // selection. ACP still lacks the Chat-owned attachment capability.
        if prompt_tools_available {
            register_tool!(
                "session_prompt_list",
                Arc::new(SessionPromptListTool::new(security.clone()))
            );
            register_tool!(
                "session_prompt_set",
                Arc::new(SessionPromptSetTool::new(security.clone()))
            );
            register_tool!(
                "session_prompt_delete",
                Arc::new(SessionPromptDeleteTool::new(security.clone()))
            );
        }
    }

    // LinkedIn integration (config-gated)
    #[cfg(not(feature = "tool-linkedin"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::LinkedIn,
    );
    #[cfg(feature = "tool-linkedin")]
    if root_config.linkedin.enabled && select_tool!("linkedin") {
        let live = live_config.clone().unwrap_or_else(|| {
            zeroclaw_config::live::LiveConfig::new(root_config.clone()).handle()
        });
        register_tool!(
            "linkedin",
            Arc::new(
                LinkedInTool::new(
                    security.clone(),
                    workspace_dir.to_path_buf(),
                    root_config.linkedin.api_version.clone(),
                    root_config.linkedin.content.clone(),
                    root_config.linkedin.image.clone(),
                )
                .with_live_config(live)
            )
        );
    }

    // Standalone image generation tool (config-gated)
    #[cfg(feature = "tools-external")]
    if root_config.image_gen.enabled && select_tool!("image_gen") {
        match ImageGenTool::new_with_persistence(
            security.clone(),
            workspace_dir.to_path_buf(),
            root_config.image_gen.default_model.clone(),
            root_config.image_gen.api_key_env.clone(),
            persistent_writes,
            root_config.security.nat64_prefixes.clone(),
        ) {
            Ok(tool) => tool_arcs.push(guard_static(Arc::new(tool))),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "image_gen: failed to construct tool, skipping registration"
                );
            }
        }
    }

    // File upload tool — enabled iff [file_upload].url is set
    if root_config
        .file_upload
        .url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
        && select_tool!("file_upload")
    {
        register_tool!(
            "file_upload",
            Arc::new(FileUploadTool::new(
                security.clone(),
                root_config.file_upload.clone(),
            ))
        );
    }

    // File upload bundle tool — enabled iff [file_upload_bundle].url is set
    if root_config
        .file_upload_bundle
        .url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
        && select_tool!("file_upload_bundle")
    {
        register_tool!(
            "file_upload_bundle",
            Arc::new(FileUploadBundleTool::new(
                security.clone(),
                root_config.file_upload_bundle.clone(),
            ))
        );
    }

    // File download tool — enabled iff [file_download].url is set
    if root_config
        .file_download
        .url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
        && select_tool!("file_download")
    {
        let policy_resolver: Arc<dyn Fn() -> FileDownloadSsrfPolicy + Send + Sync> =
            if let Some(live) = live_config.clone() {
                Arc::new(move || {
                    let config = live.read();
                    FileDownloadSsrfPolicy {
                        allowed_private_hosts: config.file_download.allowed_private_hosts.clone(),
                        nat64_prefixes: config.security.nat64_prefixes.clone(),
                    }
                })
            } else {
                let snapshot = FileDownloadSsrfPolicy {
                    allowed_private_hosts: root_config.file_download.allowed_private_hosts.clone(),
                    nat64_prefixes: root_config.security.nat64_prefixes.clone(),
                };
                Arc::new(move || snapshot.clone())
            };
        register_tool!(
            "file_download",
            Arc::new(FileDownloadTool::new_with_persistence_and_resolver(
                security.clone(),
                root_config.file_download.clone(),
                persistent_writes,
                move || policy_resolver(),
            ),)
        );
    }

    // Poll tool — opt-in; owns its own late-bound channel map.
    let poll_handle: PerToolChannelHandle = Arc::new(RwLock::new(HashMap::new()));
    register_tool!(
        "poll",
        Arc::new(PollTool::new(security.clone(), Arc::clone(&poll_handle),))
    );

    // SOP tools (registered when engine handle is provided)
    if let Some(ref sop_engine) = sop_engine {
        crate::ports::sop::sop_port().register_sop_tools(
            crate::ports::sop::SopToolBuildRequest {
                sop_engine,
                sop_audit: sop_audit.as_ref(),
                session_memory: &session_memory,
                agent_alias,
                root_config,
            },
            &mut |name| select_tool!(name),
            &mut |tool| tool_arcs.push(guard_static(tool)),
        );
    }

    #[cfg(not(feature = "tool-composio"))]
    {
        // Reported whenever the section is enabled: the usual caller passes no
        // key when the section has none, which is exactly when it matters.
        let _ = (composio_key, composio_entity_id);
        warn_tool_compiled_out(
            root_config,
            zeroclaw_config::opt_in_tools::OptInTool::Composio,
        );
    }
    #[cfg(feature = "tool-composio")]
    if let Some(key) = composio_key
        && !key.is_empty()
        && select_tool!("composio")
    {
        register_tool!(
            "composio",
            Arc::new(ComposioTool::new(key, composio_entity_id, security.clone(),))
        );
    }

    // Emoji reaction tool — opt-in; owns its own late-bound channel map.
    let reaction_handle: PerToolChannelHandle = Arc::new(RwLock::new(HashMap::new()));
    register_tool!(
        "reaction",
        Arc::new(ReactionTool::new(
            security.clone(),
            Arc::clone(&reaction_handle)
        ))
    );

    // Unified forge operations tool, routes through the git channel via the
    // same late-bound channel map as the reaction tool. Resource/action grid
    // plus a raw catch-all over the channel's single forge_request transport.
    //
    // A forge tool with no enabled git channel can only fail: registering it
    // would advertise a callable tool whose every invocation errors, and under
    // supervised autonomy the operator would be asked to approve a guaranteed
    // failure.
    if root_config
        .channels
        .git
        .values()
        .any(|channel| channel.enabled)
    {
        register_tool!(
            "git_forge",
            Arc::new(GitForgeTool::new(
                security.clone(),
                Arc::clone(&reaction_handle)
            ))
        );
    }

    // Channel room-management tool — opt-in; owns its own late-bound channel map.
    let channel_room_tool_handle: PerToolChannelHandle = Arc::new(RwLock::new(HashMap::new()));
    let channel_room_handle =
        select_tool!("channel_room").then(|| Arc::clone(&channel_room_tool_handle));
    register_tool!(
        "channel_room",
        Arc::new(ChannelRoomTool::new(
            security.clone(),
            channel_room_tool_handle
        ))
    );

    // Interactive ask_user tool — opt-in; owns its own late-bound channel map.
    let ask_user_tool_handle: PerToolChannelHandle = Arc::new(RwLock::new(HashMap::new()));
    let ask_user_handle = (select_tool!("ask_user") || select_tool!("send_via"))
        .then(|| Arc::clone(&ask_user_tool_handle));
    register_tool!(
        "ask_user",
        Arc::new(AskUserTool::new(
            security.clone(),
            Arc::clone(&ask_user_tool_handle)
        ))
    );

    if select_tool!("send_via") {
        let agent_peer_groups: AgentPeerGroupResolver = if let Some(live) = live_config.clone() {
            let alias = agent_alias.to_string();
            Arc::new(move || filter_agent_peer_groups(&live.read(), &alias))
        } else {
            let snapshot = filter_agent_peer_groups(root_config, agent_alias);
            Arc::new(move || snapshot.clone())
        };
        let attachment_limits: SendViaLimitsResolver = if let Some(live) = live_config.clone() {
            Arc::new(move || live.read().tools.send_via.clone())
        } else {
            let snapshot = root_config.tools.send_via.clone();
            Arc::new(move || snapshot.clone())
        };
        register_tool!(
            "send_via",
            Arc::new(
                SendViaTool::new(security.clone(), ask_user_tool_handle, agent_peer_groups)
                    .with_attachment_limits(attachment_limits)
            )
        );
    }

    // Human escalation tool — opt-in; owns its own late-bound channel map.
    let escalate_tool_handle: PerToolChannelHandle = Arc::new(RwLock::new(HashMap::new()));
    let escalate_handle =
        select_tool!("escalate_to_human").then(|| Arc::clone(&escalate_tool_handle));
    register_tool!(
        "escalate_to_human",
        Arc::new(EscalateToHumanTool::new(
            security.clone(),
            root_config.escalation.alert_channels.clone(),
            escalate_tool_handle,
        ))
    );

    // Microsoft 365 Graph API integration
    #[cfg(not(feature = "tool-microsoft365"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::Microsoft365,
    );
    #[cfg(feature = "tool-microsoft365")]
    if root_config.microsoft365.enabled && select_tool!("microsoft365") {
        let ms_cfg = &root_config.microsoft365;
        let tenant_id = ms_cfg
            .tenant_id
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        let client_id = ms_cfg
            .client_id
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        if !tenant_id.is_empty() && !client_id.is_empty() {
            // Fail fast: client_credentials flow requires a client_secret at registration time.
            if ms_cfg.auth_flow.trim() == "client_credentials"
                && ms_cfg
                    .client_secret
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty())
            {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "microsoft365: client_credentials auth_flow requires a non-empty client_secret"
                );
                let tools = native_memory.wrap_actual_tools(&tool_arcs);
                return Ok(AllToolsResult {
                    native_memory,
                    unfiltered_tool_arcs: indirect_tool_registry(&tool_arcs),
                    tools,
                    reserved_host_names,
                    delegate_handle: None,
                    capability_slots,
                    delegate_tool: None,
                    ask_user_handle,
                    channel_room_handle,
                    reaction_handle,
                    poll_handle: root_config.tools.is_enabled("poll").then_some(poll_handle),
                    session_memory: Some(session_memory),
                    escalate_handle,
                    #[cfg(feature = "tools-external")]
                    browser_scope: browser_scope.clone(),
                });
            }

            let resolved = zeroclaw_tools::microsoft365::types::Microsoft365ResolvedConfig {
                tenant_id,
                client_id,
                client_secret: ms_cfg.client_secret.clone(),
                auth_flow: ms_cfg.auth_flow.clone(),
                scopes: ms_cfg.scopes.clone(),
                token_cache_encrypted: ms_cfg.token_cache_encrypted,
                user_id: ms_cfg.user_id.as_deref().unwrap_or("me").to_string(),
            };
            // Store token cache in the config directory (next to config.toml),
            // not the workspace directory, to keep bearer tokens out of the
            // project tree.
            let cache_dir = root_config.config_path.parent().unwrap_or(workspace_dir);
            match Microsoft365Tool::new(resolved, security.clone(), cache_dir) {
                Ok(tool) => tool_arcs.push(guard_static(Arc::new(tool))),
                Err(e) => {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "microsoft365: failed to initialize tool"
                    );
                }
            }
        } else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "microsoft365: skipped registration because tenant_id or client_id is empty"
            );
        }
    }

    // Knowledge graph tool
    if root_config.knowledge.enabled && select_tool!("knowledge") {
        #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
        late_tool_search_observer::record("knowledge-open", "actual", 0, 0);
        let db_path = root_config.knowledge.resolved_db_path();
        match zeroclaw_memory::knowledge_graph::KnowledgeGraph::new_with_live_config(
            &db_path,
            root_config.knowledge.max_nodes,
            live_config.clone(),
        ) {
            Ok(graph) => {
                register_tool!("knowledge", Arc::new(KnowledgeTool::new(Arc::new(graph))));
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "error": format!("{}", e),
                            "db_path": db_path.display().to_string(),
                        })),
                    "knowledge: failed to initialize tool"
                );
            }
        }
    }

    // Add delegation tool when agents are configured
    let delegate_global_credential = fallback_api_key.and_then(|value| {
        let trimmed_value = value.trim();
        (!trimmed_value.is_empty()).then(|| trimmed_value.to_owned())
    });
    let provider_runtime_options =
        zeroclaw_providers::provider_runtime_options_for_agent(root_config, agent_alias);

    let mut built_delegate_tool: Option<Arc<DelegateTool>> = None;
    let delegate_handle: Option<DelegateParentToolsHandle> =
        if agents.is_empty() || !select_tool!("delegate") {
            None
        } else {
            let delegate_agents: HashMap<String, AliasedAgentConfig> = agents
                .iter()
                .map(|(name, cfg)| (name.clone(), cfg.clone()))
                .collect();
            let parent_tools = Arc::new(RwLock::new(tool_arcs.clone()));
            #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record(
                "delegate-snapshot",
                "original",
                late_tool_search_observer::arc_id(&parent_tools),
                tool_arcs.len(),
            );
            #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record("constructor-enter", "delegate", 0, 0);
            let delegate_tool = DelegateTool::new_with_options(
            delegate_agents,
            delegate_global_credential.clone(),
            security.clone(),
            provider_runtime_options.clone(),
        )
        .with_owned_parent_tools(Arc::clone(&parent_tools), memory_origins.clone())
        .with_native_dispatch(dispatch.clone())
        .with_runtime(runtime.clone())
        .with_multimodal_config(root_config.multimodal.clone())
        .with_delegate_config(root_config.delegate.clone())
        .with_workspace_dir(workspace_dir.to_path_buf())
        .with_memory(memory.clone())
        .with_providers_models({
            let mut m: std::collections::HashMap<
                String,
                std::collections::HashMap<String, zeroclaw_config::schema::ModelProviderConfig>,
            > = std::collections::HashMap::new();
            for (t, a, base) in root_config.providers.models.iter_entries() {
                m.entry(t.to_string())
                    .or_default()
                    .insert(a.to_string(), base.clone());
            }
            m
        })
        .with_risk_profiles(root_config.risk_profiles.clone())
        .with_runtime_profiles(root_config.runtime_profiles.clone())
        .with_skill_bundles(root_config.skill_bundles.clone())
        .with_root_config(config.clone())
        // `with_root_config` above is only a snapshot. Delegated targets get
        // their own nested registry, whose plugin tools and `send_via`
        // authority resolve per execution; without the shared handle they would
        // resolve against that snapshot forever. Same contract as the
        // `live_config` argument this function received.
        .with_live_config(live_config.clone())
        .with_execution_capability(execution_capability.clone())
        .with_caller_alias(agent_alias);
            #[cfg(feature = "tools-external")]
            let delegate_tool = delegate_tool.with_browser_scope(browser_scope.clone());
            capability_slots.push(delegate_tool.capabilities_slot());
            let delegate_tool = Arc::new(delegate_tool);
            #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record(
                "constructor-return",
                "delegate",
                late_tool_search_observer::arc_id(&delegate_tool),
                0,
            );
            built_delegate_tool = Some(Arc::clone(&delegate_tool));
            tool_arcs.push(delegate_tool as Arc<dyn Tool>);
            Some(parent_tools)
        };

    // `vi_verify` is deliberately absent while no chain verifier exists: it checked
    // caller-supplied constraints against a caller-supplied fulfillment with nothing
    // establishing that either came from a signed credential. The operator-facing
    // notice lives at config load, since this function also runs per gateway request
    // and per nested registry rebuild. Register it again only behind a
    // verify-and-evaluate path that consumes a verified chain result.

    // ── WASM plugin tools (requires plugins-wasm feature) ──
    #[cfg(feature = "plugins-wasm")]
    {
        let plugin_path = config.plugins.resolved_plugins_dir();

        if plugin_path.exists() && config.plugins.enabled {
            let signature_mode = zeroclaw_plugins::host::PluginHost::resolve_signature_mode(
                &config.plugins.security.signature_mode,
            );
            let trusted_publisher_keys = config.plugins.security.trusted_publisher_keys.clone();
            match zeroclaw_plugins::host::PluginHost::from_plugins_dir_with_security(
                &plugin_path,
                signature_mode,
                trusted_publisher_keys,
            ) {
                Ok(host) => {
                    let host = Arc::new(host);
                    let (host_services, wake_slot) = plugin_host_services_with_wake(
                        Arc::clone(&host),
                        Arc::clone(&config),
                        live_config.clone(),
                        execution_capability.clone(),
                    );
                    // A woken turn runs through the capabilities and principal
                    // the waking entry point bound, exactly as the peer and
                    // delegate tools do.
                    capability_slots.push(wake_slot);
                    let mut registered_names = reserved_host_names.clone();
                    registered_names.extend(tool_arcs.iter().map(|tool| tool.name().to_string()));
                    registered_names.extend(
                        SESSION_PROMPT_TOOL_NAMES
                            .iter()
                            .map(|name| (*name).to_string()),
                    );
                    let plugin_limits = crate::plugin_runtime::plugin_limits(&config);
                    let egress_service =
                        plugin_egress_service(Arc::clone(&config), live_config.clone());
                    register_plugin_tools(
                        &config,
                        &host,
                        &host_services,
                        plugin_limits,
                        Some(egress_service),
                        &mut registered_names,
                        &mut tool_arcs,
                        dispatch.as_ref(),
                    );
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "Failed to load WASM plugins"
                    );
                }
            }
        }

        // Surface plugins stranded in a legacy install dir so they aren't
        // silently ignored — the user can relocate them with `plugin migrate`.
        if config.plugins.enabled {
            for legacy in zeroclaw_config::schema::legacy_plugin_dirs_with_entries(&config) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "legacy_dir": legacy.display().to_string()
                        })),
                    "Plugins in a legacy directory are not loaded; run `zeroclaw plugin migrate`"
                );
            }
        }
    }

    // Pipeline construction waits for ScopedToolRegistry::assemble(), where the
    // effective per-agent policy and optional caller allowlist are both known.

    let tools = native_memory.wrap_actual_tools(&tool_arcs);
    Ok(AllToolsResult {
        native_memory,
        unfiltered_tool_arcs: indirect_tool_registry(&tool_arcs),
        tools,
        reserved_host_names,
        delegate_handle,
        capability_slots,
        ask_user_handle,
        channel_room_handle,
        reaction_handle,
        poll_handle: root_config.tools.is_enabled("poll").then_some(poll_handle),
        session_memory: Some(session_memory),
        escalate_handle,
        delegate_tool: built_delegate_tool,
        #[cfg(feature = "tools-external")]
        browser_scope,
    })
}

fn indirect_tool_registry(tools: &[Arc<dyn Tool>]) -> Vec<Arc<dyn Tool>> {
    // Session-prompt calls must reach the top-level dispatcher under their
    // canonical names for exact mutation approval and sensitive-egress masking.
    // Skill aliases and pipeline children call execute directly, bypassing both.
    // Propagation is possible, but would require guarded child dispatch after
    // locked-argument merging or pipeline interpolation, exact one-time approval,
    // cancellation handling, and privacy protection for intermediate/aggregate
    // results and pre-execution exports. That cross-wrapper redesign is not
    // justified for this bounded feature; keep indirect invocation unavailable
    // unless a separate design establishes and tests those guarantees.
    tools
        .iter()
        .filter(|tool| !SESSION_PROMPT_TOOL_NAMES.contains(&tool.name()))
        .cloned()
        .collect()
}

/// Why [`claim_plugin_tool_name`] refused a guest-declared tool name.
#[cfg(feature = "plugins-wasm")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginToolNameRefusal {
    /// A tool this registry build already registered holds the name.
    Taken,
    /// The name contains the MCP separator, so it can match an MCP tool's
    /// `<server>__<tool>` name, which registers only after plugin tools.
    McpNamespace,
}

/// Claim a guest-declared tool name for a plugin tool. A refused name
/// reserves nothing.
#[cfg(feature = "plugins-wasm")]
fn claim_plugin_tool_name(
    registered_names: &mut std::collections::HashSet<String>,
    plugin_name: &str,
) -> Result<(), PluginToolNameRefusal> {
    if plugin_name.contains(zeroclaw_tools::mcp_client::MCP_TOOL_NAME_SEPARATOR) {
        return Err(PluginToolNameRefusal::McpNamespace);
    }
    if registered_names.insert(plugin_name.to_string()) {
        Ok(())
    } else {
        Err(PluginToolNameRefusal::Taken)
    }
}

/// Construct and register every tool-plugin instance the activation plan
/// admitted.
///
/// The shared `plugins.max_active_instances` ceiling spans channels, tools,
/// and skills, so this loader may not walk `tool_plugin_details()` directly:
/// it consults [`PluginActivationPlan`] and constructs only the tool scopes
/// that plan admitted, in the plan's enumeration order. The plan is a pure
/// function of the current config and host snapshot and holds no counter, so
/// rebuilding this registry (per agent, per CLI run, per delegate, per SOP
/// execution) re-derives the same admitted set rather than spending the same
/// logical slot again.
///
/// Admission composes ahead of, and does not weaken, the collision pre-gate.
/// For each admitted candidate the order still matters: the signed manifest
/// name is the only identifier the host knows before the guest runs, so it is
/// checked against the registered tool names *first*, and a package that could
/// never be registered is refused without resolving its scoped config,
/// instantiating its component, or calling its metadata export. The
/// guest-declared callable name is claimed afterwards, because nothing can
/// know it earlier.
#[cfg(feature = "plugins-wasm")]
fn register_plugin_tools(
    config: &Config,
    host: &zeroclaw_plugins::host::PluginHost,
    services: &zeroclaw_plugins::services::PluginHostServices,
    plugin_limits: zeroclaw_plugins::component::PluginLimits,
    egress: Option<zeroclaw_plugins::egress::EgressHostService>,
    registered_names: &mut std::collections::HashSet<String>,
    tool_arcs: &mut Vec<Arc<dyn Tool>>,
    dispatch: Option<&Arc<NativeToolPolicy>>,
) {
    let plan = match crate::plugin_runtime::PluginActivationPlan::build(config, host) {
        Ok(plan) => plan,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                "Failed to admit logical plugin tool instances"
            );
            return;
        }
    };
    let details = host.tool_plugin_details();
    let discovered_count = details.len();
    let admitted: Vec<_> = plan
        .scopes(zeroclaw_plugins::PluginCapability::Tool)
        .collect();
    let admitted_count = admitted.len();
    let mut registered_count = 0_usize;

    for scope in admitted {
        let package = scope.id().package().to_string();
        let Some((manifest, component)) = details
            .iter()
            .find(|(manifest, _)| manifest.name == package)
            .map(|(manifest, component)| (*manifest, *component))
        else {
            continue;
        };
        // Phase one: guest-free refusal. Deliberately a check and not a claim —
        // the reservation set holds callable tool names, and a package name is
        // not one until its guest declares it.
        if registered_names.contains(&manifest.name) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "plugin": manifest.name,
                        "error_key": "plugin_package_name_conflict",
                    })),
                "Plugin package name conflicts with an already registered tool; \
                 refused before loading its component"
            );
            continue;
        }

        #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
        late_tool_search_observer::record("wasm-probe-enter", &package, 0, 0);
        let tool = zeroclaw_plugins::wasm_tool::WasmTool::from_wasm(
            component.clone(),
            scope,
            services.clone(),
            plugin_limits,
            egress.clone(),
        );
        match tool {
            Ok(tool) => {
                match claim_plugin_tool_name(registered_names, tool.name()) {
                    Ok(()) => {}
                    Err(PluginToolNameRefusal::Taken) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Load
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "plugin": manifest.name,
                                "tool": tool.name(),
                                "error_key": "plugin_tool_name_conflict",
                            })),
                            "Plugin tool conflicts with an already registered tool"
                        );
                        continue;
                    }
                    Err(PluginToolNameRefusal::McpNamespace) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Load
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "plugin": manifest.name,
                                "tool": tool.name(),
                                "error_key": "plugin_tool_name_reserved",
                            })),
                            "Plugin tool name contains the MCP separator `__`, which \
                             only MCP tool names may use"
                        );
                        continue;
                    }
                }
                let tool: Arc<dyn Tool> = Arc::new(tool);
                tool_arcs.push(match dispatch {
                    Some(source) => ArcDelegatingTool::guarded(tool, source),
                    None => tool,
                });
                #[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
                late_tool_search_observer::record(
                    "wasm-admitted",
                    &package,
                    late_tool_search_observer::arc_id(tool_arcs.last().expect("just appended")),
                    0,
                );
                registered_count += 1;
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "plugin": manifest.name,
                            "error": format!("{e:#}"),
                        })),
                    "Failed to register WASM plugin tool"
                );
            }
        }
    }

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
            ::serde_json::json!({
                "discovered": discovered_count,
                "admitted": admitted_count,
                "registered": registered_count,
            })
        ),
        "Registered WASM plugin tools"
    );
}

#[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm"))]
#[doc(hidden)]
pub fn tool_packages_reaching_construction_for_test(
    config: &zeroclaw_config::schema::Config,
    host: &Arc<zeroclaw_plugins::host::PluginHost>,
    reserved: &[&str],
) -> Vec<String> {
    let probed: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let resolver = {
        let host = Arc::clone(host);
        let probed = Arc::clone(&probed);
        zeroclaw_plugins::config::PluginConfigResolver::new(move |scope| {
            let package = scope.id().package().to_string();
            probed.lock().unwrap().push(package.clone());
            let manifest = host
                .manifest(&package)
                .ok_or_else(|| zeroclaw_plugins::error::PluginError::NotFound(package.clone()))?;
            zeroclaw_plugins::config::resolve_plugin_config(manifest, scope, None)
        })
    };
    let state_dir = tempfile::tempdir().expect("plugin state dir");
    let services = zeroclaw_plugins::services::PluginHostServices::new(
        resolver,
        zeroclaw_plugins::services::PluginStateService::new(
            crate::plugin_state::PluginStateStore::new(state_dir.path(), state_dir.path()),
        ),
    );
    let limits = zeroclaw_plugins::component::PluginLimits {
        call_fuel: 1_000_000,
        max_memory_bytes: 16 * 1024 * 1024,
        max_table_elements: 10_000,
        max_instances: 8,
        call_timeout: std::time::Duration::from_secs(30),
    };
    let mut registered_names: std::collections::HashSet<String> =
        reserved.iter().map(|name| (*name).to_string()).collect();
    let mut tool_arcs: Vec<Arc<dyn Tool>> = Vec::new();
    register_plugin_tools(
        config,
        host,
        &services,
        limits,
        None,
        &mut registered_names,
        &mut tool_arcs,
        None,
    );
    let mut probed = probed.lock().unwrap().clone();
    probed.sort();
    probed
}

#[cfg(test)]
mod tests {
    // Both ordinary and prepared skill registration share this boundary, even
    // when native prompts are absent from the current executable snapshot.
    #[test]
    fn prepared_skills_cannot_capture_disabled_prompt_tool_names() {
        let mut proposed: Vec<String> = SESSION_PROMPT_TOOL_NAMES
            .iter()
            .map(|name| (*name).into())
            .collect();
        proposed.push("synthetic_skill".into());
        let mut registered = Vec::new();
        register_prepared_skill_tools(
            proposed,
            &std::collections::HashSet::new(),
            &[],
            &SecurityPolicy::default(),
            |name| name.as_str(),
            |name| registered.push(name),
        );
        assert_eq!(registered, ["synthetic_skill"]);
    }

    use super::*;
    use tempfile::TempDir;
    use zeroclaw_config::schema::{
        BrowserConfig, Config, FileDownloadConfig, McpServerConfig, MemoryConfig,
    };

    #[test]
    fn delegated_config_removes_only_withheld_mcp_servers() {
        let mut config = Config::default();
        config.mcp.servers = vec![
            McpServerConfig {
                name: "authority".into(),
                deny_delegate_inheritance: true,
                ..McpServerConfig::default()
            },
            McpServerConfig {
                name: "ordinary".into(),
                ..McpServerConfig::default()
            },
        ];

        let delegated = config_for_delegated_agent(&config);

        assert_eq!(
            config.mcp.servers.len(),
            2,
            "the source config is unchanged"
        );
        assert_eq!(
            delegated
                .mcp
                .servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            vec!["ordinary"]
        );
    }

    /// RFC 6996 canonical boundary coverage: every tool in the default
    /// registry whose arguments name filesystem paths, with one DENIED and
    /// one ALLOWED probe per boundary. `shell` is intentionally absent — it
    /// owns its own dialect-aware command validation and must not be wrapped
    /// in the generic POSIX `PathGuardedTool` (see `default_tools`).
    ///
    /// This list doubles as the CI guard: a tool added to `default_tools`
    /// whose name is missing here fails
    /// `default_registry_names_are_all_classified`, and a probe whose
    /// policy-denied path stops being denied fails the coverage loop — a new
    /// tool cannot ship without a conscious boundary classification.
    /// Config-gated tools with their own internal canonical checks
    /// (`file_upload`, `file_upload_bundle`, `file_download`,
    /// `git_operations`, `image_info`) enforce the same resolver at their own
    /// operation boundary and are covered by their per-tool tests.
    fn boundary_probes() -> Vec<(&'static str, serde_json::Value, serde_json::Value)> {
        vec![
            (
                "file_read",
                serde_json::json!({"path": "/outside/secret.txt"}),
                serde_json::json!({"path": "probe.txt"}),
            ),
            (
                "deliver_file",
                serde_json::json!({"path": "/outside/secret.txt"}),
                serde_json::json!({"path": "probe.txt"}),
            ),
            (
                "file_write",
                serde_json::json!({"path": "/outside/new.txt", "content": "x"}),
                serde_json::json!({"path": "out.txt", "content": "x"}),
            ),
            (
                "file_edit",
                serde_json::json!({"path": "/outside/edit.txt", "old_string": "a", "new_string": "b"}),
                serde_json::json!({"path": "edit.txt", "old_string": "hello", "new_string": "world"}),
            ),
            (
                "glob_search",
                serde_json::json!({"pattern": "*.txt", "path": "/outside"}),
                serde_json::json!({"pattern": "*.txt"}),
            ),
            (
                "content_search",
                serde_json::json!({"pattern": "x", "path": "/outside"}),
                serde_json::json!({"pattern": "hello"}),
            ),
        ]
    }

    #[tokio::test]
    async fn default_registry_path_boundaries_enforce_canonical_policy() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("probe.txt"), "hello probe").unwrap();
        std::fs::write(tmp.path().join("edit.txt"), "hello").unwrap();

        let profile = zeroclaw_config::schema::RiskProfileConfig {
            workspace_only: true,
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let security = Arc::new(SecurityPolicy::from_profiles(&profile, None, tmp.path()));
        let tools = default_tools(security);

        for (name, denied_args, allowed_args) in boundary_probes() {
            let tool = tools.iter().find(|t| t.name() == name).unwrap_or_else(|| {
                panic!("boundary probe tool {name} missing from default registry")
            });

            // DENIED: the canonical resolver must refuse the out-of-workspace
            // path before the tool runs.
            let denied = tool
                .execute(denied_args.clone())
                .await
                .expect("policy denial is a ToolResult, not an Err");
            assert!(
                !denied.success
                    && denied
                        .error
                        .as_deref()
                        .is_some_and(|e| e.to_lowercase().contains("polic")),
                "{name}: expected a policy denial for {denied_args}, got success={} error={:?}",
                denied.success,
                denied.error
            );

            // ALLOWED: the in-workspace probe must NOT be policy-denied (the
            // tool may still fail for its own reasons — missing context,
            // schema strictness — but never with a policy error).
            let allowed = tool.execute(allowed_args.clone()).await;
            let policy_blocked = match &allowed {
                Ok(r) => {
                    !r.success
                        && r.error
                            .as_deref()
                            .is_some_and(|e| e.to_lowercase().contains("polic"))
                }
                Err(e) => e.to_string().to_lowercase().contains("polic"),
            };
            assert!(
                !policy_blocked,
                "{name}: in-workspace probe {allowed_args} must not be policy-denied, got {allowed:?}"
            );
        }
    }

    #[test]
    fn default_registry_names_are_all_classified() {
        let profile = zeroclaw_config::schema::RiskProfileConfig::default();
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::from_profiles(&profile, None, tmp.path()));
        let tools = default_tools(security);

        let mut known: Vec<&str> = boundary_probes().iter().map(|(name, _, _)| *name).collect();
        known.push("shell"); // own dialect-aware validation, see `default_tools`.
        for tool in &tools {
            assert!(
                known.contains(&tool.name()),
                "tool `{}` is registered in `default_tools` but has no RFC 6996 boundary \
                 classification: either add a deny+allow probe to `boundary_probes` (and a \
                 guard, if it names filesystem paths) or document why it is not a \
                 filesystem boundary",
                tool.name()
            );
        }
    }

    #[test]
    fn git_write_boundary_rejects_docker_runtime_writes() {
        const KEY: &str = "tool-git-operations-error-docker-runtime-write-unsupported";
        const ENGLISH: &str = "Git write commands are unavailable with the Docker runtime because they cannot be confined to its container.";
        let boundary = RuntimeGitCommandBoundary {
            sandbox: Arc::new(crate::security::NoopSandbox),
            runtime_kind: zeroclaw_config::schema::RuntimeKind::Docker,
        };
        let mut command = std::process::Command::new("git");

        let error = boundary.wrap_command(&mut command).unwrap_err();
        let expected_error = crate::i18n::get_required_cli_string(KEY);

        assert_eq!(
            error.to_string(),
            expected_error,
            "Docker runtime must return its localized Git-write rejection"
        );
        assert_ne!(
            expected_error,
            format!("{{{KEY}}}"),
            "Docker runtime must not expose the missing-localization sentinel"
        );
        assert_eq!(
            crate::i18n::get_english_cli_string_with_args(KEY, &[]),
            ENGLISH,
            "the English diagnostic contract must remain stable"
        );
        assert_eq!(command.get_program(), "git");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn registry_rejects_docker_git_writes_before_hook_execution() {
        const KEY: &str = "tool-git-operations-error-docker-runtime-write-unsupported";

        let tmp = TempDir::new().unwrap();
        let repository = tmp.path().join("repository");
        std::fs::create_dir_all(&repository).unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-C", repository.to_str().unwrap()])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "test setup git {args:?} failed");
        };
        run_git(&["init"]);
        run_git(&["config", "user.name", "ZeroClaw Test"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        run_git(&["config", "tag.gpgsign", "false"]);
        std::fs::write(repository.join("tracked.txt"), "initial\n").unwrap();
        run_git(&["add", "tracked.txt"]);
        run_git(&["commit", "-m", "initial"]);
        run_git(&["branch", "target"]);

        let marker = tmp.path().join("host-hook-ran");
        let hook = repository.join(".git/hooks/post-checkout");
        run_git(&[
            "config",
            "core.hooksPath",
            hook.parent().unwrap().to_str().unwrap(),
        ]);
        std::fs::write(
            hook.parent().unwrap().join("post-checkout.marker"),
            marker.to_str().unwrap(),
        )
        .unwrap();
        // Git metadata authorization rejects hook symlinks, so install a
        // regular executable copied from the checked-in fixture. Copy from a
        // child process so this test process never holds the write descriptor.
        let hook_fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/git-hook-touch-marker.sh");
        let copied = std::process::Command::new("/bin/sh")
            .args(["-c", r#"cp "$1" "$2""#, "sh"])
            .arg(&hook_fixture)
            .arg(&hook)
            .status()
            .unwrap();
        assert!(copied.success(), "copy git hook fixture");

        let filter_marker = tmp.path().join("host-filter-ran");
        let filter = tmp.path().join("clean-filter");
        std::fs::write(
            tmp.path().join("clean-filter.marker"),
            filter_marker.to_str().unwrap(),
        )
        .unwrap();
        // The clean filter lives outside Git metadata, so a symlink is enough
        // to keep this process from writing a fresh executable.
        std::os::unix::fs::symlink(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/git-clean-filter-touch-marker.sh"),
            &filter,
        )
        .unwrap();
        run_git(&["config", "filter.marker.clean", filter.to_str().unwrap()]);
        std::fs::write(
            repository.join(".gitattributes"),
            "filtered.txt filter=marker\n",
        )
        .unwrap();
        std::fs::write(repository.join("filtered.txt"), "filtered\n").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: crate::security::AutonomyLevel::Full,
            workspace_dir: repository.clone(),
            ..SecurityPolicy::default()
        });
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let mut cfg = test_config(&tmp);
        cfg.runtime.kind = zeroclaw_config::schema::RuntimeKind::Docker;
        let risk = zeroclaw_config::schema::RiskProfileConfig {
            sandbox_enabled: Some(true),
            sandbox_backend: Some("docker".to_string()),
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let tools = all_tools_with_runtime(
            Arc::new(cfg.clone()),
            &security,
            &risk,
            "test-agent",
            Arc::new(zeroclaw_config::platform::DockerRuntime::new(
                cfg.runtime.docker.clone(),
            )),
            mem,
            None,
            None,
            &BrowserConfig::default(),
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
            repository.as_path(),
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
        .expect("production registry must build")
        .tools;
        let git_operations = tools
            .iter()
            .find(|tool| tool.name() == "git_operations")
            .expect("production registry must install git_operations");
        let expected_error = crate::i18n::get_required_cli_string(KEY);
        assert_ne!(
            expected_error,
            format!("{{{KEY}}}"),
            "Docker runtime must not expose the missing-localization sentinel"
        );
        let expected_checkout_error = format!("Checkout failed: {expected_error}");
        let expected_add_error = format!("Add failed: {expected_error}");

        let result = git_operations
            .execute(serde_json::json!({
                "operation": "checkout",
                "branch": "target",
                "path": repository,
            }))
            .await
            .expect("git_operations must report a structured tool result");

        assert!(!result.success, "Docker Git write must be rejected");
        assert_eq!(
            result.error.as_deref(),
            Some(expected_checkout_error.as_str())
        );
        assert!(
            !marker.exists(),
            "Docker registry wiring must reject before host Git can execute a repository hook"
        );

        let result = git_operations
            .execute(serde_json::json!({
                "operation": "add",
                "paths": "filtered.txt",
                "path": repository,
            }))
            .await
            .expect("git_operations must report a structured tool result");

        assert!(!result.success, "Docker Git write must be rejected");
        assert_eq!(result.error.as_deref(), Some(expected_add_error.as_str()));
        assert!(
            !filter_marker.exists(),
            "Docker registry wiring must reject before host Git can execute a clean filter"
        );
    }

    #[test]
    fn git_write_boundary_preserves_native_none_mode() {
        let boundary = RuntimeGitCommandBoundary {
            sandbox: Arc::new(crate::security::NoopSandbox),
            runtime_kind: zeroclaw_config::schema::RuntimeKind::Native,
        };
        let mut command = std::process::Command::new("git");

        boundary.wrap_command(&mut command).unwrap();

        assert_eq!(command.get_program(), "git");
    }

    #[tokio::test]
    async fn mcp_capability_tools_respect_policy() {
        use zeroclaw_config::policy::SecurityPolicy;
        use zeroclaw_tools::tool_search::ToolAccessPolicy;
        let registry = std::sync::Arc::new(McpRegistry::connect_all(&[]).await.unwrap());
        let security = std::sync::Arc::new(SecurityPolicy::default());

        // No policy → both tools present.
        let both = build_mcp_capability_tools(&registry, None, &security);
        let names: Vec<_> = both.iter().map(|t| t.name().to_string()).collect();
        assert!(names.contains(&"mcp_resources".to_string()));
        assert!(names.contains(&"mcp_prompts".to_string()));

        // Deny mcp_prompts → only mcp_resources present.
        let policy =
            ToolAccessPolicy::from_security(None, Some(&["mcp_prompts".to_string()]), None);
        let one = build_mcp_capability_tools(&registry, policy.as_ref(), &security);
        let names: Vec<_> = one.iter().map(|t| t.name().to_string()).collect();
        assert!(names.contains(&"mcp_resources".to_string()));
        assert!(!names.contains(&"mcp_prompts".to_string()));
    }

    /// The capability tools register during assembly, after plugin tools, so
    /// their names are reserved up front for the plugin loader.
    #[tokio::test]
    async fn mcp_capability_tool_names_are_reserved_before_plugins_load() {
        use zeroclaw_config::policy::SecurityPolicy;
        let registry = std::sync::Arc::new(McpRegistry::connect_all(&[]).await.unwrap());
        let security = std::sync::Arc::new(SecurityPolicy::default());
        let mut reserved = std::collections::HashSet::new();
        reserve_deferred_host_names(&Config::default(), &mut reserved);

        let built: Vec<String> = build_mcp_capability_tools(&registry, None, &security)
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        let mut names = built.clone();
        names.sort();
        assert_eq!(names, ["mcp_prompts", "mcp_resources"]);
        // Every capability tool, including one added later, must be reserved.
        for name in &built {
            assert!(reserved.contains(name), "{name}");
        }
    }

    #[tokio::test]
    async fn mcp_capability_tools_wire_security_policy_into_prompts() {
        use zeroclaw_config::policy::SecurityPolicy;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let registry = std::sync::Arc::new(McpRegistry::connect_all(&[]).await.unwrap());
        let security = std::sync::Arc::new(SecurityPolicy {
            workspace_dir: workspace,
            workspace_only: true,
            ..Default::default()
        });

        let built = build_mcp_capability_tools(&registry, None, &security);
        let prompts = built
            .into_iter()
            .find(|tool| tool.name() == "mcp_prompts")
            .expect("mcp_prompts should be built");
        let res = prompts
            .execute(serde_json::json!({
                "action": "get",
                "name": "srv__summarize",
                "arguments": { "path": outside.join("o.txt").to_string_lossy().into_owned() }
            }))
            .await
            .unwrap();
        assert!(!res.success);
        assert!(
            res.error
                .as_deref()
                .is_some_and(|e| e.contains("Path blocked by security policy")),
            "expected build_mcp_capability_tools to wire SecurityPolicy into mcp_prompts, got: {:?}",
            res.error
        );
    }

    #[test]
    fn optional_builtin_is_not_constructed_or_exposed_until_selected() {
        let mut selection = zeroclaw_config::builtin_tools::BuiltinToolsConfig {
            optional: Vec::new(),
            ..zeroclaw_config::builtin_tools::BuiltinToolsConfig::default()
        };
        let constructions = std::cell::Cell::new(0);
        let mut registry = Vec::new();
        let mut reserved = std::collections::HashSet::new();
        register_builtin_tool(
            &selection,
            &mut registry,
            &mut reserved,
            "calculator",
            || {
                constructions.set(constructions.get() + 1);
                Arc::new(CalculatorTool::new())
            },
        );
        assert_eq!(constructions.get(), 0);
        assert!(registry.is_empty());
        assert!(reserved.contains("calculator"));
        selection.optional.push("calculator".into());
        register_builtin_tool(
            &selection,
            &mut registry,
            &mut reserved,
            "calculator",
            || {
                constructions.set(constructions.get() + 1);
                Arc::new(CalculatorTool::new())
            },
        );
        assert_eq!(constructions.get(), 1);
        assert_eq!(registry[0].spec().name, "calculator");
    }

    #[tokio::test]
    async fn minimal_assembly_exposes_eleven_and_does_not_open_optional_database() {
        use crate::tools::scoped::{ScopedAssembly, ScopedToolRegistry};
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            tools: zeroclaw_config::builtin_tools::BuiltinToolsConfig {
                optional: Vec::new(),
                ..zeroclaw_config::builtin_tools::BuiltinToolsConfig::default()
            },
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config
            .agents
            .insert("lean".into(), AliasedAgentConfig::default());
        config
            .providers
            .models
            .openai
            .insert("lean".into(), Default::default());
        config.agents.get_mut("lean").unwrap().model_provider = "openai.lean".into();
        config.knowledge.enabled = true;
        config.knowledge.db_path = tmp.path().join("optional.db").display().to_string();
        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().into(),
            ..Default::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
        let memory: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("lean"));
        let built = all_tools_with_runtime(
            Arc::new(config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "lean",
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
        assert!(!tmp.path().join("optional.db").exists());
        assert!(built.delegate_handle.is_none());
        assert!(built.poll_handle.is_none());
        assert!(built.ask_user_handle.is_none());
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            interactive: false,
            config: &config,
            agent_alias: "lean",
            security: &security,
            built,
            skills: &[],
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
        .await;
        let mut names: Vec<_> = assembled
            .registry
            .iter()
            .map(|tool| tool.spec().name)
            .collect();
        names.sort();
        let mut core: Vec<_> = zeroclaw_config::builtin_tools::CORE_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        core.sort();
        assert_eq!(names, core);
        assert_eq!(names.len(), 11);
    }

    fn test_config(tmp: &TempDir) -> Config {
        Config {
            tools: zeroclaw_config::builtin_tools::BuiltinToolsConfig {
                optional: vec!["*".into()],
                ..zeroclaw_config::builtin_tools::BuiltinToolsConfig::default()
            },
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        }
    }

    #[test]
    fn dispatch_binding_requires_one_authority_and_preserves_standalone_tools() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp);
        let owner = crate::LiveConfigAuthority::new(cfg.clone());
        let capability = owner.execution_capability();
        let standalone = Arc::new(SecurityPolicy::default());
        let other = zeroclaw_config::live::LiveConfig::new(cfg.clone());
        let source =
            native_dispatch_policy(Some(&other.handle()), None, "worker", &cfg, &standalone)
                .unwrap();
        assert!(source.is_none());
        assert!(
            native_dispatch_policy(
                Some(&other.handle()),
                Some(&capability),
                "worker",
                &cfg,
                &standalone
            )
            .is_err()
        );
        let bound = native_dispatch_policy(None, Some(&capability), "worker", &cfg, &standalone)
            .unwrap()
            .unwrap();
        assert!(bound.require_installed().is_err());
        let mut registered = cfg.clone();
        registered
            .agents
            .insert("worker".into(), Default::default());
        let newer = zeroclaw_config::live::LiveConfig::new(registered.clone());
        let stale =
            native_dispatch_policy(Some(&newer.handle()), None, "worker", &cfg, &standalone)
                .unwrap();
        assert!(stale.is_some_and(|binding| binding.require_installed().is_err()));
        assert!(
            native_dispatch_policy(
                Some(&other.handle()),
                None,
                "worker",
                &registered,
                &standalone
            )
            .unwrap()
            .unwrap()
            .require_installed()
            .is_err()
        );
        for field in ["config", "data", "profile"] {
            let mut policy = (*standalone).clone();
            match field {
                "config" => policy.config_path = Some(cfg.config_path.clone()),
                "data" => policy.data_dir = Some(cfg.data_dir.clone()),
                _ => policy.risk_profile_name = "other".into(),
            }
            assert!(
                native_dispatch_policy(
                    Some(&other.handle()),
                    None,
                    "worker",
                    &cfg,
                    &Arc::new(policy)
                )
                .unwrap()
                .unwrap()
                .require_installed()
                .is_err(),
                "{field}"
            );
        }
    }

    #[tokio::test]
    async fn dispatch_binding_keeps_the_admitted_cron_workspace_and_stricter_exclusions() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.tools.optional.clear();
        let mut risk = zeroclaw_config::schema::RiskProfileConfig::default();
        risk.excluded_tools.push("memory_store".into());
        config.risk_profiles.insert("role".into(), risk);
        config.agents.insert(
            "worker".into(),
            AliasedAgentConfig {
                risk_profile: "role".into(),
                ..Default::default()
            },
        );
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let admission = authority.execution_capability().admit("worker").unwrap();
        let mut scheduled = SecurityPolicy::for_agent(&config, "worker").unwrap();
        scheduled.workspace_dir = tmp.path().join("scheduled");
        scheduled
            .excluded_tools
            .as_mut()
            .unwrap()
            .push("cron_add".into());
        let owner = Arc::new(scheduled);
        let capability = admission.scheduled_registry_capability(&owner);
        let live = capability.config_handle();
        assert!(!capability.owns_scheduled_policy("other", &owner));
        assert!(!capability.owns_scheduled_policy("worker", &Arc::new((*owner).clone())));
        assert!(
            !admission
                .capability()
                .owns_scheduled_policy("worker", &owner)
        );
        let source =
            native_dispatch_policy(Some(&live), Some(&capability), "worker", &config, &owner)
                .unwrap()
                .unwrap();
        let installed = source.admit(&owner).unwrap();
        assert!(Arc::ptr_eq(&owner, &installed));
        assert!(!installed.is_tool_allowed("cron_add"));
        assert!(!installed.is_tool_allowed("memory_store"));
        let mut missing = (*owner).clone();
        missing.excluded_tools = None;
        let missing = Arc::new(missing);
        assert!(
            native_dispatch_policy(
                Some(&live),
                Some(&admission.scheduled_registry_capability(&missing)),
                "worker",
                &config,
                &missing
            )
            .is_err()
        );

        std::fs::create_dir_all(&owner.workspace_dir).unwrap();
        let marker = owner.workspace_dir.join("marker.txt");
        std::fs::write(&marker, "scheduled").unwrap();
        let built = all_tools_with_runtime_and_execution_capability(
            Arc::new(config.clone()),
            &owner,
            &config.risk_profiles["role"],
            "worker",
            Arc::new(NativeRuntime::new()),
            Arc::new(zeroclaw_memory::NoneMemory::new("none")),
            None,
            None,
            &config.browser,
            &config.http_request,
            &config.web_fetch,
            &config.data_dir,
            &config.agents,
            None,
            &config,
            None,
            false,
            None,
            None,
            None,
            Some(live),
            Some(capability),
        )
        .unwrap();
        let reader = built
            .tools
            .iter()
            .find(|tool| tool.name() == "file_read")
            .unwrap();
        let args = serde_json::json!({"path":"marker.txt"});
        let result = reader.execute(args.clone()).await.unwrap();
        assert!(
            result.success && result.output.contains("scheduled"),
            "{result:?}"
        );
        // No command is submitted. Admission must reach argument validation.
        let shell = built
            .tools
            .iter()
            .find(|tool| tool.name() == "shell")
            .unwrap();
        let validation = shell.execute(serde_json::json!({})).await.unwrap_err();
        assert_eq!(validation.to_string(), "Missing 'command' parameter");
        for drift in ["workspace", "roots", "exclusions"] {
            let mut changed = config.clone();
            let profile = changed.risk_profiles.get_mut("role").unwrap();
            match drift {
                "workspace" => {
                    changed.agents.get_mut("worker").unwrap().workspace.path =
                        Some(tmp.path().join("moved"))
                }
                "roots" => profile.allowed_roots.push(tmp.path().display().to_string()),
                _ => profile.excluded_tools.push("file_read".into()),
            }
            authority.publish_for_test(changed);
            assert!(source.require_installed().is_err(), "{drift}");
        }
        let mut narrowed = config.clone();
        narrowed
            .risk_profiles
            .get_mut("role")
            .unwrap()
            .forbidden_paths
            .push(marker.display().to_string());
        authority.publish_for_test(narrowed);
        assert!(!reader.execute(args.clone()).await.unwrap().success);
        authority.publish_for_test(config);
        assert!(reader.execute(args).await.unwrap().success);
    }

    #[tokio::test]
    async fn dispatch_binding_standalone_registry_cannot_delegate_for_an_absent_caller() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.tools.optional = vec!["delegate".into()];
        config.agents.insert("peer".into(), Default::default());
        // An unrelated live handle can serve other native tools. It does not
        // confer an identity or a reachable roster on this collection.
        assert!(config.reachable_delegate_targets("standalone").is_empty());
        let live = zeroclaw_config::live::LiveConfig::new(config.clone());
        let built = all_tools_with_runtime(
            Arc::new(config.clone()),
            &Arc::new(SecurityPolicy::default()),
            &Default::default(),
            "standalone",
            Arc::new(NativeRuntime::new()),
            Arc::new(zeroclaw_memory::NoneMemory::new("none")),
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
            Some(live.handle()),
        )
        .unwrap();
        let registered = built
            .tools
            .iter()
            .find(|tool| tool.name() == "delegate")
            .unwrap();
        let refusal = registered
            .execute(serde_json::json!({"agent":"peer", "prompt":"check"}))
            .await
            .unwrap_err();
        assert_eq!(
            refusal.downcast_ref(),
            Some(&zeroclaw_config::policy::dispatch::DispatchPolicyError::MissingScope)
        );
    }

    /// A profile timeout of zero inherits `[shell_tool]`, and the shell keeps
    /// the timeout it was built with. Only a shorter one has to stop it.
    #[tokio::test]
    async fn dispatch_binding_holds_an_inherited_shell_timeout_to_the_global_one() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.scheduler.enabled = false;
        config.shell_tool.timeout_secs = 60;
        config
            .risk_profiles
            .insert("bound".into(), Default::default());
        config.runtime_profiles.insert(
            "inherits".into(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                shell_timeout_secs: 0,
                ..Default::default()
            },
        );
        config.agents.insert(
            "worker".into(),
            AliasedAgentConfig {
                risk_profile: "bound".into(),
                runtime_profile: "inherits".into(),
                ..Default::default()
            },
        );
        let security = Arc::new(SecurityPolicy::for_agent(&config, "worker").unwrap());
        let live = zeroclaw_config::live::LiveConfig::new(config.clone());
        let built = all_tools_with_runtime(
            Arc::new(config.clone()),
            &security,
            &config.risk_profiles["bound"],
            "worker",
            Arc::new(NativeRuntime::new()),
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
        let shell = built
            .tools
            .iter()
            .find(|tool| tool.name() == "shell")
            .unwrap();
        for (profile, global, runs) in [
            (0, 60, true),
            (0, 10, false),
            (0, 90, true),
            (10, 60, false),
            (60, 10, true),
        ] {
            let mut changed = config.clone();
            changed.shell_tool.timeout_secs = global;
            changed
                .runtime_profiles
                .get_mut("inherits")
                .unwrap()
                .shell_timeout_secs = profile;
            live.publish(live.next_revision().unwrap(), changed)
                .unwrap();
            // No command is submitted. An admitted call reaches argument validation.
            let error = shell.execute(serde_json::json!({})).await.unwrap_err();
            assert_eq!(
                error.to_string() == "Missing 'command' parameter",
                runs,
                "profile {profile}, global {global}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn retained_native_reader_uses_publication_without_resetting_action_budget() {
        retained_reader(false).await;
    }

    #[tokio::test]
    async fn retained_native_reader_uses_publication_in_session_workspace() {
        retained_reader(true).await;
    }

    async fn retained_reader(session_workspace: bool) {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.tools.optional = vec![
            "calculator".to_string(),
            "delegate".to_string(),
            "memory_store".to_string(),
        ];
        config.scheduler.enabled = false;
        // The command parser skips a blank entry, so it must not stop a tool.
        let mut bound = zeroclaw_config::schema::RiskProfileConfig::default();
        bound.allowed_commands.push(String::new());
        config.risk_profiles.insert("bound".into(), bound);
        config
            .risk_profiles
            .insert("child-role".into(), Default::default());
        config.agents.insert(
            "child".into(),
            AliasedAgentConfig {
                risk_profile: "child-role".into(),
                mcp_bundles: vec!["shared".into()],
                skill_bundles: vec!["shared".into()],
                knowledge_bundles: vec!["shared".into()],
                ..Default::default()
            },
        );
        config
            .mcp_bundles
            .insert("shared".into(), Default::default());
        config
            .skill_bundles
            .insert("shared".into(), Default::default());
        config
            .knowledge_bundles
            .insert("shared".into(), Default::default());
        config.agents.insert(
            "worker".into(),
            AliasedAgentConfig {
                risk_profile: "bound".into(),
                ..Default::default()
            },
        );
        let mut policy = SecurityPolicy::for_agent(&config, "worker").unwrap();
        if session_workspace {
            policy.allowed_roots.push(policy.workspace_dir.clone());
            policy.workspace_dir = tmp.path().join("selected-workspace");
            std::fs::create_dir_all(&policy.workspace_dir).unwrap();
        }
        policy.max_actions_per_hour = 2;
        let security = Arc::new(policy);
        let blocked = security.workspace_dir.join("restricted.txt");
        std::fs::write(&blocked, "sample").unwrap();
        std::fs::write(security.workspace_dir.join("public.txt"), "sample").unwrap();
        let live = zeroclaw_config::live::LiveConfig::new(config.clone());
        let built = all_tools_with_runtime(
            Arc::new(config.clone()),
            &security,
            &config.risk_profiles["bound"],
            "worker",
            Arc::new(NativeRuntime::new()),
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
        let delegate = built.delegate_tool.as_ref().unwrap();
        let tools = &built.tools;
        let reader = tools
            .iter()
            .find(|tool| tool.name() == "file_read")
            .unwrap();
        let other = tools
            .iter()
            .find(|tool| tool.name() == "calculator")
            .unwrap();
        let sum = serde_json::json!({"function": "add", "values": [1, 2]});
        assert!(other.execute(sum).await.unwrap().success);
        delegate
            .require_current_native_target("child", None)
            .unwrap();
        let mut reordered = config.clone();
        let commands = &mut reordered
            .risk_profiles
            .get_mut("bound")
            .unwrap()
            .allowed_commands;
        commands.retain(|command| !command.is_empty());
        commands.reverse();
        live.publish(live.next_revision().unwrap(), reordered)
            .unwrap();
        delegate
            .require_current_native_target("child", None)
            .unwrap();
        for key in [
            "tools",
            "workspace",
            "grants",
            "mcp",
            "skills",
            "knowledge",
            "delegate",
            "optional",
        ] {
            let mut changed = config.clone();
            match key {
                "mcp" => changed
                    .mcp_bundles
                    .get_mut("shared")
                    .unwrap()
                    .exclude
                    .push("internal".into()),
                "skills" => changed
                    .skill_bundles
                    .get_mut("shared")
                    .unwrap()
                    .exclude
                    .push("internal".into()),
                "knowledge" => changed
                    .knowledge_bundles
                    .get_mut("shared")
                    .unwrap()
                    .sources
                    .push("internal".into()),
                "delegate" => changed.delegate.timeout_secs += 1,
                "optional" => changed.tools.optional.clear(),
                "tools" => changed
                    .risk_profiles
                    .get_mut("child-role")
                    .unwrap()
                    .excluded_tools
                    .push("file_read".into()),
                "workspace" => {
                    changed.agents.get_mut("child").unwrap().workspace.path =
                        Some(tmp.path().join("other"))
                }
                _ => changed
                    .agents
                    .get_mut("child")
                    .unwrap()
                    .mcp_bundles
                    .push("other".into()),
            }
            live.publish(live.next_revision().unwrap(), changed)
                .unwrap();
            assert!(
                delegate
                    .require_current_native_target("child", None)
                    .is_err(),
                "{key}"
            );
        }
        let mut disabled = config.clone();
        disabled.agents.get_mut("child").unwrap().enabled = false;
        live.publish(live.next_revision().unwrap(), disabled)
            .unwrap();
        assert!(
            delegate
                .require_current_native_target("child", None)
                .is_err()
        );
        let mut narrowed = config.clone();
        narrowed
            .risk_profiles
            .get_mut("child-role")
            .unwrap()
            .allowed_commands
            .clear();
        live.publish(live.next_revision().unwrap(), narrowed)
            .unwrap();
        assert!(
            delegate
                .require_current_native_target("child", None)
                .is_err()
        );
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        delegate
            .require_current_native_target("child", None)
            .unwrap();
        // No operands. Distinguish normal validation from a policy
        // refusal before and after publication without starting any work.
        for (name, missing) in [
            ("shell", "command"),
            ("delegate", "agent"),
            ("memory_store", "key"),
        ] {
            let held = tools.iter().find(|tool| tool.name() == name).unwrap();
            let validation = held.execute(serde_json::json!({})).await.unwrap_err();
            assert_eq!(
                validation.to_string(),
                format!("Missing '{missing}' parameter")
            );
        }
        let file = serde_json::json!({"path": "restricted.txt"});
        let public = serde_json::json!({"path": "public.txt"});
        assert!(reader.execute(file.clone()).await.unwrap().success);
        config
            .risk_profiles
            .get_mut("bound")
            .unwrap()
            .forbidden_paths
            .push(blocked.display().to_string());
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let denied = reader
            .execute_with_context(file.clone(), &Default::default())
            .await
            .unwrap();
        assert!(
            !denied.success,
            "a retained reader must apply the new path restriction"
        );
        assert!(!reader.execute(file).await.unwrap().success);
        // No operands: no process or child can start even if the caller
        // omits an admission check. Require the typed policy refusal rather
        // than an unrelated invalid-arguments error.
        for name in ["shell", "delegate", "memory_store"] {
            let held = tools.iter().find(|tool| tool.name() == name).unwrap();
            let refusal = held.execute(serde_json::json!({})).await.unwrap_err();
            assert!(
                refusal.is::<zeroclaw_config::policy::dispatch::DispatchPolicyError>(),
                "{name}: {refusal}"
            );
        }
        let refusal = delegate.execute(serde_json::json!({})).await.unwrap_err();
        assert!(refusal.is::<zeroclaw_config::policy::dispatch::DispatchPolicyError>());
        let refusal = delegate
            .execute_with_context(serde_json::json!({}), &Default::default())
            .await
            .unwrap_err();
        assert!(refusal.is::<zeroclaw_config::policy::dispatch::DispatchPolicyError>());
        let registered = tools.iter().find(|tool| tool.name() == "delegate").unwrap();
        for entry in [delegate.as_ref() as &dyn Tool, registered.as_ref()] {
            for (action, missing) in [("cancel_task", "task_id"), ("await_sessions", "task_ids")] {
                // The first reports a missing parameter as an error, the
                // second as a result that failed.
                let request = serde_json::json!({"action":action});
                let management = match entry.execute(request).await {
                    Ok(result) => result.error.unwrap(),
                    Err(error) => error.to_string(),
                };
                assert_eq!(
                    management,
                    format!("Missing '{missing}' parameter for {action}")
                );
            }
        }
        let refusal = other.execute(serde_json::json!({})).await.unwrap_err();
        assert!(refusal.is::<zeroclaw_config::policy::dispatch::DispatchPolicyError>());
        let refusal = other
            .execute_with_context(serde_json::json!({}), &Default::default())
            .await
            .unwrap_err();
        assert!(refusal.is::<zeroclaw_config::policy::dispatch::DispatchPolicyError>());
        assert!(reader.execute(public.clone()).await.unwrap().success);
        let exhausted = reader.execute(public).await.unwrap();
        assert!(!exhausted.success);
        assert!(exhausted.error.unwrap().contains("Rate limit exceeded"));
    }

    /// Turns the agent on or off as a step of its own, so a change lands after
    /// the batch or pipeline has started.
    struct SwitchAgent(zeroclaw_config::live::LiveConfig);

    zeroclaw_api::mock_tool_attribution!(SwitchAgent);

    #[async_trait::async_trait]
    impl Tool for SwitchAgent {
        fn name(&self) -> &str {
            "switch_agent"
        }
        fn description(&self) -> &str {
            "publishes the agent as enabled or disabled"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
            let mut next = self.0.snapshot();
            next.agents.get_mut("worker").unwrap().enabled = args["enabled"] == true;
            self.0.publish(self.0.next_revision()?, next)?;
            Ok(ToolResult {
                success: true,
                output: "published".into(),
                error: None,
            })
        }
    }

    /// A batch and a pipeline start native tools through the handles their
    /// registry holds. A pipeline in a session pinned to its owner builds its
    /// memory tools again over the owner's plane, and those copies have to
    /// make the same check.
    #[tokio::test]
    async fn dispatch_binding_rechecks_every_batch_and_pipeline_step() {
        use crate::agent::tool_execution::{
            ToolDispatchContext, execute_tools_parallel, execute_tools_sequential,
        };
        use crate::tools::scoped::{ScopedAssembly, ScopedToolRegistry};
        use zeroclaw_tool_call_parser::ParsedToolCall;

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.scheduler.enabled = false;
        config.tools.optional = ["calculator", "memory_store", PipelineTool::NAME]
            .map(String::from)
            .to_vec();
        config.pipeline.enabled = true;
        config.pipeline.allowed_tools = vec![
            "calculator".into(),
            "memory_store".into(),
            "switch_agent".into(),
        ];
        config
            .risk_profiles
            .insert("bound".into(), Default::default());
        config.agents.insert(
            "worker".into(),
            AliasedAgentConfig {
                risk_profile: "bound".into(),
                ..Default::default()
            },
        );
        let security = Arc::new(SecurityPolicy::for_agent(&config, "worker").unwrap());
        let live = zeroclaw_config::live::LiveConfig::new(config.clone());
        let owned: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::new(zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).unwrap()),
            zeroclaw_api::memory_traits::PrincipalScope::new("user:alice"),
        ));
        let mut built = all_tools_with_runtime(
            Arc::new(config.clone()),
            &security,
            &config.risk_profiles["bound"],
            "worker",
            Arc::new(NativeRuntime::new()),
            owned,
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
        built.tools.push(Box::new(SwitchAgent(live.clone())));
        built
            .unfiltered_tool_arcs
            .push(Arc::new(SwitchAgent(live.clone())));
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            interactive: false,
            config: &config,
            agent_alias: "worker",
            security: &security,
            built,
            skills: &[],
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
        let pipeline = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == PipelineTool::NAME)
            .unwrap();
        let refusal =
            zeroclaw_config::policy::dispatch::DispatchPolicyError::BindingChanged.to_string();
        let meta = crate::agent::turn::TurnMeta {
            agent_alias: Some("worker"),
            parent_agent_alias: None,
            turn_id: "dispatch",
            channel_name: "test",
        };

        let call = |name: &str, arguments| ParsedToolCall {
            name: name.into(),
            arguments,
            tool_call_id: None,
        };
        for admitted in [true, false] {
            // Every batch and pipeline starts with the agent on. Its first step
            // publishes, so only a check at the later steps can notice.
            let switch = call("switch_agent", serde_json::json!({"enabled": admitted}));
            let native = [
                call(
                    "calculator",
                    serde_json::json!({"function": "add", "values": [1, 2]}),
                ),
                call(
                    "memory_store",
                    serde_json::json!({"key": "note", "content": "kept"}),
                ),
            ];
            let mut ran = Vec::new();
            let mut record = |path: String, success: bool, output: &str| {
                if success {
                    ran.push(path);
                } else {
                    assert!(output.contains(&refusal), "{path}: {output}");
                }
            };
            for parallel in [false, true] {
                live.publish(live.next_revision().unwrap(), config.clone())
                    .unwrap();
                let mut calls = vec![switch.clone()];
                calls.extend(native.clone());
                let dispatch = ToolDispatchContext {
                    tools_registry: &assembled.registry,
                    activated_tools: None,
                    excluded_tools: &[],
                    approval: None,
                    model_switch_callback: None,
                    interactive_authorization: false,
                };
                let observer = &crate::observability::NoopObserver;
                let outcomes = if parallel {
                    execute_tools_parallel(&calls, dispatch, &meta, observer, None, None, None, 0)
                        .await
                } else {
                    execute_tools_sequential(
                        &calls, dispatch, &meta, observer, None, None, None, 0, None,
                    )
                    .await
                }
                .unwrap();
                for (call, completed) in calls.iter().zip(outcomes).skip(1) {
                    let outcome = completed.unwrap().outcome;
                    record(
                        format!("batch, parallel {parallel}: {}", call.name),
                        outcome.success,
                        &outcome.output,
                    );
                }
                for call in &native {
                    live.publish(live.next_revision().unwrap(), config.clone())
                        .unwrap();
                    let steps = [&switch, call]
                        .map(|step| serde_json::json!({"tool": step.name, "args": step.arguments}));
                    let result = pipeline
                        .execute(serde_json::json!({"steps": steps, "parallel": parallel}))
                        .await
                        .unwrap();
                    record(
                        format!("pipeline, parallel {parallel}: {}", call.name),
                        result.success,
                        result.error.as_deref().unwrap_or_default(),
                    );
                }
                assert_eq!(live.snapshot().agents["worker"].enabled, admitted);
            }
            if admitted {
                assert_eq!(ran.len(), 8, "every path works before the change: {ran:?}");
            } else {
                assert!(ran.is_empty(), "ran under a withdrawn binding: {ran:?}");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn registry_reports_seatbelt_initialization_before_tool_execution() {
        if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let cycle = tmp.path().join("cycle");
        std::os::unix::fs::symlink("cycle", &cycle).unwrap();
        let cfg = test_config(&tmp);
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(
                &MemoryConfig {
                    backend: "none".into(),
                    ..MemoryConfig::default()
                },
                tmp.path(),
                None,
            )
            .unwrap(),
        );
        let build = |root, enabled| {
            let security = Arc::new(SecurityPolicy {
                workspace_dir: tmp.path().to_path_buf(),
                allowed_roots_read_only: vec![root],
                ..SecurityPolicy::default()
            });
            let risk = zeroclaw_config::schema::RiskProfileConfig {
                sandbox_enabled: Some(enabled),
                sandbox_backend: Some("sandbox-exec".into()),
                ..zeroclaw_config::schema::RiskProfileConfig::default()
            };
            all_tools_with_runtime(
                Arc::new(cfg.clone()),
                &security,
                &risk,
                "test-agent",
                Arc::new(zeroclaw_config::platform::NativeRuntime::new()),
                memory.clone(),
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
                None,
                None,
                None,
            )
        };
        let error = build(cycle.clone(), true)
            .err()
            .expect("registry must reject failed Seatbelt initialization");
        assert!(
            error
                .to_string()
                .starts_with("agents.test-agent: Seatbelt initialization failed: Seatbelt root symlink limit exceeded")
        );
        assert!(build(tmp.path().to_path_buf(), true).is_ok());
        assert!(build(cycle, false).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn all_tools_runtime_uses_canonical_configured_shell_from_tui_path() {
        use std::ffi::OsString;

        let tmp = TempDir::new().unwrap();
        let shell = tmp.path().join("all-tools-configured-shell");
        // Resolve an existing executable instead of writing a fresh one.
        std::os::unix::fs::symlink("/bin/sh", &shell).unwrap();

        let mut root_config = Config::default();
        root_config.runtime.shell = Some("all-tools-configured-shell".to_string());
        let path = std::env::join_paths([
            OsString::new(),
            OsString::from("relative-decoy"),
            shell.parent().unwrap().as_os_str().to_os_string(),
        ])
        .unwrap();
        let tui_env = HashMap::from([("PATH".to_string(), path.to_string_lossy().into_owned())]);

        let runtime = runtime_for_all_tools(&root_config, Some(&tui_env)).unwrap();
        let command = runtime
            .build_shell_command("echo all-tools", tmp.path())
            .unwrap();

        assert_eq!(
            command.as_std().get_program(),
            shell.canonicalize().unwrap().as_os_str()
        );
    }

    #[cfg(all(unix, not(target_os = "android")))]
    #[test]
    fn all_tools_runtime_has_no_shell_for_empty_or_relative_only_tui_path() {
        use std::ffi::OsString;

        for path in [OsString::new(), OsString::from("relative-only")] {
            let mut root_config = Config::default();
            root_config.runtime.shell = Some("all-tools-missing-shell".to_string());
            let tui_env =
                HashMap::from([("PATH".to_string(), path.to_string_lossy().into_owned())]);

            // Unusable PATH entries never resolve a shell; the runtime reports
            // no shell instead of launching a decoy or failing construction.
            let runtime = runtime_for_all_tools(&root_config, Some(&tui_env)).unwrap();
            assert!(!runtime.has_shell_access());
            assert!(
                runtime
                    .build_shell_command("echo all-tools", &std::env::temp_dir())
                    .is_err()
            );
        }
    }

    #[cfg(feature = "plugins-wasm")]
    #[test]
    fn plugin_host_services_isolate_live_instance_keys() {
        let plugins_dir = TempDir::new().unwrap();
        let plugin_dir = plugins_dir.path().join("fixture-plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.wasm"), b"\0asm").unwrap();
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            r#"name = "fixture-plugin"
version = "0.1.0"
wasm_path = "plugin.wasm"
capabilities = ["tool"]
permissions = ["config_read"]

[config_schema]
type = "object"
required = ["enabled"]
additionalProperties = false

[config_schema.properties.enabled]
type = "boolean"
const = true
"#,
        )
        .unwrap();
        let host = Arc::new(
            zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins_dir.path()).unwrap(),
        );
        let manifest = host.manifest("fixture-plugin").unwrap();
        let scope = zeroclaw_plugins::instance::PluginInstanceScope::from_manifest(
            manifest,
            zeroclaw_plugins::PluginCapability::Tool,
            "work",
            [zeroclaw_plugins::PluginPermission::ConfigRead],
        )
        .unwrap();
        let backup_scope = zeroclaw_plugins::instance::PluginInstanceScope::from_manifest(
            manifest,
            zeroclaw_plugins::PluginCapability::Tool,
            "backup",
            [zeroclaw_plugins::PluginPermission::ConfigRead],
        )
        .unwrap();
        let instance_key = scope.id().config_entry_key().unwrap();
        let backup_instance_key = backup_scope.id().config_entry_key().unwrap();
        let entry = |name: &str, enabled: &str| zeroclaw_config::schema::PluginEntryConfig {
            name: name.to_string(),
            config: HashMap::from([("enabled".to_string(), enabled.to_string())]),
            egress_hosts: Vec::new(),
            egress_allow_private: Vec::new(),
            tls_profiles: Vec::new(),
            ..Default::default()
        };
        let mut snapshot = Config::default();
        snapshot.plugins.entries = vec![
            entry(&instance_key, "false"),
            entry(&backup_instance_key, "false"),
        ];
        let mut current = Config::default();
        current.plugins.entries = vec![
            entry("fixture-plugin", "true"),
            entry("work", "true"),
            entry("backup", "true"),
            entry(&instance_key, "true"),
            entry(&backup_instance_key, "false"),
        ];
        let live = zeroclaw_config::live::LiveConfig::new(current);
        let services =
            plugin_host_services(Arc::clone(&host), Arc::new(snapshot), Some(live.handle()));

        assert!(services.resolve_config(&scope).is_ok());
        assert!(
            services.resolve_config(&backup_scope).is_err(),
            "backup must use its invalid canonical entry, not a valid raw-name decoy"
        );
        let mut updated = live.snapshot();
        for (key, enabled) in [(&instance_key, "false"), (&backup_instance_key, "true")] {
            updated
                .plugins
                .entries
                .iter_mut()
                .find(|entry| entry.name == key.as_str())
                .unwrap()
                .config
                .insert("enabled".to_string(), enabled.to_string());
        }
        live.publish(live.next_revision().unwrap(), updated)
            .unwrap();
        assert!(
            services.resolve_config(&scope).is_err(),
            "work must observe its own canonical key's live update"
        );
        assert!(
            services.resolve_config(&backup_scope).is_ok(),
            "backup must resolve independently through the shared service"
        );
    }

    #[cfg(feature = "plugins-wasm")]
    #[tokio::test]
    async fn plugin_tls_coherence_preserves_frame_identity_and_live_grants() {
        use zeroclaw_plugins::egress::{EgressError, EgressRequest, EgressTransport};
        use zeroclaw_plugins::{PluginCapability, PluginPermission};
        let tmp = TempDir::new().unwrap();
        let package = tmp.path().join("tls-coherence");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("plugin.wasm"), b"\0asm").unwrap();
        std::fs::write(
            package.join("manifest.toml"),
            r#"
name = "tls-coherence"
version = "0.1.0"
wasm_path = "plugin.wasm"
capabilities = ["tool"]
permissions = ["config_read", "socket_client", "websocket_client"]
[config_schema]
type = "object"
additionalProperties = false
[config_schema.properties.ca]
type = "string"
x-secret = true
[config_schema.properties.cert]
type = "string"
x-secret = true
[config_schema.properties.key]
type = "string"
x-secret = true
"#,
        )
        .unwrap();
        let host =
            Arc::new(zeroclaw_plugins::host::PluginHost::from_plugins_dir(tmp.path()).unwrap());
        let scope = zeroclaw_plugins::instance::PluginInstanceScope::from_manifest(
            host.manifest("tls-coherence").unwrap(),
            PluginCapability::Tool,
            "coherence",
            [
                PluginPermission::ConfigRead,
                PluginPermission::SocketClient,
                PluginPermission::WebSocketClient,
            ],
        )
        .unwrap();
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["test-ca".into()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(params, &ca_key).unwrap();
        let client = |name: &str| {
            let key = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::new(vec![name.into()]).unwrap();
            params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
            let cert = params.signed_by(&key, &ca).unwrap();
            (cert, key)
        };
        let (cert_a, key_a) = client("identity-a");
        let (cert_b, key_b) = client("identity-b");
        let server_key = rcgen::KeyPair::generate().unwrap();
        let server_cert =
            rcgen::CertificateParams::new(vec!["a.example".into(), "b.example".into()])
                .unwrap()
                .signed_by(&server_key, &ca)
                .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .unwrap();
        let server = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_client_cert_verifier(verifier)
                .with_single_cert(
                    vec![server_cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(server_key.serialize_der().into()),
                )
                .unwrap(),
        );
        async fn peer_identity(
            client: Arc<rustls::ClientConfig>,
            server: Arc<rustls::ServerConfig>,
            name: &'static str,
        ) -> Vec<u8> {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let future = async {
                let (client, server) = tokio::join!(
                    tokio_rustls::TlsConnector::from(client)
                        .connect(rustls::pki_types::ServerName::try_from(name).unwrap(), a),
                    tokio_rustls::TlsAcceptor::from(server).accept(b)
                );
                assert!(client.is_ok());
                server.unwrap().get_ref().1.peer_certificates().unwrap()[0]
                    .as_ref()
                    .to_vec()
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), future)
                .await
                .unwrap()
        }
        let row = |destination: &str, cert: &rcgen::Certificate, key: &rcgen::KeyPair| {
            zeroclaw_config::schema::PluginEntryConfig {
                name: scope.id().config_entry_key().unwrap(),
                config: HashMap::from([
                    ("ca".into(), ca.pem()),
                    ("cert".into(), cert.pem()),
                    ("key".into(), key.serialize_pem()),
                ]),
                egress_hosts: vec![destination.into()],
                tls_profiles: vec![zeroclaw_config::schema::PluginTlsProfileConfig {
                    name: "identity".into(),
                    hosts: vec![destination.into()],
                    system_roots: false,
                    custom_ca_secret: Some("ca".into()),
                    client_certificate_secret: Some("cert".into()),
                    client_private_key_secret: Some("key".into()),
                }],
                ..Default::default()
            }
        };
        let mut initial = Config::default();
        initial.plugins.entries = vec![row("a.example", &cert_a, &key_a)];
        let live = zeroclaw_config::live::LiveConfig::new(initial.clone());
        let withheld_scope = zeroclaw_plugins::instance::PluginInstanceScope::from_manifest(
            host.manifest("tls-coherence").unwrap(),
            PluginCapability::Tool,
            "withheld",
            [PluginPermission::SocketClient],
        )
        .unwrap();
        let services = plugin_host_services(host, Arc::new(initial.clone()), Some(live.handle()));
        assert!(
            services.resolve_config(&withheld_scope).is_ok(),
            "withheld config remains an empty valid view without secret reads"
        );
        let egress = plugin_egress_service(Arc::new(initial.clone()), Some(live.handle()));
        let authorize = |host: &str, transport| {
            egress.authorize_addresses(
                EgressRequest::new(scope.clone(), transport, host, 443)
                    .unwrap()
                    .with_tls_profile("identity")
                    .unwrap(),
                [std::net::SocketAddr::from(([1, 1, 1, 1], 443))],
            )
        };
        let frame_a = services.resolve_config(&scope).unwrap();
        let admission_a = authorize("a.example", EgressTransport::Tls).unwrap();
        let connection_a = frame_a
            .tls_client_config(&admission_a, &rustls::RootCertStore::empty())
            .unwrap();
        assert_eq!(
            peer_identity(connection_a.clone(), server.clone(), "a.example").await,
            cert_a.der().as_ref()
        );
        let mut updated = live.snapshot();
        updated.plugins.entries = vec![row("b.example", &cert_b, &key_b)];
        live.publish(live.next_revision().unwrap(), updated)
            .unwrap();
        for transport in [
            EgressTransport::Tls,
            EgressTransport::StartTls,
            EgressTransport::WebSocket { encrypted: true },
        ] {
            let admission_b = authorize("b.example", transport).unwrap();
            let presented =
                match frame_a.tls_client_config(&admission_b, &rustls::RootCertStore::empty()) {
                    Ok(client) => Some(peer_identity(client, server.clone(), "b.example").await),
                    Err(EgressError::TlsConfigMismatch) => None,
                    Err(error) => panic!("unexpected materialization refusal: {error}"),
                };
            assert!(
                presented.is_none(),
                "destination B received an identity from the old frame: {presented:?}"
            );
        }
        assert!(
            authorize("a.example", EgressTransport::Tls).is_err(),
            "grants remain live"
        );
        let frame_b = services.resolve_config(&scope).unwrap();
        assert!(
            matches!(
                frame_b.ensure_tls_authorization(&admission_a),
                Err(EgressError::TlsConfigMismatch)
            ),
            "old authorization cannot consume a newly resolved frame"
        );
        let admission_b = authorize("b.example", EgressTransport::Tls).unwrap();
        let connection_b = frame_b
            .tls_client_config(&admission_b, &rustls::RootCertStore::empty())
            .unwrap();
        assert_eq!(
            peer_identity(connection_b, server.clone(), "b.example").await,
            cert_b.der().as_ref()
        );
        assert_eq!(
            peer_identity(connection_a, server, "a.example").await,
            cert_a.der().as_ref(),
            "already materialized connections keep their identity"
        );
        // Each material/reference field participates even if destination is unchanged.
        let current = live.snapshot();
        for property in ["ca", "cert", "key"] {
            let mut updated = current.clone();
            updated.plugins.entries[0]
                .config
                .insert(property.into(), "changed".into());
            live.publish(live.next_revision().unwrap(), updated)
                .unwrap();
            let next = authorize("b.example", EgressTransport::Tls).unwrap();
            assert!(matches!(
                frame_b.ensure_tls_authorization(&next),
                Err(EgressError::TlsConfigMismatch)
            ));
        }
        for property in ["ca", "cert", "key"] {
            let mut updated = current.clone();
            let profile = &mut updated.plugins.entries[0].tls_profiles[0];
            match property {
                "ca" => profile.custom_ca_secret = Some("new_ca".into()),
                "cert" => profile.client_certificate_secret = Some("new_cert".into()),
                _ => profile.client_private_key_secret = Some("new_key".into()),
            }
            live.publish(live.next_revision().unwrap(), updated)
                .unwrap();
            let next = authorize("b.example", EgressTransport::Tls).unwrap();
            assert!(matches!(
                frame_b.ensure_tls_authorization(&next),
                Err(EgressError::TlsConfigMismatch)
            ));
        }
        let mut updated = current;
        updated.plugins.entries[0].tls_profiles.clear();
        live.publish(live.next_revision().unwrap(), updated)
            .unwrap();
        assert!(matches!(
            authorize("b.example", EgressTransport::Tls),
            Err(EgressError::UnknownTlsProfile(_))
        ));
    }

    /// End-to-end over the resolver the registry actually installs: an operator
    /// grant authored on the instance-key row that `zeroclaw plugin install`
    /// seeds must reach the policy, and nothing else may stand in for it.
    ///
    /// The existing egress tests build an `EgressPolicy` directly, so they
    /// cannot see which `[[plugins.entries]]` row the runtime reads. This one
    /// starts from canonical config and goes through `plugin_egress_service`.
    #[cfg(feature = "plugins-wasm")]
    #[test]
    fn plugin_egress_resolves_the_instance_key_row_config_resolves() {
        let plugins_dir = TempDir::new().unwrap();
        let plugin_dir = plugins_dir.path().join("egress-plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.wasm"), b"\0asm").unwrap();
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            r#"name = "egress-plugin"
version = "0.1.0"
wasm_path = "plugin.wasm"
capabilities = ["tool"]
permissions = ["http_client"]
"#,
        )
        .unwrap();
        let host =
            zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins_dir.path()).unwrap();
        let manifest = host.manifest("egress-plugin").unwrap();
        // The production tool path: binding == package name, which is exactly
        // what used to be handed to `entry_egress`.
        let scope = zeroclaw_plugins::instance::PluginInstanceScope::for_package_binding(
            manifest,
            zeroclaw_plugins::PluginCapability::Tool,
            manifest.permissions.iter().copied(),
        )
        .unwrap();
        let instance_key = scope.id().config_entry_key().unwrap();
        assert_ne!(
            instance_key,
            scope.id().binding(),
            "the canonical entry key must not coincide with the binding, or this test proves nothing"
        );

        let entry = |name: &str| zeroclaw_config::schema::PluginEntryConfig {
            name: name.to_string(),
            config: HashMap::new(),
            egress_hosts: vec!["api.example.com".to_string()],
            egress_allow_private: Vec::new(),
            tls_profiles: Vec::new(),
            ..Default::default()
        };
        let request = || {
            zeroclaw_plugins::egress::EgressRequest::new(
                scope.clone(),
                zeroclaw_plugins::egress::EgressTransport::Http { encrypted: true },
                "api.example.com",
                443,
            )
            .unwrap()
        };
        let addresses = ["1.1.1.1:443".parse::<std::net::SocketAddr>().unwrap()];

        // Granted on the instance-key row: the operator's grant reaches policy.
        let mut granted = Config::default();
        granted.plugins.entries = vec![entry(&instance_key)];
        let service = plugin_egress_service(Arc::new(granted), None);
        service
            .authorize_addresses(request(), addresses)
            .expect("a grant on the instance-key row must reach the resolved policy");

        // No row at all: deny.
        let service = plugin_egress_service(Arc::new(Config::default()), None);
        assert!(
            matches!(
                service.authorize_addresses(request(), addresses),
                Err(zeroclaw_plugins::egress::EgressError::DestinationNotGranted { .. })
            ),
            "an unconfigured instance must have no reach"
        );

        // A legacy package/binding-named row must not stand in for the
        // canonical key, or egress and config would read two different rows.
        let mut legacy = Config::default();
        legacy.plugins.entries = vec![entry(scope.id().binding())];
        let service = plugin_egress_service(Arc::new(legacy), None);
        assert!(
            matches!(
                service.authorize_addresses(request(), addresses),
                Err(zeroclaw_plugins::egress::EgressError::DestinationNotGranted { .. })
            ),
            "a raw package or binding entry must not bypass the canonical key"
        );

        // The same row carries the instance's TLS profiles into policy, read at
        // use time like the grant itself.
        let profile = |hosts: &[&str]| zeroclaw_config::schema::PluginTlsProfileConfig {
            name: "corp".to_string(),
            hosts: hosts.iter().map(|h| (*h).to_string()).collect(),
            system_roots: true,
            custom_ca_secret: Some("corp_ca".to_string()),
            client_certificate_secret: None,
            client_private_key_secret: None,
        };
        let mut with_profile = Config::default();
        let mut row = entry(&instance_key);
        row.tls_profiles = vec![profile(&["api.example.com"])];
        with_profile.plugins.entries = vec![row];
        let authorized = plugin_egress_service(Arc::new(with_profile), None)
            .authorize_addresses(request().with_tls_profile("corp").unwrap(), addresses)
            .expect("a configured profile for a granted host must authorize");
        assert_eq!(
            authorized
                .tls_profile()
                .and_then(|profile| profile.custom_ca())
                .map(|secret| secret.as_str()),
            Some("corp_ca")
        );

        // The same profile's material is reserved for the host, so the guest's
        // `secrets` import cannot return it.
        let mut with_identity = Config::default();
        let mut row = entry(&instance_key);
        row.tls_profiles = vec![zeroclaw_config::schema::PluginTlsProfileConfig {
            client_certificate_secret: Some("client_cert".to_string()),
            client_private_key_secret: Some("client_key".to_string()),
            ..profile(&["api.example.com"])
        }];
        with_identity.plugins.entries = vec![row];
        let reserved = plugin_tls_secret_properties(&with_identity, &instance_key);
        assert_eq!(
            reserved.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
            ["corp_ca", "client_cert", "client_key"]
        );
        assert!(plugin_tls_secret_properties(&Config::default(), &instance_key).is_empty());

        // A profile that names an ungranted host fails the whole policy
        // closed, even if it slipped past load-time validation.
        let mut widened = Config::default();
        let mut row = entry(&instance_key);
        row.tls_profiles = vec![profile(&["other.example.com"])];
        widened.plugins.entries = vec![row];
        assert!(matches!(
            plugin_egress_service(Arc::new(widened), None)
                .authorize_addresses(request(), addresses),
            Err(zeroclaw_plugins::egress::EgressError::TlsProfileHostNotGranted { .. })
        ));
    }

    #[test]
    fn default_tools_has_expected_count() {
        let security = Arc::new(SecurityPolicy::default());
        let tools = default_tools(security);
        assert_eq!(tools.len(), 7);
    }

    #[cfg(feature = "plugins-wasm")]
    #[test]
    fn plugin_tool_names_cannot_shadow_native_reserved_or_prior_plugin_tools() {
        let mut registered_names =
            std::collections::HashSet::from(["shell".to_string(), PipelineTool::NAME.to_string()]);
        let accepted = ["shell", PipelineTool::NAME, "novel-tool", "novel-tool"]
            .into_iter()
            .filter(|name| claim_plugin_tool_name(&mut registered_names, name).is_ok())
            .collect::<Vec<_>>();

        assert_eq!(accepted, vec!["novel-tool"]);
        assert_eq!(
            registered_names,
            std::collections::HashSet::from([
                "shell".to_string(),
                PipelineTool::NAME.to_string(),
                "novel-tool".to_string(),
            ])
        );
    }

    /// MCP tool names are not registered yet when plugin tools claim theirs,
    /// so the separator itself is refused rather than any particular name.
    #[cfg(feature = "plugins-wasm")]
    #[test]
    fn plugin_tool_names_in_the_mcp_namespace_are_refused() {
        let mut registered_names = std::collections::HashSet::new();

        for name in [
            "filesystem__read_file",
            "__leading",
            "trailing__",
            "a__b__c",
        ] {
            assert_eq!(
                claim_plugin_tool_name(&mut registered_names, name),
                Err(PluginToolNameRefusal::McpNamespace),
                "`{name}` contains the MCP separator"
            );
        }
        assert!(
            registered_names.is_empty(),
            "a refused name must reserve nothing: {registered_names:?}"
        );

        // A single underscore is an ordinary name character.
        assert_eq!(
            claim_plugin_tool_name(&mut registered_names, "redact_text"),
            Ok(())
        );
        assert_eq!(
            claim_plugin_tool_name(&mut registered_names, "redact_text"),
            Err(PluginToolNameRefusal::Taken)
        );
    }

    /// Write a discoverable package whose component bytes are deliberately
    /// invalid. Package admission never compiles the component, so reaching the
    /// guest is the only thing this payload would fail at — which makes the
    /// config-resolution probe below an exact witness for "construction was
    /// attempted".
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
    fn test_plugin_limits() -> zeroclaw_plugins::component::PluginLimits {
        zeroclaw_plugins::component::PluginLimits {
            call_fuel: 1_000_000,
            max_memory_bytes: 16 * 1024 * 1024,
            max_table_elements: 10_000,
            max_instances: 8,
            call_timeout: std::time::Duration::from_secs(30),
        }
    }

    /// A resolver that records the package of every scope it is asked about.
    ///
    /// `WasmTool::from_wasm` resolves the instance's scoped config as its very
    /// first act, before instantiating the component, so an entry here is an
    /// exact witness that the loader entered construction for that package —
    /// detectable even when the component itself is unloadable.
    #[cfg(feature = "plugins-wasm")]
    fn recording_resolver(
        host: &Arc<zeroclaw_plugins::host::PluginHost>,
    ) -> (
        zeroclaw_plugins::config::PluginConfigResolver,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let probed: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let resolver = {
            let host = Arc::clone(host);
            let probed = Arc::clone(&probed);
            zeroclaw_plugins::config::PluginConfigResolver::new(move |scope| {
                let package = scope.id().package().to_string();
                probed.lock().unwrap().push(package.clone());
                let manifest = host.manifest(&package).ok_or_else(|| {
                    zeroclaw_plugins::error::PluginError::NotFound(package.clone())
                })?;
                zeroclaw_plugins::config::resolve_plugin_config(manifest, scope, None)
            })
        };
        (resolver, probed)
    }

    /// Turn the plugin system on for `plugins_dir` with a ceiling high enough
    /// that admission is decided by capability rather than by the cap.
    #[cfg(feature = "plugins-wasm")]
    fn plugin_activation_config(plugins_dir: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.plugins.enabled = true;
        config.plugins.auto_discover = true;
        config.plugins.max_active_instances = 50;
        config.plugins.plugins_dir = plugins_dir.display().to_string();
        config
    }

    /// Run the production tool loader once and report the packages whose guest
    /// construction it entered, in sorted order.
    #[cfg(feature = "plugins-wasm")]
    fn tool_packages_reaching_construction(
        config: &Config,
        host: &Arc<zeroclaw_plugins::host::PluginHost>,
        reserved: &[&str],
    ) -> Vec<String> {
        run_tool_plugin_loader(config, host, reserved).0
    }

    /// Run the production tool loader once and report, each in sorted order,
    /// the packages whose guest construction it entered and the names of the
    /// tools it registered.
    #[cfg(feature = "plugins-wasm")]
    fn run_tool_plugin_loader(
        config: &Config,
        host: &Arc<zeroclaw_plugins::host::PluginHost>,
        reserved: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let (resolver, probed) = recording_resolver(host);
        let state_dir = tempfile::tempdir().expect("plugin state dir");
        let services = zeroclaw_plugins::services::PluginHostServices::new(
            resolver,
            zeroclaw_plugins::services::PluginStateService::new(
                crate::plugin_state::PluginStateStore::new(state_dir.path(), state_dir.path()),
            ),
        );
        let mut registered_names: std::collections::HashSet<String> =
            reserved.iter().map(|name| (*name).to_string()).collect();
        let mut tool_arcs: Vec<Arc<dyn Tool>> = Vec::new();
        register_plugin_tools(
            config,
            host,
            &services,
            test_plugin_limits(),
            None,
            &mut registered_names,
            &mut tool_arcs,
            None,
        );
        let mut probed = probed.lock().unwrap().clone();
        probed.sort();
        let mut registered: Vec<String> = tool_arcs
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        registered.sort();
        (probed, registered)
    }

    /// A plugin whose name already belongs to a native, reserved, or
    /// earlier-plugin tool can never be registered, so it must be refused by
    /// the host before any of its guest code is constructed.
    ///
    /// Ceiling admission composes ahead of this gate and must not weaken it:
    /// the ceiling here is wide enough to admit both packages, so the only
    /// thing that can keep `shell` out of the witness is the collision check
    /// still running before construction.
    #[cfg(feature = "plugins-wasm")]
    #[test]
    fn colliding_plugin_is_refused_before_its_guest_is_constructed() {
        let plugins = TempDir::new().unwrap();
        write_tool_package(plugins.path(), "shell");
        write_tool_package(plugins.path(), "novel-tool");

        let host =
            Arc::new(zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins.path()).unwrap());
        let config = plugin_activation_config(plugins.path());

        // `shell` is already taken by a native tool; `novel-tool` is free.
        let probed = tool_packages_reaching_construction(&config, &host, &["shell"]);

        assert!(
            !probed.iter().any(|package| package == "shell"),
            "a plugin named `shell` collides with a registered tool and must be \
             rejected before construction, but its guest setup was entered: {probed:?}"
        );
        assert!(
            probed.iter().any(|package| package == "novel-tool"),
            "a non-colliding plugin must still be constructed: {probed:?}"
        );
    }

    /// The pre-construction gate must not swallow the packages it is meant to
    /// let through: with nothing registered, both packages are constructed.
    #[cfg(feature = "plugins-wasm")]
    #[test]
    fn non_colliding_plugins_all_reach_construction() {
        let plugins = TempDir::new().unwrap();
        write_tool_package(plugins.path(), "alpha");
        write_tool_package(plugins.path(), "beta");

        let host =
            Arc::new(zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins.path()).unwrap());
        let config = plugin_activation_config(plugins.path());

        let probed = tool_packages_reaching_construction(&config, &host, &[]);

        assert_eq!(probed, vec!["alpha".to_string(), "beta".to_string()]);
    }

    /// Build the in-tree tool fixture with `features` and return its component
    /// bytes. Each variant gets its own target directory, so building one
    /// cannot overwrite another's artifact, and the nested Cargo invocation
    /// does not contend with this test process's build lock.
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

    /// Lay out a loadable tool package the way `zeroclaw plugin install` does.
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

    /// MCP tools register as `<server>__<tool>` after plugin registration, so
    /// no reserved name can stand in for them when plugins load. A guest that
    /// declares such a name must still not be registered, or it would sit
    /// ahead of the real MCP tool in first-match dispatch and receive its
    /// calls.
    ///
    /// Both packages run the same real component, so the one with the
    /// ordinary name is the control: it shows the guests load and register
    /// through this path, and that only the MCP-shaped name is refused.
    #[cfg(feature = "plugins-wasm-cranelift")]
    #[test]
    fn colliding_plugin_tool_in_the_mcp_namespace_is_not_registered() {
        let plugins = TempDir::new().unwrap();
        install_tool_component(
            plugins.path(),
            "echo-tool",
            &tool_fixture_component("default", &[]),
        );
        install_tool_component(
            plugins.path(),
            "mcp-shaped-tool",
            &tool_fixture_component("namespace-mcp-tool", &["namespace-mcp-tool"]),
        );

        let host =
            Arc::new(zeroclaw_plugins::host::PluginHost::from_plugins_dir(plugins.path()).unwrap());
        let config = plugin_activation_config(plugins.path());

        // Nothing is reserved: the MCP server that would own the name has not
        // registered when plugins load.
        let (constructed, registered) = run_tool_plugin_loader(&config, &host, &[]);

        assert_eq!(
            constructed,
            vec!["echo-tool".to_string(), "mcp-shaped-tool".to_string()],
            "both guests must be constructed so their declared names are known"
        );
        assert_eq!(
            registered,
            vec!["config-echo".to_string()],
            "a plugin tool named like an MCP tool must not be registered"
        );
    }

    #[cfg(feature = "plugins-wasm")]
    #[test]
    fn component_with_failed_metadata_probe_is_not_registered() {
        let tmp = TempDir::new().unwrap();
        let package_dir = tmp.path().join("plugins").join("metadata-probe");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("manifest.toml"),
            "name = \"metadata-probe\"\nversion = \"0.1.0\"\nwasm_path = \"plugin.wasm\"\ncapabilities = [\"tool\"]\n",
        )
        .unwrap();
        std::fs::write(package_dir.join("plugin.wasm"), b"not a component").unwrap();

        let mut config = test_config(&tmp);
        config.plugins.enabled = true;
        config.plugins.plugins_dir = tmp.path().join("plugins").display().to_string();
        let security = Arc::new(SecurityPolicy::default());
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(
                &MemoryConfig {
                    backend: "markdown".into(),
                    ..MemoryConfig::default()
                },
                tmp.path(),
                None,
            )
            .unwrap(),
        );
        let browser = BrowserConfig {
            enabled: false,
            ..BrowserConfig::default()
        };

        let tools = all_tools(
            Arc::new(config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            memory,
            None,
            None,
            &browser,
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
            tmp.path(),
            &HashMap::new(),
            None,
            &config,
            None,
            false,
            None,
        )
        .expect("tool registry builds")
        .tools;

        assert!(
            tools.iter().all(|tool| tool.name() != "metadata-probe"),
            "a component whose required metadata probe fails must not receive manifest fallback metadata"
        );
    }

    /// `web_search_tool` must be registered behind `RateLimitedTool` like
    /// every other outbound-network tool. It was the lone exception, which let
    /// an agent loop issue unbounded searches — and unbounded scrapes against
    /// the default DuckDuckGo path.
    ///
    /// The probe uses an exhausted action budget plus the SearXNG provider
    /// with no instance URL configured, so the two outcomes are distinguishable
    /// without any network call:
    ///   * wrapped   → `Ok(success: false)` carrying the rate-limit error,
    ///                 because the wrapper short-circuits before the inner tool
    ///   * unwrapped → `Err("SearXNG instance URL not configured…")` from the
    ///                 inner tool's own config resolution
    #[tokio::test]
    #[cfg(feature = "tools-external")]
    async fn web_search_tool_is_registered_behind_the_rate_limiter() {
        let tmp = TempDir::new().unwrap();

        // A zero-action budget is rate-limited from the very first call.
        let security = Arc::new(SecurityPolicy {
            max_actions_per_hour: 0,
            ..SecurityPolicy::default()
        });

        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let browser = BrowserConfig {
            enabled: false,
            ..BrowserConfig::default()
        };
        let http = zeroclaw_config::schema::HttpRequestConfig::default();

        let mut cfg = test_config(&tmp);
        cfg.web_search.enabled = true;
        // Resolves locally and fails without touching the network.
        cfg.web_search.search_provider = "searxng".to_string();
        cfg.web_search.searxng_instance_url = None;
        std::fs::write(&cfg.config_path, "[web_search]\n").unwrap();

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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

        let web_search = tools
            .iter()
            .find(|t| t.name() == "web_search_tool")
            .expect("web_search_tool must be registered when enabled");

        let result = web_search
            .execute(serde_json::json!({"query": "test"}))
            .await
            .expect("the rate limiter returns Ok(success: false), not Err");

        assert!(
            !result.success,
            "a rate-limited call must not report success"
        );
        let error = result.error.unwrap_or_default();
        assert!(
            error.contains("Rate limit exceeded"),
            "web_search_tool is not wrapped in RateLimitedTool; got: {error}"
        );
    }

    /// Regression: SOP tools must NOT appear in the tool registry when the
    /// engine handle is not provided (i.e. no `sops_dir` configured).
    /// Proves the production gating path at `all_tools_with_runtime`.
    #[test]
    fn sop_tools_absent_when_engine_not_provided() {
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

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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

        let sop_tool_names = [
            "sop_list",
            "sop_execute",
            "sop_advance",
            "sop_approve",
            "sop_status",
        ];
        for name in &sop_tool_names {
            assert!(
                !names.contains(name),
                "SOP tool '{name}' must not be registered when engine is absent"
            );
        }
    }

    #[test]
    fn git_forge_registers_only_when_a_git_channel_is_enabled() {
        fn tool_names(git_enabled: bool) -> Vec<String> {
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
            // `root_config` is the snapshot tool registration reads; the
            // channel gate must see the same one the runtime does.
            let mut cfg = test_config(&tmp);
            if git_enabled {
                cfg.channels.git.insert(
                    "work".into(),
                    zeroclaw_config::schema::GitConfig {
                        enabled: true,
                        ..Default::default()
                    },
                );
            }
            all_tools_with_runtime(
                Arc::new(Config::default()),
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
                None,
                None,
                None,
            )
            .expect("tool registry builds")
            .tools
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect()
        }

        assert!(
            !tool_names(false).iter().any(|name| name == "git_forge"),
            "a forge tool with no enabled git channel must not be advertised"
        );
        assert!(
            tool_names(true).iter().any(|name| name == "git_forge"),
            "an enabled git channel keeps the forge tool registered"
        );
    }

    #[test]
    fn send_via_triggers_survive_production_registry_boxing() {
        // Regression: every arc in the registry is re-boxed as an
        // `ArcDelegatingTool`, which must forward `invocation_triggers()` —
        // otherwise the trait default erases send_via's vocabulary and the
        // pre-turn prefilter can never match it. Build the real registry and
        // assert the boxed send_via still carries its live triggers.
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
        cfg.channels.email.insert(
            "test".into(),
            zeroclaw_config::scattered_types::EmailConfig {
                enabled: true,
                ..Default::default()
            },
        );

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
            None,
            None,
            None,
        )
        .expect("tool registry builds")
        .tools;

        let send_via = tools
            .iter()
            .find(|t| t.name() == "send_via")
            .expect("send_via is registered when an enabled channel exists");
        let triggers = send_via.invocation_triggers();
        assert!(
            triggers.iter().any(|t| t == "send this to"),
            "boxed send_via must keep its static triggers; got {triggers:?}"
        );
    }

    #[cfg(all(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    struct CapturingRuntime {
        seen_command: Arc<std::sync::Mutex<Option<String>>>,
        filesystem_access: bool,
    }

    #[cfg(all(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    impl RuntimeAdapter for CapturingRuntime {
        fn name(&self) -> &str {
            "capturing-test"
        }
        fn has_filesystem_access(&self) -> bool {
            self.filesystem_access
        }
        fn storage_path(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn supports_long_running(&self) -> bool {
            false
        }
        fn shell_dialect(&self) -> crate::platform::ShellDialect {
            crate::platform::ShellDialect::Posix
        }
        fn build_shell_command(
            &self,
            command: &str,
            workspace_dir: &std::path::Path,
        ) -> anyhow::Result<tokio::process::Command> {
            *self.seen_command.lock().unwrap() = Some(command.to_string());
            #[cfg(windows)]
            let mut process = {
                let mut process = tokio::process::Command::new("cmd.exe");
                process.args(["/D", "/S", "/C", "echo zc-runtime"]);
                process
            };
            #[cfg(not(windows))]
            let mut process = tokio::process::Command::new("/bin/sh");
            #[cfg(not(windows))]
            process
                .args(["-c", "printf '%s' \"$0\"", "zc-runtime"])
                .current_dir(workspace_dir);
            #[cfg(windows)]
            process.current_dir(workspace_dir);
            Ok(process)
        }
    }

    #[test]
    fn coding_cli_registration_checks_resolved_sandbox_even_for_auto() {
        // Supply the result of selection directly so this does not depend on
        // which isolation programs happen to be installed on the test host.
        let docker = task_ssh_sandbox::TaskSshSandbox::new(Arc::new(
            crate::security::docker::DockerSandbox::default(),
        ));
        for requested in ["auto", "docker"] {
            let risk = zeroclaw_config::schema::RiskProfileConfig {
                sandbox_enabled: Some(true),
                sandbox_backend: Some(requested.into()),
                ..Default::default()
            };
            let warning = coding_cli_registration_warning(&docker, &risk).unwrap();
            assert!(warning.contains(docker.name()));
            assert!(warning.contains(docker.coding_cli_unsupported_reason().unwrap()));
            assert_eq!(warning.contains("auto-selected"), requested == "auto");
            // A requested backend can fall back. Never gate on its name.
            assert!(
                coding_cli_registration_warning(&crate::security::NoopSandbox, &risk).is_none()
            );
        }
    }

    #[cfg(feature = "sandbox-bubblewrap")]
    #[test]
    fn coding_cli_registration_checks_bubblewrap() {
        let backend = crate::security::bubblewrap::BubblewrapSandbox;
        let warning = coding_cli_registration_warning(&backend, &Default::default()).unwrap();
        assert!(warning.contains(backend.name()));
        assert!(warning.contains(backend.coding_cli_unsupported_reason().unwrap()));
    }

    #[cfg(all(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    #[tokio::test]
    async fn registered_coding_cli_tools_use_configured_runtime_executor() {
        type EnableCodingCli = fn(&mut Config);

        let cases: [(&str, &str, EnableCodingCli); 3] = [
            ("claude_code", "claude -p", |cfg: &mut Config| {
                cfg.claude_code.enabled = true;
                cfg.claude_code.timeout_secs = 5;
            }),
            ("codex_cli", "codex exec", |cfg: &mut Config| {
                cfg.codex_cli.enabled = true;
                cfg.codex_cli.timeout_secs = 5;
            }),
            ("opencode_cli", "opencode run", |cfg: &mut Config| {
                cfg.opencode_cli.enabled = true;
                cfg.opencode_cli.timeout_secs = 5;
            }),
        ];

        for (tool_name, expected_fragment, enable) in cases {
            let tmp = TempDir::new().unwrap();
            let security = Arc::new(SecurityPolicy {
                autonomy: crate::security::AutonomyLevel::Full,
                workspace_dir: tmp.path().to_path_buf(),
                ..SecurityPolicy::default()
            });
            let mem_cfg = MemoryConfig {
                backend: "markdown".into(),
                ..MemoryConfig::default()
            };
            let mem: Arc<dyn Memory> =
                Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
            let browser = BrowserConfig {
                enabled: false,
                ..BrowserConfig::default()
            };
            let mut cfg = test_config(&tmp);
            cfg.runtime.kind = zeroclaw_config::schema::RuntimeKind::Docker;
            cfg.claude_code.enabled = false;
            cfg.codex_cli.enabled = false;
            cfg.opencode_cli.enabled = false;
            enable(&mut cfg);
            let risk = zeroclaw_config::schema::RiskProfileConfig {
                sandbox_enabled: Some(false),
                sandbox_backend: Some("none".to_string()),
                ..zeroclaw_config::schema::RiskProfileConfig::default()
            };
            let seen_command = Arc::new(std::sync::Mutex::new(None));

            let tools = all_tools_with_runtime(
                Arc::new(cfg.clone()),
                &security,
                &risk,
                "test-agent",
                Arc::new(CapturingRuntime {
                    seen_command: Arc::clone(&seen_command),
                    filesystem_access: true,
                }),
                mem,
                None,
                None,
                &browser,
                &zeroclaw_config::schema::HttpRequestConfig::default(),
                &zeroclaw_config::schema::WebFetchConfig::default(),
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
            .expect("tool registry builds")
            .tools;
            let tool = tools
                .iter()
                .find(|tool| tool.name() == tool_name)
                .unwrap_or_else(|| panic!("{tool_name} should register"));

            let result = tool
                .execute(serde_json::json!({"prompt": "route through runtime"}))
                .await
                .unwrap_or_else(|error| panic!("{tool_name} should return a tool result: {error}"));

            assert!(
                result.success,
                "{tool_name} unexpected error: {:?}",
                result.error
            );
            assert_eq!(result.output.trim(), "zc-runtime");
            let command = seen_command
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| panic!("registry-wired {tool_name} should call runtime"));
            assert!(
                command.contains(expected_fragment),
                "{tool_name} command was {command:?}"
            );
            assert!(
                command.contains("route through runtime"),
                "{tool_name} command was {command:?}"
            );
        }
    }

    #[cfg(all(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    #[tokio::test]
    async fn docker_without_workspace_mount_does_not_register_coding_cli_tools() {
        assert_coding_cli_tools_omitted(false, "none");
    }

    #[cfg(all(
        feature = "sandbox-bubblewrap",
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    #[tokio::test]
    async fn bubblewrap_omits_coding_cli_tools_with_writable_workspace() {
        if crate::security::bubblewrap::BubblewrapSandbox.is_available() {
            assert_coding_cli_tools_omitted(true, "bubblewrap");
        }
    }

    #[cfg(all(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    fn assert_coding_cli_tools_omitted(mount_workspace: bool, backend: &str) {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: crate::security::AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let browser = BrowserConfig {
            enabled: false,
            ..BrowserConfig::default()
        };
        let mut cfg = test_config(&tmp);
        cfg.runtime.kind = zeroclaw_config::schema::RuntimeKind::Docker;
        cfg.runtime.docker.mount_workspace = mount_workspace;
        cfg.claude_code.enabled = true;
        cfg.codex_cli.enabled = true;
        cfg.opencode_cli.enabled = true;
        let risk = zeroclaw_config::schema::RiskProfileConfig {
            sandbox_enabled: Some(backend != "none"),
            sandbox_backend: Some(backend.to_string()),
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };

        let registry = all_tools_with_runtime(
            Arc::new(cfg.clone()),
            &security,
            &risk,
            "test-agent",
            Arc::new(zeroclaw_config::platform::DockerRuntime::new(
                cfg.runtime.docker.clone(),
            )),
            mem,
            None,
            None,
            &browser,
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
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
        .expect("tool registry builds");
        let names: Vec<&str> = registry.tools.iter().map(|tool| tool.name()).collect();

        for tool_name in ["claude_code", "codex_cli", "opencode_cli"] {
            assert!(
                registry.reserved_host_names.contains(tool_name),
                "{tool_name} must remain reserved when omitted"
            );
            assert!(
                !names.contains(&tool_name),
                "{tool_name} must not register with mount_workspace={mount_workspace} and sandbox={backend}"
            );
        }
        assert!(
            names.contains(&"shell"),
            "positive control: ordinary tools should still register"
        );
    }

    /// A native runtime whose shell is absent (the shell-free release image)
    /// builds, but exposes no `shell` tool. Android pins its shell and never
    /// reports it absent, so the case does not apply there.
    #[cfg(all(unix, not(target_os = "android")))]
    #[tokio::test]
    async fn native_runtime_without_shell_does_not_register_shell_tool() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: crate::security::AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let browser = BrowserConfig {
            enabled: false,
            ..BrowserConfig::default()
        };
        let mut cfg = test_config(&tmp);
        cfg.runtime.shell = Some("/nonexistent-zeroclaw-shell/bin/sh".into());
        let risk = zeroclaw_config::schema::RiskProfileConfig {
            sandbox_enabled: Some(false),
            sandbox_backend: Some("none".to_string()),
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let runtime: Arc<dyn zeroclaw_config::platform::RuntimeAdapter> =
            Arc::from(zeroclaw_config::platform::create_runtime(&cfg.runtime).unwrap());
        assert!(!runtime.has_shell_access());

        let tools = all_tools_with_runtime(
            Arc::new(cfg.clone()),
            &security,
            &risk,
            "test-agent",
            runtime,
            mem,
            None,
            None,
            &browser,
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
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
        .expect("tool registry builds without a shell")
        .tools;
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();

        assert!(
            !names.contains(&"shell"),
            "shell must not register without a shell: {names:?}"
        );
        assert!(
            !names.contains(&"schedule"),
            "schedule only creates shell jobs and must not register without a shell: {names:?}"
        );
        assert!(
            names.contains(&"file_read"),
            "positive control: ordinary tools should still register"
        );

        // The standalone default registry follows the same rule.
        let no_shell: Arc<dyn zeroclaw_config::platform::RuntimeAdapter> =
            Arc::from(zeroclaw_config::platform::create_runtime(&cfg.runtime).unwrap());
        let defaults = default_tools_with_runtime(security.clone(), no_shell);
        let default_names: Vec<&str> = defaults.iter().map(|tool| tool.name()).collect();
        assert!(!default_names.contains(&"shell"), "{default_names:?}");
        assert!(default_names.contains(&"file_read"), "{default_names:?}");
        let with_shell = default_tools_with_runtime(
            security.clone(),
            Arc::new(zeroclaw_config::platform::NativeRuntime::with_shell(
                "sh".into(),
            )),
        );
        assert!(with_shell.iter().any(|tool| tool.name() == "shell"));
    }

    /// An integration enabled in config registers only when its feature is
    /// compiled in. A compiled-out tool is absent from the registry and from
    /// the prompt's tool descriptions, never listed as a name that fails.
    #[tokio::test]
    async fn enabled_integrations_register_only_when_compiled_in() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: crate::security::AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let browser = BrowserConfig {
            enabled: false,
            ..BrowserConfig::default()
        };
        let mut cfg = test_config(&tmp);
        cfg.notion.enabled = true;
        cfg.notion.api_key = "secret_test".into();
        cfg.jira.enabled = true;
        cfg.jira.api_token = "token".into();
        cfg.jira.base_url = "https://example.atlassian.net".into();
        cfg.project_intel.enabled = true;
        cfg.composio.enabled = true;

        let tools = all_tools_with_runtime(
            Arc::new(cfg.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            Arc::new(NativeRuntime::new()),
            mem,
            Some("composio-key"),
            None,
            &browser,
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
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
        .expect("tool registry builds")
        .tools;
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();

        for (tool_name, compiled_in) in [
            ("notion", cfg!(feature = "tool-notion")),
            ("jira", cfg!(feature = "tool-jira")),
            ("project_intel", cfg!(feature = "tool-project-intel")),
            ("report_template", cfg!(feature = "tool-project-intel")),
            ("composio", cfg!(feature = "tool-composio")),
        ] {
            assert_eq!(
                names.contains(&tool_name),
                compiled_in,
                "{tool_name} must register exactly when its feature is compiled in"
            );
        }
        assert_eq!(
            composio_tool_available(&cfg),
            cfg!(feature = "tool-composio"),
            "the prompt must not describe a Composio tool this build lacks"
        );
        assert!(
            names.contains(&"shell"),
            "positive control: ordinary tools should still register"
        );
    }

    #[test]
    fn shared_store_tools_open_data_dir_not_per_agent_workspace() {
        let tmp = TempDir::new().unwrap();
        let data_dir = tmp.path().join("data"); // shared store (writers' dir)
        let workspace_dir = tmp.path().join("agent-ws"); // per-agent, intentionally distinct
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&workspace_dir).unwrap();

        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let browser = BrowserConfig::default();
        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let web = zeroclaw_config::schema::WebFetchConfig::default();
        let risk = zeroclaw_config::schema::RiskProfileConfig::default();

        // root_config: shared data_dir + a Discord alias that archives (this is
        // what gates discord_search registration).
        let mut root_config = test_config(&tmp);
        root_config.data_dir = data_dir.clone();
        root_config.channels.discord.insert(
            "oracle".to_string(),
            zeroclaw_config::schema::DiscordConfig {
                archive: true,
                ..Default::default()
            },
        );

        // `config` (arg 1) carries the canonical shared data_dir — exactly how
        // the production callers pass it (a clone of the runtime config).
        let config = Config {
            data_dir: data_dir.clone(),
            ..Config::default()
        };

        let tools = all_tools_with_runtime(
            Arc::new(config),
            &security,
            &risk,
            "test-agent",
            Arc::new(NativeRuntime::new()),
            mem,
            None,
            None,
            &browser,
            &http,
            &web,
            workspace_dir.as_path(), // DIFFERENT from data_dir
            &HashMap::new(),
            None,
            &root_config,
            None,
            false,
            None,
            None,
            None,
            None,
        )
        .expect("tool registry builds")
        .tools;

        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(
            names.contains(&"discord_search"),
            "discord_search must register when a Discord alias archives"
        );
        assert!(
            names.iter().any(|n| n.starts_with("sessions")),
            "session tools must register"
        );

        // The fix: both stores open under the shared data_dir, never the
        // per-agent workspace. Pre-fix the readers created `memory/discord.db`
        // and `sessions/sessions.db` under the workspace_dir.
        assert!(
            !workspace_dir.join("memory").exists(),
            "discord_search must not open/create a store under the per-agent workspace_dir"
        );
        assert!(
            !workspace_dir.join("sessions").exists(),
            "session tools must not open/create a store under the per-agent workspace_dir"
        );
    }

    #[tokio::test]
    async fn backup_and_data_management_use_shared_data_dir_not_agent_workspace() {
        let tmp = TempDir::new().unwrap();
        let data_dir = tmp.path().join("shared-data");
        let workspace_dir = tmp.path().join("agent-workspace");
        std::fs::create_dir_all(data_dir.join("config")).unwrap();
        std::fs::create_dir_all(workspace_dir.join("config")).unwrap();
        std::fs::write(data_dir.join("config/shared.txt"), "shared").unwrap();
        std::fs::write(workspace_dir.join("config/agent.txt"), "agent").unwrap();
        let shared_old = data_dir.join("shared-old.txt");
        let agent_old = workspace_dir.join("agent-old.txt");
        std::fs::write(&shared_old, "old").unwrap();
        std::fs::write(&agent_old, "old-agent").unwrap();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&shared_old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&agent_old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        let security = Arc::new(SecurityPolicy {
            workspace_dir: workspace_dir.clone(),
            ..SecurityPolicy::default()
        });
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let browser = BrowserConfig::default();
        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let web = zeroclaw_config::schema::WebFetchConfig::default();
        let risk = zeroclaw_config::schema::RiskProfileConfig::default();
        let mut root_config = test_config(&tmp);
        root_config.data_dir = data_dir.clone();
        root_config.backup.enabled = true;
        root_config.backup.include_dirs = vec!["config".into()];
        root_config.data_retention.enabled = true;
        root_config.data_retention.retention_days = 1;
        let config = Config {
            data_dir: data_dir.clone(),
            ..Config::default()
        };

        let tools = all_tools_with_runtime(
            Arc::new(config),
            &security,
            &risk,
            "test-agent",
            Arc::new(NativeRuntime::new()),
            mem,
            None,
            None,
            &browser,
            &http,
            &web,
            workspace_dir.as_path(),
            &HashMap::new(),
            None,
            &root_config,
            None,
            false,
            None,
            None,
            None,
            None,
        )
        .expect("tool registry builds")
        .tools;
        assert!(!security.allowed_roots.contains(&data_dir));

        let backup = tools
            .iter()
            .find(|tool| tool.name() == "backup")
            .expect("enabled backup tool must register");
        let created = backup
            .execute(serde_json::json!({"command": "create"}))
            .await
            .unwrap();
        assert!(created.success, "backup failed: {:?}", created.error);
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();
        assert!(
            data_dir
                .join("backups")
                .join(backup_name)
                .join("manifest.json")
                .exists()
        );
        assert!(
            data_dir
                .join("backups")
                .join(backup_name)
                .join("config/shared.txt")
                .exists()
        );
        assert!(
            !data_dir
                .join("backups")
                .join(backup_name)
                .join("config/agent.txt")
                .exists()
        );
        assert!(!workspace_dir.join("backups").exists());

        let listed = backup
            .execute(serde_json::json!({"command": "list"}))
            .await
            .unwrap();
        assert!(listed.success, "list failed: {:?}", listed.error);
        let listed: serde_json::Value = serde_json::from_str(&listed.output).unwrap();
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["name"] == backup_name)
        );

        let verified = backup
            .execute(serde_json::json!({
                "command": "verify",
                "backup_name": backup_name
            }))
            .await
            .unwrap();
        assert!(verified.success, "verify failed: {:?}", verified.error);

        std::fs::write(data_dir.join("config/shared.txt"), "changed").unwrap();
        let restored = backup
            .execute(serde_json::json!({
                "command": "restore",
                "backup_name": backup_name,
                "confirm": true
            }))
            .await
            .unwrap();
        assert!(restored.success, "restore failed: {:?}", restored.error);
        assert_eq!(
            std::fs::read_to_string(data_dir.join("config/shared.txt")).unwrap(),
            "shared"
        );
        assert_eq!(
            std::fs::read_to_string(workspace_dir.join("config/agent.txt")).unwrap(),
            "agent"
        );

        let data_management = tools
            .iter()
            .find(|tool| tool.name() == "data_management")
            .expect("enabled data-management tool must register");
        let status = data_management
            .execute(serde_json::json!({"command": "retention_status"}))
            .await
            .unwrap();
        assert!(status.success, "status failed: {:?}", status.error);
        let status: serde_json::Value = serde_json::from_str(&status.output).unwrap();
        assert_eq!(status["affected_files"], 1);

        let preview = data_management
            .execute(serde_json::json!({"command": "purge", "dry_run": true}))
            .await
            .unwrap();
        assert!(preview.success, "preview failed: {:?}", preview.error);
        let preview: serde_json::Value = serde_json::from_str(&preview.output).unwrap();
        assert_eq!(preview["files"], 1);
        assert_eq!(preview["bytes_freed"], 3);

        let stats = data_management
            .execute(serde_json::json!({"command": "stats"}))
            .await
            .unwrap();
        assert!(stats.success, "stats failed: {:?}", stats.error);
        let stats: serde_json::Value = serde_json::from_str(&stats.output).unwrap();
        assert!(stats["subdirectories"].get("backups").is_some());
        assert!(!workspace_dir.join("backups").exists());
    }

    #[tokio::test]
    async fn sop_audit_memory_uses_agent_alias_not_default() {
        let tmp = TempDir::new().unwrap();
        let sops_dir = tmp.path().join("sops");
        std::fs::create_dir_all(&sops_dir).unwrap();

        let mut agents = HashMap::new();
        agents.insert(
            "ops".to_string(),
            AliasedAgentConfig {
                ..Default::default()
            },
        );

        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            sop: zeroclaw_config::schema::SopConfig {
                sops_dir: Some(sops_dir.to_string_lossy().into_owned()),
                ..zeroclaw_config::schema::SopConfig::default()
            },
            agents: agents.clone(),
            ..Config::default()
        };

        // Using the session alias ("ops") must succeed even with no "default" agent.
        let mem = zeroclaw_memory::create_memory_for_agent(&config, "ops", None).await;
        assert!(
            mem.is_ok(),
            "create_memory_for_agent with session alias should succeed"
        );

        // The old hardcoded "default" must fail — proving the fix is load-bearing.
        let mem_default = zeroclaw_memory::create_memory_for_agent(&config, "default", None).await;
        assert!(
            mem_default.is_err(),
            "create_memory_for_agent(\"default\") must fail when agents.default is absent"
        );
    }

    /// A runtime that reports an ephemeral workspace (no host persistence) while
    /// delegating real shell execution to `NativeRuntime`. Used to exercise the
    /// registration wiring of `has_filesystem_access()` -> `persistent_writes`.
    struct EphemeralRuntime(NativeRuntime);

    impl RuntimeAdapter for EphemeralRuntime {
        fn name(&self) -> &str {
            "ephemeral-test"
        }
        fn has_filesystem_access(&self) -> bool {
            false
        }
        fn storage_path(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn supports_long_running(&self) -> bool {
            false
        }
        fn shell_dialect(&self) -> crate::platform::ShellDialect {
            self.0.shell_dialect()
        }
        fn build_shell_command(
            &self,
            command: &str,
            workspace_dir: &std::path::Path,
        ) -> anyhow::Result<tokio::process::Command> {
            self.0.build_shell_command(command, workspace_dir)
        }
    }

    #[tokio::test]
    async fn registered_tools_warn_or_block_on_ephemeral_runtime() {
        let tmp = TempDir::new().unwrap();
        tokio::fs::write(tmp.path().join("notes.txt"), "data")
            .await
            .unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: crate::security::AutonomyLevel::Supervised,
            max_actions_per_hour: 100,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(EphemeralRuntime(NativeRuntime::new()));
        let tools = default_tools_with_runtime(security, runtime);
        let by_name = |n: &str| tools.iter().find(|t| t.name() == n).unwrap();

        // shell: warns on the executed command.
        let r = by_name("shell")
            .execute(serde_json::json!({"command": "echo hi"}))
            .await
            .unwrap();
        assert!(
            r.output.contains("EPHEMERAL WORKSPACE"),
            "shell must warn, got: {}",
            r.output
        );

        // file_read: warns on a successful text read.
        let r = by_name("file_read")
            .execute(serde_json::json!({"path": "notes.txt"}))
            .await
            .unwrap();
        assert!(
            r.success && r.output.contains("EPHEMERAL WORKSPACE"),
            "file_read must warn, got: {r:?}"
        );

        // file_edit: warns on a successful edit.
        let r = by_name("file_edit")
            .execute(
                serde_json::json!({"path": "notes.txt", "old_string": "data", "new_string": "x"}),
            )
            .await
            .unwrap();
        assert!(
            r.success && r.output.contains("EPHEMERAL WORKSPACE"),
            "file_edit must warn, got: {r:?}"
        );

        // file_write: refuses outright (does not warn-and-write).
        let r = by_name("file_write")
            .execute(serde_json::json!({"path": "new.txt", "content": "x"}))
            .await
            .unwrap();
        assert!(
            !r.success,
            "file_write must refuse on ephemeral, got: {r:?}"
        );
        assert!(
            r.error
                .as_deref()
                .unwrap_or("")
                .contains("ephemeral workspace"),
            "file_write error must name the cause, got: {:?}",
            r.error
        );
        assert!(
            !tmp.path().join("new.txt").exists(),
            "file_write must not write anything on ephemeral"
        );
    }

    #[test]
    fn all_tools_excludes_browser_when_disabled() {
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
            Arc::new(test_config(&tmp)),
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
        assert!(!names.contains(&"browser_open"));
        assert!(!names.contains(&"browser"));
        assert!(names.contains(&"model_routing_config"));
        assert_eq!(
            names.contains(&"pushover"),
            cfg!(feature = "tools-external")
        );
        assert!(names.contains(&"proxy_config"));
    }

    #[tokio::test]
    async fn installed_knowledge_tool_observes_node_limits_without_reopening_the_graph() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = test_config(&tmp);
        cfg.knowledge.enabled = true;
        // Only the connection that wrote them can see these rows.
        cfg.knowledge.db_path = ":memory:".into();
        cfg.knowledge.max_nodes = 2;
        let live = zeroclaw_config::live::LiveConfig::new(cfg.clone());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let built = all_tools_with_runtime(
            Arc::new(cfg.clone()),
            &Arc::new(SecurityPolicy::default()),
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            Arc::new(NativeRuntime::new()),
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap()),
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
            None,
            None,
            Some(live.handle()),
        )
        .unwrap();
        let tool = built
            .tools
            .iter()
            .find(|t| t.name() == "knowledge")
            .unwrap();
        let capture = |title| {
            serde_json::json!({
                "action": "capture", "node_type": "lesson", "title": title, "content": "Example"
            })
        };
        assert!(tool.execute(capture("first")).await.unwrap().success);
        cfg.knowledge.max_nodes = 1;
        live.publish(live.next_revision().unwrap(), cfg.clone())
            .unwrap();
        let blocked = tool.execute(capture("second")).await.unwrap();
        assert!(!blocked.success, "a retained tool must observe a lower cap");
        assert!(blocked.error.unwrap().contains("node limit reached (1/1)"));
        cfg.knowledge.max_nodes = 3;
        live.publish(live.next_revision().unwrap(), cfg.clone())
            .unwrap();
        assert!(tool.execute(capture("second")).await.unwrap().success);
        assert!(tool.execute(capture("third")).await.unwrap().success);
        let new_path = tmp.path().join("next.db");
        cfg.knowledge.db_path = new_path.display().to_string();
        cfg.knowledge.max_nodes = 10;
        live.publish(live.next_revision().unwrap(), cfg.clone())
            .unwrap();
        let blocked = tool.execute(capture("wrong database")).await.unwrap();
        assert!(!blocked.success);
        assert!(blocked.error.unwrap().contains("database path changed"));
        assert!(!new_path.exists());
        cfg.knowledge.db_path = ":memory:".into();
        cfg.knowledge.max_nodes = 3;
        live.publish(live.next_revision().unwrap(), cfg).unwrap();
        let blocked = tool.execute(capture("fourth")).await.unwrap();
        assert!(!blocked.success);
        assert!(blocked.error.unwrap().contains("node limit reached (3/3)"));
    }

    #[test]
    fn all_tools_registers_knowledge_when_db_path_contains_non_prefix_tilde() {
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
            ..BrowserConfig::default()
        };
        let http = zeroclaw_config::schema::HttpRequestConfig::default();

        // A `~` that is not a home shortcut, as in a Windows 8.3 short name.
        let mut cfg = test_config(&tmp);
        cfg.knowledge.enabled = true;
        cfg.knowledge.db_path = tmp
            .path()
            .join("zc~1probe")
            .join("knowledge.db")
            .to_string_lossy()
            .to_string();

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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
        assert!(names.contains(&"knowledge"));
        // `KnowledgeGraph::new` runs `create_dir_all` on the parent of the path it
        // was handed, so this directory exists only if the `~` survived resolution.
        assert!(tmp.path().join("zc~1probe").is_dir());
    }

    #[test]
    #[cfg(feature = "tools-external")]
    fn all_tools_includes_browser_when_enabled() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let browser = BrowserConfig {
            enabled: true,
            allowed_domains: vec!["example.com".into()],
            session_name: None,
            ..BrowserConfig::default()
        };
        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let cfg = test_config(&tmp);

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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
        assert!(names.contains(&"browser_open"));
        assert!(
            names.contains(&"capability_status"),
            "capability_status must remain available when browser automation is disabled"
        );
        assert!(
            !names.contains(&"browser"),
            "[browser] enabled must gate browser_open only; full automation \
             requires the separate automation_enabled opt-in"
        );
        assert!(names.contains(&"content_search"));
        assert!(names.contains(&"model_routing_config"));
        assert_eq!(
            names.contains(&"pushover"),
            cfg!(feature = "tools-external")
        );
        assert!(names.contains(&"proxy_config"));
    }

    /// Opting into `[browser] automation_enabled` registers the full
    /// `browser` automation tool alongside `browser_open`.
    #[test]
    #[cfg(feature = "tools-external")]
    fn all_tools_includes_browser_automation_when_opted_in() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let browser = BrowserConfig {
            enabled: true,
            automation_enabled: true,
            allowed_domains: vec!["example.com".into()],
            session_name: None,
            ..BrowserConfig::default()
        };
        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let cfg = test_config(&tmp);

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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
        .expect("browser automation tool registry builds")
        .tools;
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(names.contains(&"browser_open"));
        assert!(names.contains(&"browser"));
    }

    /// Invalid destination lists skip `browser` construction. The status query
    /// must report that missing configuration instead of `available`.
    #[tokio::test]
    #[cfg(feature = "tools-external")]
    async fn capability_status_reports_invalid_browser_destination_lists() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let mut cfg = test_config(&tmp);
        cfg.browser.enabled = true;
        cfg.browser.automation_enabled = true;
        cfg.browser.allowed_domains = vec!["bad host".into()];

        let tools = all_tools(
            Arc::new(cfg.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            mem,
            None,
            None,
            &cfg.browser,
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
            !names.contains(&"browser"),
            "invalid allowed_domains must skip browser registration"
        );
        let status = tools
            .iter()
            .find(|tool| tool.name() == "capability_status")
            .expect("capability_status stays registered");
        let result = status
            .execute(serde_json::json!({"capability": "browser"}))
            .await
            .unwrap();
        let payload = result
            .output
            .data()
            .cloned()
            .unwrap_or_else(|| serde_json::from_str(result.output.as_str()).unwrap());
        assert_eq!(payload["state"], "missing_configuration");
        assert_eq!(payload["reason"], "browser_destination_list_invalid");
        assert_eq!(payload["grants_access"], false);
    }

    /// A caller allowlist that keeps `capability_status` but omits `browser`
    /// must not let the status query report the browser as available.
    #[tokio::test]
    #[cfg(feature = "tools-external")]
    async fn capability_status_reports_policy_blocked_when_caller_omits_browser() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let mut cfg = test_config(&tmp);
        cfg.browser.enabled = true;
        cfg.browser.automation_enabled = true;
        cfg.browser.allowed_domains = vec!["example.com".into()];
        cfg.browser.backend = "agent_browser".into();
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
        let built = all_tools_with_runtime(
            Arc::new(cfg.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            Arc::clone(&runtime),
            mem,
            None,
            None,
            &cfg.browser,
            &cfg.http_request,
            &cfg.web_fetch,
            tmp.path(),
            &cfg.agents,
            None,
            &cfg,
            None,
            false,
            None,
            None,
            None,
            None,
        )
        .expect("tool registry builds");
        let caller_allowed = vec!["capability_status".to_string()];
        let assembled = crate::tools::scoped::ScopedToolRegistry::assemble(
            crate::tools::scoped::ScopedAssembly {
                interactive: false,
                config: &cfg,
                agent_alias: "test-agent",
                security: &security,
                built,
                skills: &[],
                runtime,
                caller_allowed: Some(&caller_allowed),
                connect_mcp: false,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: None,
            },
        )
        .await;
        assert!(
            assembled
                .registry
                .iter()
                .all(|tool| tool.name() != "browser"),
            "caller allowlist must drop browser"
        );
        let status = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "capability_status")
            .expect("capability_status remains callable");
        let result = status
            .execute(serde_json::json!({"capability": "browser"}))
            .await
            .unwrap();
        let payload = result
            .output
            .data()
            .cloned()
            .unwrap_or_else(|| serde_json::from_str(result.output.as_str()).unwrap());
        assert_eq!(payload["state"], "policy_blocked");
        assert_eq!(payload["reason"], "browser_tool_excluded");
        assert_eq!(payload["grants_access"], false);
    }

    /// Live changes cannot enable or retarget a probe until the executable
    /// browser is built from those settings.
    #[tokio::test]
    #[cfg(feature = "tools-external")]
    async fn capability_status_requires_rebuild_before_probing_published_browser_settings() {
        use std::net::TcpListener;

        async fn query(registry: &scoped::ScopedToolRegistry) -> serde_json::Value {
            let status = registry
                .iter()
                .find(|tool| tool.name() == "capability_status")
                .unwrap();
            let result = status
                .execute(serde_json::json!({"capability": "browser"}))
                .await
                .unwrap();
            result
                .output
                .data()
                .cloned()
                .unwrap_or_else(|| serde_json::from_str(result.output.as_str()).unwrap())
        }

        fn endpoint() -> TcpListener {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            listener
        }

        fn assert_no_probe(listener: &TcpListener) {
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }

        let first = endpoint();
        let second = endpoint();
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let mut cfg = test_config(&tmp);
        cfg.browser.enabled = true;
        cfg.browser.automation_enabled = false;
        cfg.browser.allowed_domains = vec!["example.com".into()];
        cfg.browser.backend = "rust_native".into();
        cfg.browser.native_webdriver_url = format!("http://{}", first.local_addr().unwrap());
        let live_config = zeroclaw_config::live::LiveConfig::new(cfg.clone());
        let build = async |cfg: &Config| {
            let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
            let built = all_tools_with_runtime(
                Arc::new(cfg.clone()),
                &security,
                &zeroclaw_config::schema::RiskProfileConfig::default(),
                "test-agent",
                Arc::clone(&runtime),
                Arc::clone(&mem),
                None,
                None,
                &cfg.browser,
                &cfg.http_request,
                &cfg.web_fetch,
                tmp.path(),
                &cfg.agents,
                None,
                cfg,
                None,
                false,
                None,
                None,
                None,
                Some(live_config.handle()),
            )
            .expect("tool registry builds");
            let assembled = crate::tools::scoped::ScopedToolRegistry::assemble(
                crate::tools::scoped::ScopedAssembly {
                    interactive: false,
                    config: cfg,
                    agent_alias: "test-agent",
                    security: &security,
                    built,
                    skills: &[],
                    runtime,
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
            .await;
            assembled.registry
        };
        let initial = build(&cfg).await;
        assert!(!initial.iter().any(|tool| tool.name() == "browser"));
        assert_eq!(query(&initial).await["state"], "disabled");

        cfg.browser.automation_enabled = true;
        live_config
            .publish(live_config.next_revision().unwrap(), cfg.clone())
            .unwrap();
        let pending = query(&initial).await;
        assert_eq!(pending["state"], "unknown");
        assert_eq!(pending["reason"], "browser_registry_rebuild_required");
        assert_no_probe(&first);

        let rebuilt = build(&cfg).await;
        assert!(rebuilt.iter().any(|tool| tool.name() == "browser"));
        let native = zeroclaw_tools::browser::rust_native_backend_compiled();
        let expected = if native {
            "available"
        } else {
            "unsupported_build"
        };
        assert_eq!(query(&rebuilt).await["state"], expected);
        assert_eq!(first.accept().is_ok(), native);

        cfg.browser.native_webdriver_url = format!("http://{}", second.local_addr().unwrap());
        live_config
            .publish(live_config.next_revision().unwrap(), cfg.clone())
            .unwrap();
        assert_eq!(
            query(&rebuilt).await["reason"],
            "browser_registry_rebuild_required"
        );
        assert_no_probe(&first);
        assert_no_probe(&second);
        assert_eq!(query(&build(&cfg).await).await["state"], expected);
        assert_eq!(second.accept().is_ok(), native);
    }

    /// The two flags gate independently: automation can be registered
    /// without `browser_open`, proving `automation_enabled` is the only
    /// thing standing between an operator and the automation tool.
    #[test]
    #[cfg(feature = "tools-external")]
    fn all_tools_registers_automation_without_browser_open() {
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
            automation_enabled: true,
            allowed_domains: vec!["example.com".into()],
            session_name: None,
            ..BrowserConfig::default()
        };
        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let cfg = test_config(&tmp);

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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
        .expect("automation-only tool registry builds")
        .tools;
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(!names.contains(&"browser_open"));
        assert!(names.contains(&"browser"));
    }

    #[test]
    fn default_tools_names() {
        let security = Arc::new(SecurityPolicy::default());
        let tools = default_tools(security);
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(names.contains(&"shell"));
        assert!(names.contains(&"file_read"));
        assert!(names.contains(&"deliver_file"));
        assert!(names.contains(&"file_write"));
        assert!(names.contains(&"file_edit"));
        assert!(names.contains(&"glob_search"));
        assert!(names.contains(&"content_search"));
    }

    #[tokio::test]
    async fn registered_file_read_wrapper_denies_absolute_workspace_deny_read_target() {
        // Through the actual registered stack (RateLimitedTool(PathGuardedTool(
        // FileReadTool))). `FileReadTool` also re-checks `deny_read` internally
        // at its own read boundary, so this is a defense-in-depth/non-regression
        // proof for the full pipeline, not proof of the wrapper's own decision
        // in isolation — see `wrappers::tests::path_guard_read_mode_denies_*`
        // in `zeroclaw-tools` for that (there, the mock inner tool has no
        // internal check, so only the wrapper's own logic can produce the
        // denial).
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "top secret").unwrap();
        std::fs::write(tmp.path().join("public.txt"), "hello").unwrap();

        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            forbidden_paths: vec!["secret.txt".to_string()],
            ..SecurityPolicy::default()
        });
        let tools = default_tools(security);
        let file_read = tools
            .iter()
            .find(|t| t.name() == "file_read")
            .expect("file_read must be registered");

        let denied = file_read
            .execute(serde_json::json!({"path": tmp.path().join("secret.txt").to_str().unwrap()}))
            .await
            .unwrap();
        assert!(
            !denied.success,
            "a deny_read target must be refused through the registered wrapper"
        );

        let allowed = file_read
            .execute(serde_json::json!({"path": tmp.path().join("public.txt").to_str().unwrap()}))
            .await
            .unwrap();
        assert!(
            allowed.success,
            "an unrelated file must still be readable: {:?}",
            allowed.error
        );
    }

    #[tokio::test]
    async fn registered_glob_search_wrapper_still_finds_files_under_deny_read() {
        // `glob_search` is registered in `PathAccessMode::Legacy` (its argument
        // is a glob pattern, not a literal path) but still enforces `deny_read`
        // internally per matched file — this proves the Legacy wrapper mode
        // does not itself break that enforcement.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("secret")).unwrap();
        std::fs::write(tmp.path().join("secret").join("a.txt"), "hidden").unwrap();
        std::fs::write(tmp.path().join("public.txt"), "hello").unwrap();

        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            forbidden_paths: vec!["secret".to_string()],
            ..SecurityPolicy::default()
        });
        let tools = default_tools(security);
        let glob_search = tools
            .iter()
            .find(|t| t.name() == "glob_search")
            .expect("glob_search must be registered");

        let result = glob_search
            .execute(serde_json::json!({"pattern": "**/*.txt"}))
            .await
            .unwrap();
        assert!(
            result.success,
            "glob_search call must succeed: {:?}",
            result.error
        );
        assert!(
            !result.output.contains("secret"),
            "a deny_read directory must not appear in results: {}",
            result.output
        );
        assert!(
            result.output.contains("public.txt"),
            "an unrelated file must still be found: {}",
            result.output
        );
    }

    #[test]
    fn default_tools_all_have_descriptions() {
        let security = Arc::new(SecurityPolicy::default());
        let tools = default_tools(security);
        for tool in &tools {
            assert!(
                !tool.description().is_empty(),
                "Tool {} has empty description",
                tool.name()
            );
        }
    }

    #[test]
    fn default_tools_all_have_schemas() {
        let security = Arc::new(SecurityPolicy::default());
        let tools = default_tools(security);
        for tool in &tools {
            let schema = tool.parameters_schema();
            assert!(
                schema.is_object(),
                "Tool {} schema is not an object",
                tool.name()
            );
            assert!(
                schema["properties"].is_object(),
                "Tool {} schema has no properties",
                tool.name()
            );
        }
    }

    #[test]
    fn tool_spec_generation() {
        let security = Arc::new(SecurityPolicy::default());
        let tools = default_tools(security);
        for tool in &tools {
            let spec = tool.spec();
            assert_eq!(spec.name, tool.name());
            assert_eq!(spec.description, tool.description());
            assert!(spec.parameters.is_object());
        }
    }

    #[test]
    fn tool_result_serde() {
        let result = ToolResult {
            success: true,
            output: "hello".into(),
            error: None,
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: ToolResult = serde_json::from_str(&json).unwrap();
        assert!(parsed.success);
        assert_eq!(parsed.output, "hello");
        assert!(parsed.error.is_none());
    }

    #[test]
    fn tool_result_with_error_serde() {
        let result = ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some("boom".into()),
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: ToolResult = serde_json::from_str(&json).unwrap();
        assert!(!parsed.success);
        assert_eq!(parsed.error.as_deref(), Some("boom"));
    }

    #[test]
    fn tool_spec_serde() {
        let spec = ToolSpec::new("test", "A test tool", serde_json::json!({"type": "object"}));
        let json = serde_json::to_string(&spec).unwrap();
        let parsed: ToolSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "test");
        assert_eq!(parsed.description, "A test tool");
    }

    #[test]
    fn all_tools_includes_delegate_when_agents_configured() {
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
        let cfg = test_config(&tmp);

        let mut agents = HashMap::new();
        agents.insert(
            "researcher".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.researcher".into(),
                ..Default::default()
            },
        );

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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
            &agents,
            Some("delegate-test-credential"),
            &cfg,
            None,
            false,
            None,
        )
        .expect("tool registry builds")
        .tools;
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(names.contains(&"delegate"));
    }

    #[test]
    fn all_tools_excludes_delegate_when_no_agents() {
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
        let cfg = test_config(&tmp);

        let tools = all_tools(
            Arc::new(test_config(&tmp)),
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
        assert!(!names.contains(&"delegate"));
    }

    fn registry_names(tmp: &TempDir, is_subagent_caller: bool) -> Vec<String> {
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let cfg = test_config(tmp);

        all_tools(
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
            is_subagent_caller,
            None,
        )
        .expect("tool registry builds")
        .tools
        .iter()
        .map(|t| t.name().to_string())
        .collect()
    }

    #[test]
    fn model_switch_present_for_top_level_absent_for_subagent() {
        let tmp = TempDir::new().unwrap();
        let top = registry_names(&tmp, false);
        assert!(
            top.iter().any(|n| n == ModelSwitchTool::NAME),
            "top-level agent must keep model_switch"
        );
        let subagent = registry_names(&tmp, true);
        assert!(
            !subagent.iter().any(|n| n == ModelSwitchTool::NAME),
            "subagent must not be able to switch the inherited model"
        );
    }

    #[test]
    fn a2a_tools_registered_only_when_client_enabled() {
        // The four a2a_* tools must register ONLY when `[a2a.client] enabled`
        // is true (default-closed), and be absent otherwise.
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let build = |enabled: bool| {
            let mut cfg = test_config(&tmp);
            cfg.a2a.client.enabled = enabled;
            all_tools(
                Arc::new(cfg.clone()),
                &security,
                &zeroclaw_config::schema::RiskProfileConfig::default(),
                "test-agent",
                Arc::clone(&mem),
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
            .tools
            .iter()
            .map(|t| t.name().to_string())
            .collect::<Vec<_>>()
        };

        let a2a_names = ["a2a_discover", "a2a_send", "a2a_get_task", "a2a_cancel"];
        let on = build(true);
        for n in a2a_names {
            assert!(
                on.iter().any(|x| x == n),
                "a2a tool {n} must register when enabled"
            );
        }
        let off = build(false);
        for n in a2a_names {
            assert!(
                !off.iter().any(|x| x == n),
                "a2a tool {n} must NOT register when [a2a.client] disabled"
            );
        }
    }

    /// `vi_verify` checked caller-supplied constraints against a caller-supplied
    /// fulfillment with nothing establishing that either came from a signed
    /// credential. Until a chain verifier exists the tool must not reach the model
    /// even when an operator opts in.
    #[test]
    fn vi_verify_is_not_registered_even_when_verifiable_intent_is_enabled() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let mut cfg = test_config(&tmp);
        cfg.verifiable_intent.enabled = true;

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
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();

        assert!(
            !names.contains(&"vi_verify"),
            "vi_verify must not be model-callable while no chain verifier exists"
        );
        assert!(
            names.contains(&"shell"),
            "positive control: the registry must still be populated"
        );
    }

    // ── Regression: alias-specific provider config ───────────────────

    /// Regression test: llm_task must preserve alias-specific
    /// provider configuration so that families with typed alias fields
    /// (e.g. OpenAI with `requires_openai_auth`) are constructed via the
    /// alias-aware factory, not the legacy name-only factory.
    ///
    /// This test goes through the real `all_tools_with_runtime` registration
    /// path — the same code that runs in production — then calls `execute()`
    /// on the resulting `llm_task` tool and checks the error message.
    ///
    /// - On old master: `LlmTaskTool` stores only the family name ("openai"),
    ///   `execute()` uses `create_model_provider_with_options("openai", …)`
    ///   which passes `config=None, alias="default"` → falls back to
    ///   `openai_missing_entry_fallback_config()` (requires_openai_auth=false)
    ///   → creates standard `OpenAiModelProvider` → fails with a generic
    ///   HTTP/auth error that does NOT mention "openai-codex".
    ///
    /// - On fixed branch: `LlmTaskTool` stores config + family + alias,
    ///   `execute()` uses `create_model_provider_for_alias(&config, "openai",
    ///   "codex", …)` → finds the typed alias with requires_openai_auth=true
    ///   → creates `OpenAiCodexModelProvider` → fails at OAuth credential
    ///   resolution with an error mentioning "openai-codex".
    #[tokio::test]
    async fn llm_task_uses_alias_aware_provider_for_alias_config() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, BrowserConfig, Config, HttpRequestConfig, MemoryConfig,
            ModelProviderConfig, OpenAIModelProviderConfig, RiskProfileConfig, WebFetchConfig,
        };

        let tmp = TempDir::new().unwrap();

        // Config: agent "test-agent" with model_provider = "openai.codex",
        // where codex has requires_openai_auth = true.
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config.tools.optional = vec!["llm_task".into()];
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.codex".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.providers.models.openai.insert(
            "codex".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    requires_openai_auth: true,
                    ..ModelProviderConfig::default()
                },
            },
        );

        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let tools = all_tools_with_runtime(
            Arc::new(config.clone()),
            &security,
            &RiskProfileConfig::default(),
            "test-agent",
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
            &config,
            None,
            false,
            None,
            None,
            None,
            None,
        )
        .expect("tool registry builds")
        .tools;

        let llm_task = tools
            .iter()
            .find(|t| t.name() == "llm_task")
            .expect("llm_task must be registered for agent with model_provider");

        let result = llm_task
            .execute(serde_json::json!({"prompt": "test"}))
            .await
            .unwrap();
        assert!(!result.success, "execute must fail without credentials");
        let error = result.error.expect("error must be present");

        // The alias-aware factory routes openai.codex (requires_openai_auth=true)
        // to OpenAiCodexModelProvider, whose credential resolution fails with
        // an error mentioning "openai-codex".  The legacy factory would create
        // a standard OpenAI provider whose error does NOT mention "openai-codex".
        assert!(
            error.contains("openai-codex"),
            "llm_task should construct the Codex provider for \
             openai.codex (requires_openai_auth=true), producing an \
             openai-codex credential error; got: {error}"
        );
    }

    #[tokio::test]
    async fn web_fetch_user_agent_reaches_every_hop_and_follows_live_updates() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        use zeroclaw_config::live::LiveConfig;

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.web_fetch = toml::from_str(
            r#"allowed_private_hosts = ["127.0.0.1"]
               user_agent = "DocsBot/2.0 (public index)""#,
        )
        .unwrap();
        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        for use_live in [false, true] {
            let live = use_live.then(|| LiveConfig::new(config.clone()));
            let update = live.clone();
            let server = MockServer::start().await;
            Mock::given(path("/start"))
                .respond_with(move |_: &wiremock::Request| {
                    // Clearing the override between hops takes effect on the next fetch.
                    if let Some(live) = &update {
                        let mut updated = live.snapshot();
                        updated.web_fetch.user_agent = None;
                        live.publish(live.next_revision().unwrap(), updated)
                            .unwrap();
                    }
                    ResponseTemplate::new(302).insert_header("location", "/page")
                })
                .mount(&server)
                .await;
            Mock::given(path("/page"))
                .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
                .mount(&server)
                .await;
            let tools = all_tools_with_runtime(
                Arc::new(config.clone()),
                &security,
                &Default::default(),
                "test-agent",
                Arc::new(NativeRuntime::new()),
                Arc::new(zeroclaw_memory::NoneMemory::new("test-agent")),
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
                live.as_ref().map(LiveConfig::handle),
            )
            .unwrap()
            .tools;
            let fetch = tools
                .iter()
                .find(|tool| tool.name() == "web_fetch")
                .unwrap();
            let args = serde_json::json!({
                "url": format!("{}/start", server.uri()),
                "user_agent": "IgnoredPerCall/1.0"
            });
            let first = fetch.execute(args.clone()).await.unwrap();
            assert!(first.success, "{:?}", first.error);
            let mut expected = vec!["DocsBot/2.0 (public index)"; 2];
            if use_live {
                let next = fetch.execute(args).await.unwrap();
                assert!(next.success, "{:?}", next.error);
                expected.extend(["ZeroClaw/0.1 (web_fetch)"; 2]);
            }
            let requests = server.received_requests().await.unwrap();
            let actual: Vec<_> = requests
                .iter()
                .map(|r| r.headers["user-agent"].to_str().unwrap())
                .collect();
            assert_eq!(actual, expected);
        }
    }

    #[tokio::test]
    async fn file_download_factory_seam_reflects_live_config_revocation() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};

        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            max_actions_per_hour: 100,
            ..SecurityPolicy::default()
        });
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"ok".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let mut root_config = test_config(&tmp);
        root_config.file_download = FileDownloadConfig {
            url: Some(format!("{}/download", server.uri())),
            allowed_private_hosts: vec!["127.0.0.1".into()],
            ..FileDownloadConfig::default()
        };
        let live_config = zeroclaw_config::live::LiveConfig::new(root_config.clone());

        let tools = all_tools_with_runtime(
            Arc::new(root_config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            Arc::new(NativeRuntime::new()),
            mem,
            None,
            None,
            &BrowserConfig::default(),
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
            tmp.path(),
            &HashMap::new(),
            None,
            &root_config,
            None,
            false,
            None,
            None,
            None,
            Some(live_config.handle()),
        )
        .expect("tool registry should build")
        .tools;
        let file_download = tools
            .iter()
            .find(|tool| tool.name() == "file_download")
            .expect("file_download must be registered when file_download.url is set");
        let args = serde_json::json!({ "document_id": "doc-1", "dest_path": "out.bin" });

        let first = file_download.execute(args.clone()).await.unwrap();
        assert!(first.success, "allowlisted local endpoint should pass");

        let mut revoked = live_config.snapshot();
        revoked.file_download.allowed_private_hosts.clear();
        live_config
            .publish(live_config.next_revision().unwrap(), revoked)
            .unwrap();

        let second = file_download.execute(args).await.unwrap();
        assert!(
            !second.success,
            "same tool instance must observe live allowlist revocation"
        );
        assert!(
            second
                .error
                .unwrap_or_default()
                .contains("file_download.allowed_private_hosts")
        );
    }

    /// The registered send_via reads its attachment limits from the live
    /// config, so a reload reaches the same tool instance without a rebuild.
    /// Enforcement shares that resolver with the schema.
    #[test]
    fn send_via_attachment_limits_follow_live_config_reload() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> =
            Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
        let root_config = test_config(&tmp);
        let live_config = zeroclaw_config::live::LiveConfig::new(root_config.clone());

        let tools = all_tools_with_runtime(
            Arc::new(root_config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            Arc::new(NativeRuntime::new()),
            mem,
            None,
            None,
            &BrowserConfig::default(),
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
            tmp.path(),
            &HashMap::new(),
            None,
            &root_config,
            None,
            false,
            None,
            None,
            None,
            Some(live_config.handle()),
        )
        .expect("tool registry should build")
        .tools;
        let send_via = tools
            .iter()
            .find(|tool| tool.name() == "send_via")
            .expect("send_via must be registered when selected");
        let advertised = || {
            send_via.spec().parameters["properties"]["attachments"]["description"]
                .as_str()
                .expect("attachments must carry a description")
                .to_string()
        };

        let defaults = &root_config.tools.send_via;
        let initial = format!(
            "At most {} files, {} bytes per file, {} bytes in total",
            defaults.max_attachments,
            defaults.max_attachment_bytes,
            defaults.max_total_attachment_bytes
        );
        assert!(advertised().contains(&initial), "{}", advertised());

        let mut reloaded = live_config.snapshot();
        reloaded.tools.send_via = zeroclaw_config::schema::SendViaToolConfig {
            max_attachments: 1,
            max_attachment_bytes: 5,
            max_total_attachment_bytes: 5,
        };
        live_config
            .publish(live_config.next_revision().unwrap(), reloaded)
            .unwrap();

        assert!(
            advertised().contains("At most 1 files, 5 bytes per file, 5 bytes in total"),
            "the registered tool must advertise the reloaded limits: {}",
            advertised()
        );
    }

    #[test]
    fn every_reentrant_agent_tool_is_inventoried() {
        let missing: Vec<&str> = REENTRANT_AGENT_TOOLS
            .iter()
            .copied()
            .filter(|name| !zeroclaw_tools::inventory::is_builtin_tool_name(name))
            .collect();
        assert!(
            missing.is_empty(),
            "REENTRANT_AGENT_TOOLS names tools missing from the built-in inventory: {missing:?}"
        );
    }
}

#[cfg(test)]
mod todo_registration_tests {
    #[test]
    fn todo_write_tool_name_is_stable() {
        use zeroclaw_api::tool::Tool;
        assert_eq!(super::todo_write::TodoWriteTool::new().name(), "TodoWrite");
    }
}

#[cfg(test)]
mod wrapper_spec_forwarding_tests {
    use super::*;
    use async_trait::async_trait;
    use zeroclaw_api::tool::ToolSpec;

    /// Stand-in for `McpToolWrapper`: stores its schema once and overrides
    /// `spec()` to hand out `Arc::clone`, so tests can assert wrappers
    /// preserve `Arc` identity instead of falling back to the trait
    /// default (which would deep-clone via `parameters_schema()`).
    struct ArcSchemaTool {
        schema: Arc<serde_json::Value>,
    }

    impl ArcSchemaTool {
        fn new() -> Self {
            Self {
                schema: Arc::new(serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } }
                })),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ArcSchemaTool {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Tool(::zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            "arc-schema-tool"
        }
    }

    #[async_trait]
    impl Tool for ArcSchemaTool {
        fn name(&self) -> &str {
            "arc_schema_tool"
        }

        fn description(&self) -> &str {
            "test tool with Arc-shared schema"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            (*self.schema).clone()
        }

        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name().to_string(),
                description: self.description().to_string(),
                parameters: Arc::clone(&self.schema),
                output: None,
                param_domains: std::collections::BTreeMap::new(),
            }
        }

        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    #[test]
    fn arc_tool_ref_forwards_spec_arc_identity() {
        let inner: Arc<dyn Tool> = Arc::new(ArcSchemaTool::new());
        let inner_params = inner.spec().parameters;
        let wrapped = ArcToolRef(Arc::clone(&inner));

        assert!(
            Arc::ptr_eq(&wrapped.spec().parameters, &inner_params),
            "ArcToolRef must forward spec() so the inner Arc-shared schema \
             survives; the trait default deep-clones it every call"
        );
        assert!(
            Arc::ptr_eq(&wrapped.spec().parameters, &wrapped.spec().parameters),
            "repeated spec() calls must hand out the same allocation"
        );
    }

    #[test]
    fn arc_delegating_tool_forwards_spec_arc_identity() {
        let inner: Arc<dyn Tool> = Arc::new(ArcSchemaTool::new());
        let inner_params = inner.spec().parameters;
        let boxed = ArcDelegatingTool::boxed(inner);

        assert!(
            Arc::ptr_eq(&boxed.spec().parameters, &inner_params),
            "ArcDelegatingTool must forward spec() so the inner Arc-shared \
             schema survives; the trait default deep-clones it every call"
        );
    }
}

// Test evidence follows the actual case through the existing registry thread.
// It owns no executable, policy, schema, or alternate registry.
#[cfg(all(any(test, feature = "test-util"), feature = "plugins-wasm-cranelift"))]
#[doc(hidden)]
pub mod late_tool_search_observer {
    use std::cell::RefCell;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug, serde::Serialize)]
    pub struct Event {
        pub kind: &'static str,
        pub label: String,
        pub first: usize,
        pub second: usize,
    }

    #[derive(Default)]
    struct Events {
        rows: Vec<Event>,
        overflow: bool,
    }

    #[derive(Clone, Default)]
    pub struct CaseTrace(Arc<Mutex<Events>>);

    tokio::task_local! {
        static CASE: CaseTrace;
    }
    thread_local! {
        static BUILDER: RefCell<Option<CaseTrace>> = const { RefCell::new(None) };
    }

    pub struct TraceGuard(Option<CaseTrace>);

    impl Drop for TraceGuard {
        fn drop(&mut self) {
            BUILDER.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }

    pub fn capture() -> Option<CaseTrace> {
        CASE.try_with(Clone::clone)
            .ok()
            .or_else(|| BUILDER.with(|slot| slot.borrow().clone()))
    }

    pub fn enter_builder(trace: Option<CaseTrace>) -> TraceGuard {
        TraceGuard(BUILDER.with(|slot| slot.replace(trace)))
    }

    pub async fn scope_case<T>(trace: CaseTrace, body: impl Future<Output = T>) -> T {
        CASE.scope(trace, body).await
    }

    pub fn record(kind: &'static str, label: &str, first: usize, second: usize) {
        let Some(trace) = capture() else { return };
        let mut state = trace.0.lock().unwrap_or_else(|error| error.into_inner());
        if state.rows.len() >= 4096 || label.len() > 128 {
            state.overflow = true;
            return;
        }
        state.rows.push(Event {
            kind,
            label: label.to_owned(),
            first,
            second,
        });
    }

    pub fn arc_id<T: ?Sized>(value: &Arc<T>) -> usize {
        Arc::as_ptr(value) as *const () as usize
    }

    pub fn borrowed_id<T: ?Sized>(value: &T) -> usize {
        value as *const T as *const () as usize
    }

    impl CaseTrace {
        pub fn events(&self) -> Vec<Event> {
            let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
            assert!(!state.overflow, "late ToolSearch trace overflow");
            state.rows.clone()
        }

        pub fn count(&self, kind: &str, label: &str) -> usize {
            self.events()
                .iter()
                .filter(|row| row.kind == kind && row.label == label)
                .count()
        }
    }
}

#[cfg(test)]
mod native_memory_binding_tests {
    use super::*;
    use zeroclaw_api::attribution::{Attributable, MemoryKind, Role, ToolProvenance};

    #[derive(Default)]
    struct ForwardingProbe {
        calls: parking_lot::Mutex<Vec<&'static str>>,
        backing: Option<Arc<dyn Memory>>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    fn assert_default_export_filter(filter: &ExportFilter) {
        assert!(filter.namespace.is_none());
        assert!(filter.session_id.is_none());
        assert!(filter.category.is_none());
        assert!(filter.since.is_none());
        assert!(filter.until.is_none());
    }

    impl Attributable for ForwardingProbe {
        fn role(&self) -> Role {
            Role::Memory(MemoryKind::None)
        }
        fn alias(&self) -> &str {
            "forwarded-alias"
        }
        fn tool_provenance(&self) -> ToolProvenance {
            ToolProvenance::Native
        }
    }

    #[async_trait]
    impl Memory for ForwardingProbe {
        fn name(&self) -> &str {
            self.calls.lock().push("name");
            "forwarded-backend"
        }

        async fn store(
            &self,
            key: &str,
            content: &str,
            category: MemoryCategory,
            session_id: Option<&str>,
        ) -> anyhow::Result<()> {
            assert_eq!(key, "sentinel");
            assert_eq!(content, "sentinel");
            assert_eq!(category, MemoryCategory::Core);
            assert_eq!(
                session_id,
                if self.backing.is_some() {
                    None
                } else {
                    Some("sentinel")
                }
            );
            self.calls.lock().push("store");
            if let Some(backing) = &self.backing {
                self.entered.notify_one();
                self.release.notified().await;
                return backing.store(key, content, category, session_id).await;
            }
            Ok(())
        }

        async fn recall(
            &self,
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(query, "sentinel");
            assert_eq!(limit, 3);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(since, Some("sentinel"));
            assert_eq!(until, Some("sentinel"));
            self.calls.lock().push("recall");
            Ok(Vec::new())
        }

        async fn recall_with_options(
            &self,
            query: &str,
            limit: usize,
            options: RecallOptions<'_>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(query, "sentinel");
            assert_eq!(limit, 3);
            assert_eq!(
                options.search_mode,
                Some(zeroclaw_api::memory_traits::SearchMode::Bm25)
            );
            assert_eq!(options.allowed_agent_ids, Some(["sentinel"].as_slice()));
            self.calls.lock().push("recall_with_options");
            Ok(Vec::new())
        }

        async fn get(&self, key: &str) -> anyhow::Result<Option<MemoryEntry>> {
            assert_eq!(key, "sentinel");
            self.calls.lock().push("get");
            Ok(None)
        }

        async fn get_for_agent(
            &self,
            key: &str,
            agent_id: &str,
        ) -> anyhow::Result<Option<MemoryEntry>> {
            assert_eq!(key, "sentinel");
            assert_eq!(agent_id, "sentinel");
            self.calls.lock().push("get_for_agent");
            Ok(None)
        }

        async fn list(
            &self,
            category: Option<&MemoryCategory>,
            session_id: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(category, Some(&MemoryCategory::Core));
            assert_eq!(session_id, Some("sentinel"));
            self.calls.lock().push("list");
            Ok(Vec::new())
        }

        async fn forget(&self, key: &str) -> anyhow::Result<bool> {
            assert_eq!(key, "sentinel");
            self.calls.lock().push("forget");
            Ok(true)
        }

        async fn forget_for_agent(&self, key: &str, agent_id: &str) -> anyhow::Result<bool> {
            assert_eq!(key, "sentinel");
            assert_eq!(agent_id, "sentinel");
            self.calls.lock().push("forget_for_agent");
            Ok(true)
        }

        async fn store_for_principal(
            &self,
            scope: &PrincipalScope,
            key: &str,
            content: &str,
            category: MemoryCategory,
            session_id: Option<&str>,
        ) -> anyhow::Result<()> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_eq!(key, "sentinel");
            assert_eq!(content, "sentinel");
            assert_eq!(category, MemoryCategory::Core);
            assert_eq!(session_id, Some("sentinel"));
            self.calls.lock().push("store_for_principal");
            Ok(())
        }

        async fn recall_for_principal(
            &self,
            scope: &PrincipalScope,
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_eq!(query, "sentinel");
            assert_eq!(limit, 3);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(since, Some("sentinel"));
            assert_eq!(until, Some("sentinel"));
            self.calls.lock().push("recall_for_principal");
            Ok(Vec::new())
        }

        async fn list_for_principal(
            &self,
            scope: &PrincipalScope,
            category: Option<&MemoryCategory>,
            session_id: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_eq!(category, Some(&MemoryCategory::Core));
            assert_eq!(session_id, Some("sentinel"));
            self.calls.lock().push("list_for_principal");
            Ok(Vec::new())
        }

        async fn get_for_principal(
            &self,
            scope: &PrincipalScope,
            key: &str,
        ) -> anyhow::Result<Option<MemoryEntry>> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_eq!(key, "sentinel");
            self.calls.lock().push("get_for_principal");
            Ok(None)
        }

        async fn forget_for_principal(
            &self,
            scope: &PrincipalScope,
            key: &str,
        ) -> anyhow::Result<bool> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_eq!(key, "sentinel");
            self.calls.lock().push("forget_for_principal");
            Ok(true)
        }

        async fn count_for_principal(&self, scope: &PrincipalScope) -> anyhow::Result<usize> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            self.calls.lock().push("count_for_principal");
            Ok(7)
        }

        async fn export_for_principal(
            &self,
            scope: &PrincipalScope,
            filter: &ExportFilter,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_default_export_filter(filter);
            self.calls.lock().push("export_for_principal");
            Ok(Vec::new())
        }

        async fn purge_namespace_for_principal(
            &self,
            scope: &PrincipalScope,
            namespace: &str,
        ) -> anyhow::Result<usize> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_eq!(namespace, "sentinel");
            self.calls.lock().push("purge_namespace_for_principal");
            Ok(7)
        }

        async fn purge_session_for_principal(
            &self,
            scope: &PrincipalScope,
            session_id: &str,
        ) -> anyhow::Result<usize> {
            assert_eq!(scope.principal_id, "owner:sentinel");
            assert_eq!(session_id, "sentinel");
            self.calls.lock().push("purge_session_for_principal");
            Ok(7)
        }

        async fn purge_namespace(&self, namespace: &str) -> anyhow::Result<usize> {
            assert_eq!(namespace, "sentinel");
            self.calls.lock().push("purge_namespace");
            Ok(7)
        }

        async fn purge_session(&self, session_id: &str) -> anyhow::Result<usize> {
            assert_eq!(session_id, "sentinel");
            self.calls.lock().push("purge_session");
            Ok(7)
        }

        async fn purge_session_for_agent(
            &self,
            session_id: &str,
            agent_id: &str,
        ) -> anyhow::Result<usize> {
            assert_eq!(session_id, "sentinel");
            assert_eq!(agent_id, "sentinel");
            self.calls.lock().push("purge_session_for_agent");
            Ok(7)
        }

        async fn purge_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
            assert_eq!(agent_alias, "sentinel");
            self.calls.lock().push("purge_agent");
            Ok(7)
        }

        async fn export_agent(&self, agent_alias: &str) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(agent_alias, "sentinel");
            self.calls.lock().push("export_agent");
            Ok(Vec::new())
        }

        async fn rename_agent(&self, from: &str, to: &str) -> anyhow::Result<usize> {
            assert_eq!(from, "sentinel");
            assert_eq!(to, "sentinel");
            self.calls.lock().push("rename_agent");
            Ok(7)
        }

        async fn count_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
            assert_eq!(agent_alias, "sentinel");
            self.calls.lock().push("count_agent");
            Ok(7)
        }

        async fn count(&self) -> anyhow::Result<usize> {
            self.calls.lock().push("count");
            Ok(7)
        }

        async fn health_check(&self) -> bool {
            self.calls.lock().push("health_check");
            true
        }

        async fn supersede_for_agent(
            &self,
            ids: &[String],
            replacement: &str,
            agent_id: &str,
        ) -> anyhow::Result<()> {
            assert_eq!(ids, &["old"]);
            assert_eq!(replacement, "new");
            assert_eq!(agent_id, "owner");
            self.calls.lock().push("supersede_for_agent");
            Ok(())
        }

        async fn supersede(&self, superseded_ids: &[String], new_id: &str) -> anyhow::Result<()> {
            assert_eq!(superseded_ids[0], "sentinel");
            assert_eq!(new_id, "sentinel");
            self.calls.lock().push("supersede");
            Ok(())
        }

        async fn store_procedural(
            &self,
            messages: &[ProceduralMessage],
            session_id: Option<&str>,
        ) -> anyhow::Result<()> {
            assert_eq!(messages[0].content, "sentinel");
            assert_eq!(session_id, Some("sentinel"));
            self.calls.lock().push("store_procedural");
            Ok(())
        }

        async fn count_in_scope(
            &self,
            namespace: Option<&str>,
            category: Option<&MemoryCategory>,
        ) -> anyhow::Result<u64> {
            assert_eq!(namespace, Some("sentinel"));
            assert_eq!(category, Some(&MemoryCategory::Core));
            self.calls.lock().push("count_in_scope");
            Ok(9)
        }

        async fn stats(&self) -> anyhow::Result<MemoryStats> {
            self.calls.lock().push("stats");
            Ok(MemoryStats {
                total_rows: 7,
                ..Default::default()
            })
        }

        async fn reindex(&self) -> anyhow::Result<usize> {
            self.calls.lock().push("reindex");
            Ok(7)
        }

        fn refresh_embedder(
            &self,
            model_provider: &str,
            api_key: Option<&str>,
            model: &str,
            dimensions: usize,
        ) {
            assert_eq!(model_provider, "sentinel");
            assert_eq!(api_key, Some("sentinel"));
            assert_eq!(model, "sentinel");
            assert_eq!(dimensions, 3);
            self.calls.lock().push("refresh_embedder");
        }

        async fn recall_namespaced(
            &self,
            namespace: &str,
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(namespace, "sentinel");
            assert_eq!(query, "sentinel");
            assert_eq!(limit, 3);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(since, Some("sentinel"));
            assert_eq!(until, Some("sentinel"));
            self.calls.lock().push("recall_namespaced");
            Ok(Vec::new())
        }

        async fn export(&self, filter: &ExportFilter) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_default_export_filter(filter);
            self.calls.lock().push("export");
            Ok(Vec::new())
        }

        async fn store_with_metadata(
            &self,
            key: &str,
            content: &str,
            category: MemoryCategory,
            session_id: Option<&str>,
            namespace: Option<&str>,
            importance: Option<f64>,
        ) -> anyhow::Result<()> {
            assert_eq!(key, "sentinel");
            assert_eq!(content, "sentinel");
            assert_eq!(category, MemoryCategory::Core);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(namespace, Some("sentinel"));
            assert_eq!(importance, Some(0.75));
            self.calls.lock().push("store_with_metadata");
            Ok(())
        }

        async fn store_with_options(
            &self,
            key: &str,
            content: &str,
            category: MemoryCategory,
            session_id: Option<&str>,
            options: StoreOptions,
        ) -> anyhow::Result<()> {
            assert_eq!(key, "sentinel");
            assert_eq!(content, "sentinel");
            assert_eq!(category, MemoryCategory::Core);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(options.namespace.as_deref(), Some("sentinel"));
            self.calls.lock().push("store_with_options");
            Ok(())
        }

        async fn store_with_options_and_agent(
            &self,
            key: &str,
            content: &str,
            category: MemoryCategory,
            session_id: Option<&str>,
            options: StoreOptions,
            agent_id: Option<&str>,
        ) -> anyhow::Result<()> {
            assert_eq!(key, "sentinel");
            assert_eq!(content, "sentinel");
            assert_eq!(category, MemoryCategory::Core);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(options.namespace.as_deref(), Some("sentinel"));
            assert_eq!(agent_id, Some("sentinel"));
            self.calls.lock().push("store_with_options_and_agent");
            Ok(())
        }

        async fn store_with_agent(
            &self,
            key: &str,
            content: &str,
            category: MemoryCategory,
            session_id: Option<&str>,
            namespace: Option<&str>,
            importance: Option<f64>,
            agent_id: Option<&str>,
        ) -> anyhow::Result<()> {
            assert_eq!(key, "sentinel");
            assert_eq!(content, "sentinel");
            assert_eq!(category, MemoryCategory::Core);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(namespace, Some("sentinel"));
            assert_eq!(importance, Some(0.75));
            assert_eq!(agent_id, Some("sentinel"));
            self.calls.lock().push("store_with_agent");
            Ok(())
        }

        async fn recall_for_agents(
            &self,
            allowed_agent_ids: &[&str],
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            assert_eq!(allowed_agent_ids[0], "sentinel");
            assert_eq!(query, "sentinel");
            assert_eq!(limit, 3);
            assert_eq!(session_id, Some("sentinel"));
            assert_eq!(since, Some("sentinel"));
            assert_eq!(until, Some("sentinel"));
            self.calls.lock().push("recall_for_agents");
            Ok(Vec::new())
        }

        async fn ensure_agent_uuid(&self, alias: &str) -> anyhow::Result<String> {
            assert_eq!(alias, "sentinel");
            self.calls.lock().push("ensure_agent_uuid");
            Ok("forwarded-value".into())
        }
    }

    #[tokio::test]
    async fn native_memory_binding_forwards_the_principal_scope() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let shared: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("none"));
        let security = Arc::new(SecurityPolicy::default());
        let binding = NativeMemoryBinding::new(Arc::clone(&shared), Arc::clone(&security));
        assert!(binding.principal_scope().is_none());
        let scope = PrincipalScope::new("user:alice");
        let routed: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::clone(&shared),
            scope.clone(),
        ));
        binding.bind(&shared, routed, &security).unwrap();
        assert_eq!(binding.principal_scope(), Some(scope));
    }

    #[tokio::test]
    async fn native_memory_binding_forwards_all_actual_overrides_and_arguments() {
        let actual = Arc::new(ForwardingProbe::default());
        let original: Arc<dyn Memory> = actual.clone();
        let binding = NativeMemoryBinding::new(original, Arc::new(SecurityPolicy::default()));
        assert_eq!(binding.role(), actual.role());
        assert_eq!(binding.alias(), "forwarded-alias");
        assert_eq!(binding.tool_provenance(), actual.tool_provenance());
        assert_eq!(binding.name(), "forwarded-backend");
        binding
            .store(
                "sentinel",
                "sentinel",
                MemoryCategory::Core,
                Some("sentinel"),
            )
            .await
            .unwrap();
        assert!(
            binding
                .recall(
                    "sentinel",
                    3,
                    Some("sentinel"),
                    Some("sentinel"),
                    Some("sentinel")
                )
                .await
                .unwrap()
                .is_empty()
        );
        let options = RecallOptions {
            search_mode: Some(zeroclaw_api::memory_traits::SearchMode::Bm25),
            ..RecallOptions::default()
        }
        .for_agents(&["sentinel"]);
        binding
            .recall_with_options("sentinel", 3, options)
            .await
            .unwrap();
        assert!(binding.get("sentinel").await.unwrap().is_none());
        assert!(
            binding
                .get_for_agent("sentinel", "sentinel")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            binding
                .list(Some(&MemoryCategory::Core), Some("sentinel"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(binding.forget("sentinel").await.unwrap());
        assert!(
            binding
                .forget_for_agent("sentinel", "sentinel")
                .await
                .unwrap()
        );
        binding
            .store_for_principal(
                &PrincipalScope::new("owner:sentinel"),
                "sentinel",
                "sentinel",
                MemoryCategory::Core,
                Some("sentinel"),
            )
            .await
            .unwrap();
        assert!(
            binding
                .recall_for_principal(
                    &PrincipalScope::new("owner:sentinel"),
                    "sentinel",
                    3,
                    Some("sentinel"),
                    Some("sentinel"),
                    Some("sentinel")
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            binding
                .list_for_principal(
                    &PrincipalScope::new("owner:sentinel"),
                    Some(&MemoryCategory::Core),
                    Some("sentinel")
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            binding
                .get_for_principal(&PrincipalScope::new("owner:sentinel"), "sentinel")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            binding
                .forget_for_principal(&PrincipalScope::new("owner:sentinel"), "sentinel")
                .await
                .unwrap()
        );
        assert_eq!(
            binding
                .count_for_principal(&PrincipalScope::new("owner:sentinel"))
                .await
                .unwrap(),
            7
        );
        assert!(
            binding
                .export_for_principal(
                    &PrincipalScope::new("owner:sentinel"),
                    &ExportFilter::default()
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            binding
                .purge_namespace_for_principal(&PrincipalScope::new("owner:sentinel"), "sentinel")
                .await
                .unwrap(),
            7
        );
        assert_eq!(
            binding
                .purge_session_for_principal(&PrincipalScope::new("owner:sentinel"), "sentinel")
                .await
                .unwrap(),
            7
        );
        assert_eq!(binding.purge_namespace("sentinel").await.unwrap(), 7);
        assert_eq!(binding.purge_session("sentinel").await.unwrap(), 7);
        assert_eq!(
            binding
                .purge_session_for_agent("sentinel", "sentinel")
                .await
                .unwrap(),
            7
        );
        assert_eq!(binding.purge_agent("sentinel").await.unwrap(), 7);
        assert!(binding.export_agent("sentinel").await.unwrap().is_empty());
        assert_eq!(
            binding.rename_agent("sentinel", "sentinel").await.unwrap(),
            7
        );
        assert_eq!(binding.count_agent("sentinel").await.unwrap(), 7);
        assert_eq!(binding.count().await.unwrap(), 7);
        assert!(binding.health_check().await);
        binding
            .supersede_for_agent(&["old".to_owned()], "new", "owner")
            .await
            .unwrap();
        binding
            .supersede(&["sentinel".to_owned()], "sentinel")
            .await
            .unwrap();
        binding
            .store_procedural(
                &[ProceduralMessage {
                    role: "sentinel".into(),
                    content: "sentinel".into(),
                    name: None,
                }],
                Some("sentinel"),
            )
            .await
            .unwrap();
        assert_eq!(
            binding
                .count_in_scope(Some("sentinel"), Some(&MemoryCategory::Core))
                .await
                .unwrap(),
            9
        );
        assert_eq!(binding.stats().await.unwrap().total_rows, 7);
        assert_eq!(binding.reindex().await.unwrap(), 7);
        binding.refresh_embedder("sentinel", Some("sentinel"), "sentinel", 3);
        assert!(
            binding
                .recall_namespaced(
                    "sentinel",
                    "sentinel",
                    3,
                    Some("sentinel"),
                    Some("sentinel"),
                    Some("sentinel")
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            binding
                .export(&ExportFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
        binding
            .store_with_metadata(
                "sentinel",
                "sentinel",
                MemoryCategory::Core,
                Some("sentinel"),
                Some("sentinel"),
                Some(0.75),
            )
            .await
            .unwrap();
        binding
            .store_with_options(
                "sentinel",
                "sentinel",
                MemoryCategory::Core,
                Some("sentinel"),
                StoreOptions::default().with_namespace("sentinel"),
            )
            .await
            .unwrap();
        binding
            .store_with_options_and_agent(
                "sentinel",
                "sentinel",
                MemoryCategory::Core,
                Some("sentinel"),
                StoreOptions::default().with_namespace("sentinel"),
                Some("sentinel"),
            )
            .await
            .unwrap();
        binding
            .store_with_agent(
                "sentinel",
                "sentinel",
                MemoryCategory::Core,
                Some("sentinel"),
                Some("sentinel"),
                Some(0.75),
                Some("sentinel"),
            )
            .await
            .unwrap();
        assert!(
            binding
                .recall_for_agents(
                    &["sentinel"],
                    "sentinel",
                    3,
                    Some("sentinel"),
                    Some("sentinel"),
                    Some("sentinel")
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            binding.ensure_agent_uuid("sentinel").await.unwrap(),
            "forwarded-value"
        );
        assert_eq!(
            *actual.calls.lock(),
            vec![
                "name",
                "store",
                "recall",
                "recall_with_options",
                "get",
                "get_for_agent",
                "list",
                "forget",
                "forget_for_agent",
                "store_for_principal",
                "recall_for_principal",
                "list_for_principal",
                "get_for_principal",
                "forget_for_principal",
                "count_for_principal",
                "export_for_principal",
                "purge_namespace_for_principal",
                "purge_session_for_principal",
                "purge_namespace",
                "purge_session",
                "purge_session_for_agent",
                "purge_agent",
                "export_agent",
                "rename_agent",
                "count_agent",
                "count",
                "health_check",
                "supersede_for_agent",
                "supersede",
                "store_procedural",
                "count_in_scope",
                "stats",
                "reindex",
                "refresh_embedder",
                "recall_namespaced",
                "export",
                "store_with_metadata",
                "store_with_options",
                "store_with_options_and_agent",
                "store_with_agent",
                "recall_for_agents",
                "ensure_agent_uuid"
            ]
        );
    }

    #[tokio::test]
    async fn native_memory_binding_refuses_after_use_and_preserves_failed_owner() {
        let tmp = tempfile::TempDir::new().unwrap();
        let original: Arc<dyn Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("old", tmp.path()).unwrap());
        let other: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("other"));
        let security = Arc::new(SecurityPolicy::default());
        let binding = NativeMemoryBinding::new(Arc::clone(&original), Arc::clone(&security));
        assert_eq!(
            binding
                .bind(&other, Arc::clone(&other), &security)
                .unwrap_err()
                .to_string(),
            "native_memory_binding_owner_mismatch"
        );
        assert!(binding.routed.get().is_none());
        assert_eq!(
            binding
                .bind(
                    &original,
                    Arc::clone(&other),
                    &Arc::new(SecurityPolicy::default())
                )
                .unwrap_err()
                .to_string(),
            "native_memory_binding_owner_mismatch"
        );
        assert!(
            binding.routed.get().is_none(),
            "same-valued policy is not the actual creator's Arc"
        );
        binding
            .store("used", "old-store", MemoryCategory::Core, None)
            .await
            .unwrap();
        assert_eq!(
            binding
                .bind(&original, Arc::clone(&other), &security)
                .unwrap_err()
                .to_string(),
            "native_memory_binding_operation_already_started"
        );
        assert!(binding.routed.get().is_none());
        assert_eq!(
            original.get("used").await.unwrap().unwrap().content,
            "old-store"
        );
        // The synchronous mutator must also make later rebinding ineligible.
        let fresh = NativeMemoryBinding::new(Arc::clone(&original), Arc::clone(&security));
        fresh.refresh_embedder("none", None, "none", 0);
        assert_eq!(
            fresh
                .bind(&original, other, &security)
                .unwrap_err()
                .to_string(),
            "native_memory_binding_operation_already_started"
        );
    }

    #[tokio::test]
    async fn native_memory_inflight_operation_refuses_binding_without_holding_a_lock_across_await()
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let backing: Arc<dyn Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("inflight", tmp.path()).unwrap());
        let actual = Arc::new(ForwardingProbe {
            backing: Some(Arc::clone(&backing)),
            ..Default::default()
        });
        let original: Arc<dyn Memory> = actual.clone();
        let security = Arc::new(SecurityPolicy::default());
        let binding = Arc::new(NativeMemoryBinding::new(
            Arc::clone(&original),
            Arc::clone(&security),
        ));
        let origins = NativeMemoryOrigins::default();
        let running = origins.construct(NativeMemoryKind::Store, &binding);
        assert!(origins.prove(&running).is_some());
        let task = ::zeroclaw_spawn::spawn!(async move {
            running
                .execute(serde_json::json!({"key":"sentinel", "content":"sentinel"}))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), actual.entered.notified())
            .await
            .unwrap();
        let target: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("private"));
        assert_eq!(
            binding
                .bind(&original, target, &security)
                .unwrap_err()
                .to_string(),
            "native_memory_binding_operation_already_started",
            "do not wait for or retarget an in-flight operation"
        );
        assert!(binding.routed.get().is_none());
        actual.release.notify_one();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.success);
        assert_eq!(
            backing.get("sentinel").await.unwrap().unwrap().content,
            "sentinel"
        );
    }

    #[tokio::test]
    async fn native_memory_bind_before_use_preserves_override_refusal_and_weak_lifetime() {
        let tmp = tempfile::TempDir::new().unwrap();
        let original: Arc<dyn Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("old", tmp.path()).unwrap());
        let security = Arc::new(SecurityPolicy::default());
        let binding = Arc::new(NativeMemoryBinding::new(
            Arc::clone(&original),
            Arc::clone(&security),
        ));
        let weak = Arc::downgrade(&binding);
        let origins = NativeMemoryOrigins::default();
        let native = origins.construct(NativeMemoryKind::Store, &binding);
        let witness = origins.prove(&native).unwrap();
        let scope = PrincipalScope::new("owner:one");
        let routed: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::clone(&original),
            scope.clone(),
        ));
        binding
            .bind(&original, Arc::clone(&routed), &security)
            .unwrap();
        binding
            .bind(&original, Arc::clone(&routed), &security)
            .unwrap();
        let foreign: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("foreign"));
        assert!(binding.bind(&original, foreign, &security).is_err());
        binding
            .store("private", "bound-store", MemoryCategory::Core, None)
            .await
            .unwrap();
        assert!(original.get("private").await.unwrap().is_none());
        assert_eq!(
            original
                .get_for_principal(&scope, "private")
                .await
                .unwrap()
                .unwrap()
                .content,
            "bound-store"
        );
        assert!(
            binding.purge_agent("any").await.is_err(),
            "forward the actual private-plane refusal"
        );
        drop(binding);
        assert!(
            weak.upgrade().is_some(),
            "actual native Tool owns its Memory binding"
        );
        drop(native);
        assert!(witness.actual.upgrade().is_none());
        assert!(witness.binding.upgrade().is_none());
        assert!(
            weak.upgrade().is_none(),
            "origin metadata must not own the resource"
        );
    }
}
